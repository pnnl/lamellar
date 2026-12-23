use crate::LAMELLAR_THREAD_ID;
use crate::active_messaging::batching::simple_batcher::io_task_stats;
use crate::env_var::config;
use crate::scheduler::block_on::block_on_local;
use crate::scheduler::idle_park::{BACKGROUND_TASK, IdleParking, Parked};
use crate::scheduler::{
    Executor, LamellarExecutor, LamellarTask, LamellarTaskInner, ProgressHook, SchedulerStatus,
};
use crate::stats;

//use tracing::*;

use async_task::{Builder, Runnable, ScheduleInfo, WithInfo};
use core_affinity::CoreId;
use crossbeam_deque::Worker;
use rand::prelude::*;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{LazyLock, OnceLock};
use tracing::{Instrument, debug, trace, trace_span};
//, Weak};
use std::thread;

static TASK_ID: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub(crate) enum TaskType {
    Spawn,
    Submit,
    LongSubmit,
    IO,
    Immediate,
    BlockOn,
    AmSubmit,
    AmImmediate,
    AmExec,
    AmRemote,
    TaskSpawn,
    TaskSubmit,
    TaskLongSubmit,
    TaskImmediate,
    TaskIo,
    TaskExec,
    SchedBlockOn,
}

fn new_task_counters() -> BTreeMap<TaskType, AtomicUsize> {
    let mut m = BTreeMap::new();
    m.insert(TaskType::Spawn, AtomicUsize::new(0));
    m.insert(TaskType::Submit, AtomicUsize::new(0));
    m.insert(TaskType::LongSubmit, AtomicUsize::new(0));
    m.insert(TaskType::IO, AtomicUsize::new(0));
    m.insert(TaskType::Immediate, AtomicUsize::new(0));
    m.insert(TaskType::BlockOn, AtomicUsize::new(0));
    m.insert(TaskType::AmSubmit, AtomicUsize::new(0));
    m.insert(TaskType::AmImmediate, AtomicUsize::new(0));
    m.insert(TaskType::AmExec, AtomicUsize::new(0));
    m.insert(TaskType::AmRemote, AtomicUsize::new(0));
    m.insert(TaskType::TaskSpawn, AtomicUsize::new(0));
    m.insert(TaskType::TaskSubmit, AtomicUsize::new(0));
    m.insert(TaskType::TaskLongSubmit, AtomicUsize::new(0));
    m.insert(TaskType::TaskImmediate, AtomicUsize::new(0));
    m.insert(TaskType::TaskIo, AtomicUsize::new(0));
    m.insert(TaskType::TaskExec, AtomicUsize::new(0));
    m.insert(TaskType::SchedBlockOn, AtomicUsize::new(0));
    m
}

pub(crate) static TASKS_LAUNCHED: LazyLock<BTreeMap<TaskType, AtomicUsize>> =
    LazyLock::new(new_task_counters);
pub(crate) static TASKS_FINISHED: LazyLock<BTreeMap<TaskType, AtomicUsize>> =
    LazyLock::new(new_task_counters);

pub(crate) fn task_launched_to_string() -> String {
    let mut s = String::new();
    for (task_type, counter) in TASKS_LAUNCHED.iter() {
        let task_type_str = match task_type {
            TaskType::Spawn => "Spawn",
            TaskType::Submit => "Submit",
            TaskType::LongSubmit => "LongSubmit",
            TaskType::IO => "IO",
            TaskType::Immediate => "Immediate",
            TaskType::BlockOn => "BlockOn",
            TaskType::AmSubmit => "AmSubmit",
            TaskType::AmImmediate => "AmImmediate",
            TaskType::AmExec => "AmExec",
            TaskType::AmRemote => "AmRemote",
            TaskType::TaskSpawn => "TaskSpawn",
            TaskType::TaskSubmit => "TaskSubmit",
            TaskType::TaskLongSubmit => "TaskLongSubmit",
            TaskType::TaskImmediate => "TaskImmediate",
            TaskType::TaskIo => "TaskIo",
            TaskType::TaskExec => "TaskExec",
            TaskType::SchedBlockOn => "SchedBlockOn",
        };
        s.push_str(&format!(
            "{}: {}, ",
            task_type_str,
            counter.load(Ordering::Relaxed)
        ));
    }
    s
}

pub(crate) fn task_finished_to_string() -> String {
    let mut s = String::new();
    for (task_type, counter) in TASKS_FINISHED.iter() {
        let task_type_str = match task_type {
            TaskType::Spawn => "Spawn",
            TaskType::Submit => "Submit",
            TaskType::LongSubmit => "LongSubmit",
            TaskType::IO => "IO",
            TaskType::Immediate => "Immediate",
            TaskType::BlockOn => "BlockOn",
            TaskType::AmSubmit => "AmSubmit",
            TaskType::AmImmediate => "AmImmediate",
            TaskType::AmExec => "AmExec",
            TaskType::AmRemote => "AmRemote",
            TaskType::TaskSpawn => "TaskSpawn",
            TaskType::TaskSubmit => "TaskSubmit",
            TaskType::TaskLongSubmit => "TaskLongSubmit",
            TaskType::TaskImmediate => "TaskImmediate",
            TaskType::TaskIo => "TaskIo",
            TaskType::TaskExec => "TaskExec",
            TaskType::SchedBlockOn => "SchedBlockOn",
        };
        s.push_str(&format!(
            "{}: {}, ",
            task_type_str,
            counter.load(Ordering::Relaxed)
        ));
    }
    s
}

#[derive(Debug)]
pub(crate) struct WorkStealingThread {
    thread_only_inj: Arc<crossbeam_deque::Injector<Runnable<usize>>>,
    imm_inj: Arc<crossbeam_deque::Injector<Runnable<usize>>>,
    work_inj: Arc<crossbeam_deque::Injector<Runnable<usize>>>,
    work_stealers: Vec<crossbeam_deque::Stealer<Runnable<usize>>>,
    work_q: Worker<Runnable<usize>>,
    work_flag: Arc<AtomicU8>,
    status: Arc<AtomicU8>,
    panic: Arc<AtomicU8>,
    progress_hook: Arc<HookCell>,
    /// this worker's index in `parking` (worker 0 never parks)
    index: usize,
    parking: Arc<IdleParking>,
}

/// The schedule function of a foreground task: queue it on `inj` and wake a parked worker (IDLE-PARK1). No wake when
/// the task rescheduled itself on a worker of this pool, which goes back to the queues right after (see `idle_park`).
fn fg_schedule(
    inj: Arc<crossbeam_deque::Injector<Runnable<usize>>>,
    parking: Arc<IdleParking>,
) -> WithInfo<impl Fn(Runnable<usize>, ScheduleInfo) + Send + Sync + 'static> {
    WithInfo(move |runnable, info: ScheduleInfo| {
        inj.push(runnable);
        if !(info.woken_while_running && on_pool_worker(&parking)) {
            parking.notify();
        }
    })
}

thread_local! {
    /// The parking lot of the pool this thread is a worker of (its address), 0 on any other thread.
    static POOL_WORKER_OF: Cell<usize> = const { Cell::new(0) };
}

fn on_pool_worker(parking: &Arc<IdleParking>) -> bool {
    POOL_WORKER_OF.with(|p| p.get()) == Arc::as_ptr(parking) as usize
}

impl WorkStealingThread {
    /// IDLE-PARK1, called when this worker has run no foreground task for the spin budget: empty the local queue,
    /// announce, re-check the shared queues (running what it takes from them) and park if nothing there was foreground
    /// work. Returns `None` if it found work (stay awake), or how the park ended. See `idle_park` for the race argument.
    fn idle_park(&self) -> Option<Parked> {
        // tasks in the local queue are found only by this worker (others steal from it only while one holds the
        // injector flag), so run them all first; a foreground one means there is work
        let mut fg = false;
        while let Some(r) = self.work_q.pop() {
            fg |= (r.metadata() & BACKGROUND_TASK) == 0;
            r.run();
        }
        if fg {
            return None;
        }
        self.parking.announce(self.index);
        // after the fence in announce: a task pushed before a producer's fence is visible here, or that producer sees
        // this worker counted as a sleeper and wakes it
        let mut found = self.status.load(Ordering::SeqCst) != SchedulerStatus::Active as u8
            || self.panic.load(Ordering::SeqCst) != 0
            || !self.imm_inj.is_empty()
            || !self.thread_only_inj.is_empty();
        if !found {
            // the shared injector holds the background tasks too and cannot be peeked: take what was in it at the
            // fence, one at a time, and run it; tasks rescheduled meanwhile go behind those and are background ones
            let mut n = self.work_inj.len();
            while n > 0 {
                match self.work_inj.steal() {
                    crossbeam_deque::Steal::Success(r) => {
                        n -= 1;
                        let is_fg = (r.metadata() & BACKGROUND_TASK) == 0;
                        r.run();
                        if is_fg {
                            found = true;
                            break;
                        }
                    }
                    crossbeam_deque::Steal::Empty => break,
                    crossbeam_deque::Steal::Retry => {}
                }
            }
        }
        if found || !self.work_q.is_empty() {
            self.parking.cancel(self.index);
            return None;
        }
        Some(self.parking.park(self.index))
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn run(
        worker: WorkStealingThread,
        active_cnt: Arc<AtomicUsize>,
        // num_tasks: Arc<AtomicUsize>,
        ids: Arc<Vec<CoreId>>,
        _my_pe: usize,
    ) -> thread::JoinHandle<()> {
        let builder = thread::Builder::new().name("worker_thread".into());
        builder
            .spawn(move || {
                crate::warnings::mark_executor_worker_thread();
                // an uncaught panic unwinding out of this worker ends the process (see the guard)
                let _panic_guard = crate::lamellar_world::RuntimeThreadPanicGuard;
                let tid = LAMELLAR_THREAD_ID.with(|tid| *tid);
                // let log_name= format!("lamellar_log-pe-{}-thread-{}-", my_pe, tid);
                // file_per_thread_logger::initialize(&log_name);
                let id = ids.get(tid % ids.len().max(1)).copied();
                trace!(
                    "WorkStealing Worker thread running {:?} core: {:?} tid: {:?}",
                    std::thread::current().id(),
                    id,
                    tid
                );
                let _span = trace_span!("WorkStealingThread::run");
                if let Some(id) = id {
                    core_affinity::set_for_current(id);
                }
                POOL_WORKER_OF.with(|p| p.set(Arc::as_ptr(&worker.parking) as usize));
                worker.parking.register(worker.index);
                let may_park = worker.parking.may_park(worker.index);
                let spin = worker.parking.spin().unwrap_or_default();
                // IDLE-PARK1: when this worker last ran a foreground task (or woke); `None` while it has work
                let mut idle_since: Option<std::time::Instant> = None;
                active_cnt.fetch_add(1, Ordering::SeqCst);
                let mut rng = rand::rng();
                let t = rand::distr::Uniform::try_from(0..worker.work_stealers.len()).expect("error getting uniform distribution");
                let mut timer = std::time::Instant::now();
                while worker.panic.load(Ordering::SeqCst) == 0
                    && (
                        worker.status.load(Ordering::SeqCst) == SchedulerStatus::Active as u8
                            || !(worker.work_q.is_empty()
                                && worker.work_inj.is_empty()
                                && worker.imm_inj.is_empty()
                                && worker.thread_only_inj.is_empty())
                        // || num_tasks.load(Ordering::SeqCst) > 1
                    )
                {
                    let omsg = if !worker.imm_inj.is_empty() {
                        worker.imm_inj.steal().success()
                    } else {
                        match worker
                            .thread_only_inj
                            .steal_batch_and_pop(&worker.work_q)
                            .success()
                        {
                            Some(runnable) => Some(runnable),
                            None => worker.work_q.pop().or_else(|| {
                                if worker.work_flag.compare_exchange(
                                    0,
                                    1,
                                    Ordering::SeqCst,
                                    Ordering::Relaxed,
                                ) == Ok(0)
                                {
                                    let ret = if worker.work_inj.len() < worker.work_stealers.len() * 5 {
                                        worker.work_inj.steal_batch_and_pop(&worker.work_q).success()
                                    } else {
                                        worker.work_inj.steal().success()
                                    };
                                    worker.work_flag.store(0, Ordering::SeqCst);
                                    ret
                                } else {
                                    worker.work_stealers[t.sample(&mut rng)].steal().success()
                                }
                            }),
                        }
                    };

                    if let Some(runnable) = omsg {
                        if worker.status.load(Ordering::SeqCst) == SchedulerStatus::Finished as u8
                            && timer.elapsed().as_secs_f64() > config().deadlock_warning_timeout
                        {
                            println!("runnable {:?}", runnable);
                            println!(
                                "work_q size {:?} work inj size {:?} imm_inj size {:?} launched_tasks {:?} finished_tasks {:?} {:?}",
                                worker.work_q.len(),
                                worker.work_inj.len(),
                                worker.imm_inj.len(),
                                task_launched_to_string(),
                                task_finished_to_string(),
                                io_task_stats(),
                                // num_tasks.load(Ordering::SeqCst)
                            );
                            timer = std::time::Instant::now();
                        }
                        if may_park && (runnable.metadata() & BACKGROUND_TASK) == 0 {
                            idle_since = None;
                        }
                        runnable.run();
                    } else if let Some(hook) = worker.progress_hook.0.get() {
                        // D5 follow-up: this per-thread steal loop is a separate, hand-rolled
                        // duplicate of exec_task()'s steal logic and historically never called
                        // the progress hook at all on a steal miss (just thread::yield_now()).
                        // Since persistent worker threads -- not one-off exec_task() callers
                        // like wait_all() -- are what actually idle in steady state, this meant
                        // the hook could go uncalled indefinitely: confirmed via gdb on a real
                        // hang (put_buffer_test UnsafeArray np=2) where every worker thread sat
                        // in this exact steal-miss/yield_now loop, zero threads ever inside any
                        // UCX progress call, while a completion already on the wire never got
                        // noticed because nobody ever called ucp_worker_progress again.
                        if !IN_PROGRESS_HOOK.replace(true) {
                            hook();
                            IN_PROGRESS_HOOK.set(false);
                        }
                    }
                    if may_park && idle_since.is_none_or(|t| t.elapsed() >= spin) {
                        let now = std::time::Instant::now();
                        match idle_since {
                            None => idle_since = Some(now),
                            Some(_) if worker.status.load(Ordering::SeqCst) == SchedulerStatus::Active as u8 => {
                                idle_since = match worker.idle_park() {
                                    // found work: start counting again
                                    None => Some(now),
                                    // a producer queued a task: spin for the full budget again
                                    Some(Parked::Woken) => Some(std::time::Instant::now()),
                                    // timed out: one pass over the queues (this loop), then park again at once
                                    Some(Parked::TimedOut) => {
                                        let t = std::time::Instant::now();
                                        Some(t.checked_sub(spin).unwrap_or(t))
                                    }
                                };
                                continue;
                            }
                            Some(_) => {}
                        }
                    }
                    if worker.status.load(Ordering::SeqCst) == SchedulerStatus::Finished as u8
                        && timer.elapsed().as_secs_f64() > config().deadlock_warning_timeout
                        && (!worker.work_q.is_empty() || !worker.work_inj.is_empty())
                    {
                        println!(
                            "work_q size {:?} work inj size {:?} imm_inj size {:?} launched_tasks {:?} finished_tasks {:?}",
                            worker.work_q.len(),
                            worker.work_inj.len(),
                            worker.imm_inj.len(),
                            task_launched_to_string(),
                            task_finished_to_string(),
                            // num_tasks.load(Ordering::SeqCst)
                        );
                        timer = std::time::Instant::now();
                    }
                    std::thread::yield_now();
                }
                active_cnt.fetch_sub(1, Ordering::SeqCst);
                trace!("TestSchdulerWorker thread shutting down");
                // #[cfg(feature = "enable-prof")]
                // lamellar_prof::fini_prof!();
            })
            .unwrap()
    }
}

#[derive(Debug)]
pub(crate) struct WorkStealing {
    orig_num_threads: usize,
    max_num_threads: usize,
    threads: Vec<thread::JoinHandle<()>>,
    thread_injs: Vec<Arc<crossbeam_deque::Injector<Runnable<usize>>>>,
    imm_inj: Arc<crossbeam_deque::Injector<Runnable<usize>>>,
    work_inj: Arc<crossbeam_deque::Injector<Runnable<usize>>>,
    work_stealers: Vec<crossbeam_deque::Stealer<Runnable<usize>>>,
    work_flag: Arc<AtomicU8>,
    status: Arc<AtomicU8>,
    active_cnt: Arc<AtomicUsize>,
    panic: Arc<AtomicU8>,
    progress_hook: Arc<HookCell>,
    parking: Arc<IdleParking>,
}

#[derive(Default)]
struct HookCell(OnceLock<ProgressHook>);
impl std::fmt::Debug for HookCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HookCell({})", self.0.get().is_some())
    }
}

thread_local! {
    // a hook may reach code that waits again; only the outermost wait drives progress
    static IN_PROGRESS_HOOK: Cell<bool> = const { Cell::new(false) };
}

impl LamellarExecutor for WorkStealing {
    fn spawn_task<F>(&self, task: F, executor: Arc<Executor>) -> LamellarTask<F::Output>
    where
        F: Future<Output: Send> + Send + 'static,
    {
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::Spawn)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let task_id = TASK_ID.fetch_add(1, Ordering::Relaxed);
        trace!(target: "collective", "executor spawn task id: {:?}", task_id);
        // trace_span!("spawn_task").in_scope(|| {
        let schedule = fg_schedule(self.work_inj.clone(), self.parking.clone());
        let (runnable, task) = Builder::new().metadata(task_id).spawn(
            move |_task_id| {
                async move {
                    trace!(target: "collective", "starting spawn task id: {:?} ", task_id);
                    let res = task.await;
                    stats!(
                        TASKS_FINISHED
                            .get(&TaskType::Spawn)
                            .unwrap()
                            .fetch_add(1, Ordering::Relaxed)
                    );
                    trace!(target: "collective", "finished spawn task id: {:?} ", task_id);
                    res
                }
                .instrument(trace_span!("Spawned Task", task_id = task_id))
            },
            schedule,
        );

        runnable.schedule();
        LamellarTask {
            task: LamellarTaskInner::LamellarTask(Some(task)),
            executor,
            task_id,
        }
        // })
    }

    fn submit_long_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::LongSubmit)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let task_id = TASK_ID.fetch_add(1, Ordering::Relaxed);
        // trace!("submit long task id: {:?}", task_id);
        // trace_span!("submit_task").in_scope(|| {
        // a background task (IDLE-PARK1): it polls and yields for good, so it does not count as work and wakes no one
        let work_inj = self.work_inj.clone();
        let schedule = move |runnable| work_inj.push(runnable);
        let (runnable, task) = Builder::new().metadata(task_id | BACKGROUND_TASK).spawn(
            move |_task_id| {
                async move {
                    // trace!("starting long submit task id: {:?} ", task_id);
                    let res = task.await;
                    stats!(
                        TASKS_FINISHED
                            .get(&TaskType::LongSubmit)
                            .unwrap()
                            .fetch_add(1, Ordering::Relaxed)
                    );
                    // trace!("finished long submit task id: {:?} ", task_id);
                    res
                }
                .instrument(trace_span!("Submitted Task", task_id = task_id))
            },
            schedule,
        );

        runnable.schedule();
        task.detach();
        // });
    }
    fn submit_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::Submit)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let task_id = TASK_ID.fetch_add(1, Ordering::Relaxed);
        trace!(target: "collective", " submit task id: {:?}", task_id);
        // trace_span!("submit_task").in_scope(|| {
        let schedule = fg_schedule(self.work_inj.clone(), self.parking.clone());
        let (runnable, task) = Builder::new().metadata(task_id).spawn(
            move |_task_id| {
                async move {
                    trace!(target: "collective", "starting submit task id: {:?} ", task_id);
                    let res = task.await;
                    stats!(
                        TASKS_FINISHED
                            .get(&TaskType::Submit)
                            .unwrap()
                            .fetch_add(1, Ordering::Relaxed)
                    );
                    trace!(target: "collective", "finished submit task id: {:?} ", task_id);
                    res
                }
                .instrument(trace_span!("Submitted Task", task_id = task_id))
            },
            schedule,
        );

        runnable.schedule();
        task.detach();
        // });
    }

    fn submit_task_thread<F>(&self, task: F, tid: usize)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::Submit)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let task_id = TASK_ID.fetch_add(1, Ordering::Relaxed);
        trace!(target: "collective", "submit task thread id: {:?} task id: {:?}", tid, task_id);
        // trace_span!("submit_task_thread").in_scope(|| {
        // queue 0 is the main thread's, queue `w + 1` worker `w`'s: wake that worker if it is parked
        let work_inj = self.thread_injs[tid].clone();
        let parking = self.parking.clone();
        let schedule = WithInfo(move |runnable, info: ScheduleInfo| {
            work_inj.push(runnable);
            if tid > 0 && !(info.woken_while_running && on_pool_worker(&parking)) {
                parking.notify_worker(tid - 1);
            }
        });
        let (runnable, task) =
            Builder::new().metadata(task_id).spawn(
                move |_task_id| {
                    async move {
                    trace!(target: "collective", "starting thread submit task id: {:?} ", task_id);
                    let res = task.await;
                    stats!(TASKS_FINISHED
                        .get(&TaskType::Submit)
                        .unwrap()
                        .fetch_add(1, Ordering::Relaxed));
                    trace!(target: "collective", "finished thread submit task id: {:?} ", task_id);
                    res
                }
                .instrument(trace_span!("Submitted Task", task_id = task_id))
                },
                schedule,
            );

        runnable.schedule();
        task.detach();
        // });
    }

    fn submit_io_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::IO)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let task_id = TASK_ID.fetch_add(1, Ordering::Relaxed);
        trace!("submitting IO task id: {:?}", task_id);
        // trace!("submit IO task id: {:?}", task_id);
        // trace_span!("submit_io_task:").in_scope(|| {
        let schedule = fg_schedule(self.work_inj.clone(), self.parking.clone());
        let (runnable, task) = Builder::new().metadata(task_id).spawn(
            move |_task_id| {
                async move {
                    // trace!("starting IO task id: {:?} ", task_id);
                    let res = task.await;
                    stats!(
                        TASKS_FINISHED
                            .get(&TaskType::IO)
                            .unwrap()
                            .fetch_add(1, Ordering::Relaxed)
                    );
                    // trace!("finished IO task id: {:?} ", task_id);
                    res
                }
                .instrument(trace_span!("IO Task", task_id = task_id))
            },
            schedule,
        );

        runnable.schedule();
        task.detach();
        // });
    }

    fn submit_immediate_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::Immediate)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let task_id = TASK_ID.fetch_add(1, Ordering::Relaxed);
        // trace!("submit immediate task id: {:?}", task_id);
        // trace_span!("submit_immediate_task").in_scope(|| {
        let schedule = fg_schedule(self.imm_inj.clone(), self.parking.clone());
        let (runnable, task) = Builder::new().metadata(task_id).spawn(
            move |_task_id| {
                async move {
                    // trace!("starting immediate task id: {:?} ", task_id);
                    let res = task.await;
                    stats!(
                        TASKS_FINISHED
                            .get(&TaskType::Immediate)
                            .unwrap()
                            .fetch_add(1, Ordering::Relaxed)
                    );
                    // trace!("finished immediate task id: {:?} ", task_id);
                    res
                }
                .instrument(trace_span!("Immediate Task", task_id = task_id))
            },
            schedule,
        );

        runnable.schedule();
        // runnable.run(); //try to run immediately
        task.detach();
        // });
    }

    /// Runs `fut` on the calling thread only, helping the pool (`exec_task`) while it waits, and aborts the process
    /// if a panic unwinds out of the wait loop while `fut` is still live. See `scheduler::block_on` (BE-SCHED1).
    fn block_on<F: Future>(&self, fut: F) -> F::Output {
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::BlockOn)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let task_id = TASK_ID.fetch_add(1, Ordering::Relaxed);
        trace!(target: "collective", "executor block_on task id: {:?}", task_id);
        let fut = async move {
            trace!(target: "collective","starting block on task id: {:?} ", task_id);
            let res = fut.await;
            stats!(
                TASKS_FINISHED
                    .get(&TaskType::BlockOn)
                    .unwrap()
                    .fetch_add(1, Ordering::Relaxed)
            );
            trace!(target: "collective", "finished block on task id: {:?} ", task_id);
            res
        }
        .instrument(trace_span!("Block OnTask", task_id = task_id));
        let output = block_on_local(fut, task_id, || self.exec_task());
        trace!(target: "collective", "executor block_on task id: {:?} finished", task_id);
        output
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn shutdown(&self) {
        trace!(target: "drop", "entering shutdown");
        self.parking.wake_all();
        while self.panic.load(Ordering::SeqCst) == 0 && self.active_cnt.load(Ordering::Relaxed) > 0
        {
            //num active threads
            self.exec_task();
            std::thread::yield_now()
        }
        trace!(target: "drop", "leaving shutdown");
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn force_shutdown(&self) {
        trace!(target: "drop", "entering force_shutdown");
        self.parking.wake_all();

        // trace!("work stealing shutting down {:?}",self.status());
        let my_id = std::thread::current().id();
        if self.threads.iter().any(|e| e.thread().id() == my_id) {
            self.active_cnt.fetch_sub(1, Ordering::SeqCst); // I paniced so I wont actually decrement
        } else {
            while self.active_cnt.load(Ordering::Relaxed) > 0 {
                //num active threads
                self.exec_task();
                std::thread::yield_now()
            }
        }
        // trace!(
        //    "work stealing shut down {:?} {:?} {:?}",
        //     self.status(),
        //     self.active_cnt.load(Ordering::Relaxed),
        //     self.active_cnt.load(Ordering::Relaxed)
        // );
        trace!(target: "drop", "leaving force_shutdown");
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_task(&self) {
        let mut rng = rand::rng();
        let t = rand::distr::Uniform::try_from(0..self.work_stealers.len())
            .expect("error getting uniform distribution");
        let ret = if !self.imm_inj.is_empty() {
            self.imm_inj.steal().success()
        } else {
            match self.thread_injs[0].steal().success() {
                Some(runnable) => Some(runnable),
                None => {
                    if self
                        .work_flag
                        .compare_exchange(0, 1, Ordering::SeqCst, Ordering::Relaxed)
                        == Ok(0)
                    {
                        let ret = self.work_inj.steal().success();
                        self.work_flag.store(0, Ordering::SeqCst);
                        ret
                    } else {
                        self.work_stealers[t.sample(&mut rng)].steal().success()
                    }
                }
            }
        };
        if let Some(runnable) = ret {
            runnable.run();
        } else if let Some(hook) = self.progress_hook.0.get()
            && !IN_PROGRESS_HOOK.replace(true)
        {
            hook();
            IN_PROGRESS_HOOK.set(false);
        }
    }

    fn set_progress_hook(&self, hook: ProgressHook) {
        let _ = self.progress_hook.0.set(hook);
    }

    fn wake_idle(&self) {
        self.parking.wake_all();
    }

    fn num_workers(&self) -> usize {
        self.orig_num_threads
    }

    // fn active(&self) -> bool {
    //     self.status.load(Ordering::SeqCst) == SchedulerStatus::Active as u8
    //         || self.active_cnt.load(Ordering::Relaxed) > 0
    // }
}

impl WorkStealing {
    pub(crate) fn new(
        num_workers: usize,
        status: Arc<AtomicU8>,
        panic: Arc<AtomicU8>,
        my_pe: usize,
    ) -> WorkStealing {
        let core_ids = crate::scheduler::placement::core_ids_for(my_pe);
        let tid = LAMELLAR_THREAD_ID.with(|tid| *tid);
        let id = core_ids.get(tid % core_ids.len().max(1)).copied();
        if let Some(id) = id {
            core_affinity::set_for_current(id);
        }
        trace!(
            "WorkStealing Main thread running {:?} core: {:?} tid: {:?}",
            std::thread::current().id(),
            id,
            tid
        );
        // trace!("new work stealing queue");
        let max_num_threads = std::cmp::max(1, num_workers - 1); // the main thread does work during blocking_ons and wait_alls
        let (spin, park_max) = crate::env_var::idle_policy();
        let mut ws = WorkStealing {
            orig_num_threads: num_workers,
            max_num_threads,
            threads: Vec::new(),
            thread_injs: Vec::new(),
            imm_inj: Arc::new(crossbeam_deque::Injector::new()),
            work_inj: Arc::new(crossbeam_deque::Injector::new()),
            work_stealers: Vec::new(),
            work_flag: Arc::new(AtomicU8::new(0)),
            status,
            active_cnt: Arc::new(AtomicUsize::new(0)),
            panic,
            progress_hook: Arc::new(HookCell::default()),
            parking: Arc::new(IdleParking::new(max_num_threads, spin, park_max)),
        };
        ws.init(Arc::new(core_ids), my_pe);
        ws
    }
    // //#[tracing::instrument(skip_all)]
    fn init(&mut self, core_ids: Arc<Vec<CoreId>>, my_pe: usize) {
        let mut work_workers: std::vec::Vec<crossbeam_deque::Worker<Runnable<usize>>> = vec![];
        for _i in 0..self.max_num_threads {
            let work_worker: crossbeam_deque::Worker<Runnable<usize>> =
                crossbeam_deque::Worker::new_fifo();
            self.work_stealers.push(work_worker.stealer());
            work_workers.push(work_worker);
            let thread_inj = Arc::new(crossbeam_deque::Injector::new());
            self.thread_injs.push(thread_inj);
        }
        self.thread_injs
            .push(Arc::new(crossbeam_deque::Injector::new()));

        // No panic hook of its own: the world installs the process's one hook, which chains to the previous hook,
        // before it builds the executor (H-17). A hook here would wrap that one and exit on every panic.
        // let core_ids = match core_affinity::get_core_ids() {
        //     Some(core_ids) => core_ids,
        //     None => {
        //         vec![core_affinity::CoreId { id: 0 }]
        //     }
        // };
        // trace!("core_ids: {:?}",core_ids);
        for i in 0..self.max_num_threads {
            let work_worker = work_workers.pop().unwrap();
            let worker: WorkStealingThread = WorkStealingThread {
                thread_only_inj: self.thread_injs[i + 1].clone(),
                imm_inj: self.imm_inj.clone(),
                work_inj: self.work_inj.clone(),
                work_stealers: self.work_stealers.clone(),
                work_q: work_worker,
                work_flag: self.work_flag.clone(),
                status: self.status.clone(),
                panic: self.panic.clone(),
                progress_hook: self.progress_hook.clone(),
                index: i,
                parking: self.parking.clone(),
            };
            self.threads.push(WorkStealingThread::run(
                worker,
                self.active_cnt.clone(),
                // self.num_tasks.clone(),
                core_ids.clone(),
                my_pe,
            ));
        }
        while self.active_cnt.load(Ordering::SeqCst) != self.threads.len() {
            std::thread::yield_now();
        }
    }
}

impl Drop for WorkStealing {
    //when is this called with respect to world?
    //#[tracing::instrument(skip_all, level = "debug")]
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop WorkStealing");
        debug!("dropping work stealing");
        while let Some(thread) = self.threads.pop() {
            if thread.thread().id() != std::thread::current().id() {
                let _res = thread.join();
            }
        }
        debug!("WorkStealing Scheduler Dropped");
        trace!(target: "drop", "end drop WorkStealing");
    }
}
