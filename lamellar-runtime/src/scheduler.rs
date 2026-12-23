use crate::active_messaging::batching::BatcherType;
use crate::active_messaging::batching::adaptive_batcher::AdaptiveBatcher;
use crate::active_messaging::batching::direct_batcher::DirectBatcher;
use crate::active_messaging::batching::simple_batcher::SimpleBatcher;
use crate::active_messaging::batching::team_am_batcher::TeamAmBatcher;
use crate::active_messaging::batching::vec_simple_batcher::VecSimpleBatcher;
use crate::active_messaging::batching::vec_team_am_batcher::VecTeamAmBatcher;
use crate::active_messaging::registered_active_message::RegisteredActiveMessages;
use crate::active_messaging::*;
use crate::env_var::config;
use crate::lamellae::{Des, Lamellae, SerializedData};
use crate::scheduler::work_stealing::{TASKS_FINISHED, TASKS_LAUNCHED, TaskType};
use crate::stats;
use crate::warnings::RuntimeWarning;

use enum_dispatch::enum_dispatch;
use pin_project::pin_project;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::task::{Context, Poll};

use tracing::{debug, trace};
use zerocopy::*;

static LAMELLAR_THREAD_ID_COUNTER: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    /// A thread-local unique identifier for the current Lamellar worker thread.
    ///
    /// Each thread that accesses this value is assigned a monotonically increasing `usize`
    /// ID on first access. IDs are assigned globally across all threads in the process.
    ///
    /// This is useful for fine-grained per-thread diagnostics, pinning work to specific
    /// threads (e.g., via [`LamellarTeam::exec_am_local_thread`][crate::LamellarTeam::exec_am_local_thread]),
    /// and low-level scheduler introspection.
    ///
    /// # Examples
    ///```
    /// use lamellar::LAMELLAR_THREAD_ID;
    ///
    /// LAMELLAR_THREAD_ID.with(|id| {
    ///     println!("current thread id: {}", id);
    /// });
    ///```
    pub static LAMELLAR_THREAD_ID: usize = LAMELLAR_THREAD_ID_COUNTER.fetch_add(1, Ordering::SeqCst);
}

pub(crate) mod block_on;
#[cfg(test)]
mod block_on_tests;
pub(crate) mod idle_park;
pub(crate) mod placement;
pub(crate) mod work_stealing;
use work_stealing::WorkStealing;

pub(crate) mod work_stealing2;
use work_stealing2::WorkStealing2;

pub(crate) mod work_stealing3;
use work_stealing3::WorkStealing3;

pub(crate) mod smol_executor;
use smol_executor::SmolRt;

pub(crate) mod single_thread;
use single_thread::SingleThread;

#[cfg(feature = "tokio-executor")]
pub(crate) mod tokio_executor;
#[cfg(feature = "tokio-executor")]
use tokio_executor::TokioRt;

// ACTIVE ENUM
// since atomic enums would be another dependecy

#[repr(u8)]
#[derive(Copy, Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum SchedulerStatus {
    Active,
    Finished,
    Panic,
}

#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    serde::Serialize,
    serde::Deserialize,
    std::cmp::Eq,
    std::cmp::PartialEq,
    Hash,
    Default,
    // Pod,
    // Zeroable,
    FromBytes,
    IntoBytes,
    KnownLayout,
    Immutable,
)]
pub(crate) struct ReqId {
    pub(crate) id: usize,
    pub(crate) sub_id: usize,
}

/// Indicates the executor backend
/// Default is a work stealing executor (`LamellarWorkStealing`, `LAMELLAR_EXECUTOR=lamellar`).
/// The tokio executor (`ExecutorType::Tokio`, `tokio-executor` feature) is deprecated since 0.9.2.
#[derive(Debug)]
pub enum ExecutorType {
    /// The default work stealing executor
    LamellarWorkStealing,
    /// Experimental numa-aware(ish) work stealing executor
    #[deprecated(
        since = "0.9.2",
        note = "experimental and unmaintained, slower than `LamellarWorkStealing` (`lamellar`) in most configurations; will be removed in 0.10"
    )]
    LamellarWorkStealing2,
    /// Experimental numa-aware(ish) work stealing executor
    #[deprecated(
        since = "0.9.2",
        note = "experimental and unmaintained, slower than `LamellarWorkStealing` (`lamellar`) in most configurations; will be removed in 0.10"
    )]
    LamellarWorkStealing3,
    /// executor built on the smol `async-executor` crate
    Smol,
    #[cfg(feature = "tokio-executor")]
    #[cfg_attr(docsrs, doc(cfg(feature = "tokio-executor")))]
    /// The tokio executor (deprecated since 0.9.2)
    ///
    /// Lamellar runs its tasks on a private tokio runtime that it builds itself; it does not run on an application's
    /// runtime. To use Lamellar from a tokio application, keep the default `lamellar` executor: `.await` Lamellar
    /// handles from tokio tasks (they are ordinary futures), and make blocking calls (`world.block_on`, `.block()`)
    /// from `tokio::task::spawn_blocking`.
    ///
    /// Do not call `block_on` (or a blocking `.block()`) from a thread that is driving async tasks: inside an active
    /// message or a spawned task, or under `#[tokio::main]`. Tokio panics there ("Cannot start a runtime from within a
    /// runtime"); `.await` the future instead. Inside `tokio::task::block_in_place` and on `spawn_blocking` threads it is
    /// allowed. Debug builds detect the forbidden case and panic with a Lamellar message that says so.
    #[deprecated(
        since = "0.9.2",
        note = "the tokio executor will be removed in 0.10 unless a user needs it; use the default `LamellarWorkStealing` (`lamellar`) executor, and from a tokio application `.await` Lamellar handles and make blocking calls from `spawn_blocking`"
    )]
    Tokio,
    /// Run every submitted future inline on the calling thread (no worker threads).
    SingleThread,
    // Dyn(impl LamellarExecutor),
}

#[derive(Debug)]
#[pin_project]
/// A LamellarTask is a wrapper around a future that is being executed by the Lamellar scheduler.
/// LamellarTasks can be either awaited or blocked on.
pub struct LamellarTask<T> {
    #[pin]
    pub(crate) task: LamellarTaskInner<T>,
    pub(crate) executor: Arc<Executor>,
    task_id: usize,
}

// No hand-written Send/Sync: the fields are `LamellarTaskInner<T>` (see its impls) and `Arc<Executor>`, so the auto
// traits give exactly the bounds the old `unsafe impl`s stated. Checked here:
const _: () = {
    const fn send<T: Send>() {}
    const fn sync<T: Sync>() {}
    #[allow(dead_code)]
    fn bounds<T: Send + 'static, U: Sync + 'static>() {
        send::<LamellarTask<T>>();
        sync::<LamellarTask<U>>();
    }
};

impl<T> LamellarTask<T> {
    /// Calls the underlying scheduler block_on method to block the current thread until the task is completed.
    pub fn block(self) -> T {
        RuntimeWarning::BlockingCall("LamellarTask::block", "<task>.await").print();
        debug!(target: "collective", "LamellarTask::block called task_id: {:?} ", self.task_id);
        let _running = crate::warnings::RunningTasks::enter();
        self.executor.clone().block_on(self)
    }
}

impl<T> Future for LamellarTask<T> {
    type Output = T;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let task_id = self.task_id;
        let results = self.project().task.poll(cx);
        if let Poll::Ready(_) = results {
            debug!(target: "collective", "LamellarTask::poll finished task_id: {:?} ", task_id);
        }
        results
    }
}

#[derive(Debug)]
pub(crate) enum LamellarTaskInner<T> {
    /// Already-complete result; no executor task behind it.
    // only `Scheduler::ready_task` (shmem) creates this, but every task operation matches on it
    Finished(Option<T>),
    LamellarTask(Option<async_task::Task<T, usize>>),
    SmolTask(Option<async_executor::Task<T>>),
    #[cfg(feature = "tokio-executor")]
    TokioTask(tokio::task::JoinHandle<T>),
}

// SAFETY: `Finished` holds a `T` and the other variants are join handles of a `T` (async_task / async_executor:
// `Send` for `T: Send`, `Sync` for any `T`; tokio: both for `T: Send`), so moving the value needs `T: Send`, as stated.
unsafe impl<T: Send> Send for LamellarTaskInner<T> {}
// SAFETY: a `&LamellarTaskInner<T>` exposes `T` only through the derived `Debug` (`&T` of `Finished`), which needs
// `T: Sync`. The handles are used only through `Pin<&mut Self>` (`poll`) or by value (`Drop`), so tokio's stricter
// `JoinHandle: Sync` bound (`T: Send`) is never relied on for shared access.
unsafe impl<T: Sync> Sync for LamellarTaskInner<T> {}
// Every variant is Unpin regardless of T (join handles are, and a Finished value is only ever
// moved out, never pinned), so keep LamellarTask<T> Unpin for all T as it was before Finished.
impl<T> Unpin for LamellarTaskInner<T> {}

impl<T> Drop for LamellarTaskInner<T> {
    fn drop(self: &mut Self) {
        // let mut dropped = LamellarTaskInner::Dropped;

        // std::mem::swap(&mut dropped, self);
        match self {
            LamellarTaskInner::Finished(_) => {}
            LamellarTaskInner::LamellarTask(task) => {
                task.take().expect("task already taken").detach();
            }
            LamellarTaskInner::SmolTask(task) => {
                // dropping an async_executor task cancels it; detach so dropping a
                // LamellarTask leaves the work running, as with the other executors
                if let Some(task) = task.take() {
                    task.detach();
                }
            }
            #[cfg(feature = "tokio-executor")]
            LamellarTaskInner::TokioTask(_task) => {}
        }
    }
}

impl<T> Future for LamellarTaskInner<T> {
    type Output = T;
    // `LamellarTaskInner` is `Unpin` (above) and so is every join handle, so no unchecked pinning is needed.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.get_mut() {
            LamellarTaskInner::Finished(val) => {
                Poll::Ready(val.take().expect("LamellarTask polled after completion"))
            }
            LamellarTaskInner::LamellarTask(task) => {
                if let Some(task) = task {
                    Pin::new(task).poll(cx)
                } else {
                    unreachable!()
                }
            }
            LamellarTaskInner::SmolTask(task) => {
                Pin::new(task.as_mut().expect("task already taken")).poll(cx)
            }
            #[cfg(feature = "tokio-executor")]
            LamellarTaskInner::TokioTask(task) => match Pin::new(task).poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(res) => Poll::Ready(res.expect("tokio task failed")),
            },
        }
    }
}

/// Lamellae progress run by threads waiting in block_on/exec_task when no task is queued;
/// returns the amount of work done
pub(crate) type ProgressHook = Box<dyn Fn() -> usize + Send + Sync>;

#[enum_dispatch]
pub(crate) trait LamellarExecutor {
    fn spawn_task<F>(&self, future: F, executor: Arc<Executor>) -> LamellarTask<F::Output>
    where
        F: Future<Output: Send> + Send + 'static;

    fn submit_task<F>(&self, future: F)
    where
        F: Future<Output: Send> + Send + 'static;

    fn submit_task_thread<F>(&self, future: F, tid: usize)
    where
        F: Future<Output: Send> + Send + 'static;

    fn submit_long_task<F>(&self, future: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        self.submit_task(future)
    }

    fn submit_io_task<F>(&self, future: F)
    where
        F: Future<Output: Send> + Send + 'static;

    fn submit_immediate_task<F>(&self, future: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        Self::submit_task(self, future)
    }

    fn exec_task(&self) {
        std::thread::yield_now();
    }

    /// Install a progress hook (executors without a spin-wait loop ignore it)
    // only the shmem backend installs a hook, but the work-stealing executor's spin-wait loop always has the cell
    fn set_progress_hook(&self, _hook: ProgressHook) {}

    /// Wake worker threads that sleep while idle (IDLE-PARK1), e.g. at shutdown; a no-op for executors that never park
    fn wake_idle(&self) {}

    fn block_in_place<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        f()
    }

    fn block_on<F: Future>(&self, future: F) -> F::Output;

    // fn set_max_workers(&mut self, num_workers: usize);
    fn num_workers(&self) -> usize;
    fn shutdown(&self);
    fn force_shutdown(&self);
    // #[allow(dead_code)]
    // fn active(&self) -> bool;
}

#[enum_dispatch(LamellarExecutor)]
#[derive(Debug)]
pub(crate) enum Executor {
    WorkStealing(WorkStealing),
    WorkStealing2(WorkStealing2),
    WorkStealing3(WorkStealing3),
    Smol(SmolRt),
    #[cfg(feature = "tokio-executor")]
    Tokio(TokioRt),
    SingleThread(SingleThread),
}

#[derive(Debug)]
pub(crate) struct Scheduler {
    pub(crate) executor: Arc<Executor>,
    active_message_engine: RegisteredActiveMessages, //we can eventually abstract this around the ActiveMessageEngine trait but no need currently
    num_ams: Arc<AtomicUsize>,
    max_ams: Arc<AtomicUsize>,
    num_tasks: Arc<AtomicUsize>,
    max_tasks: Arc<AtomicUsize>,
    am_stall_mark: Arc<AtomicUsize>,
    status: Arc<AtomicU8>,
    panic: Arc<AtomicU8>,
    // long running tasks owned by the lamellae (excluded from activity checks)
    lamellae_tasks: AtomicUsize,
}

impl Scheduler {
    /// Whether this scheduler runs the single thread executor, however it was chosen (`LAMELLAR_EXECUTOR`, the world
    /// builder, or a thread count of 1 with the work stealing executor).
    #[allow(dead_code)]
    pub(crate) fn is_single_thread(&self) -> bool {
        matches!(*self.executor, Executor::SingleThread(_))
    }

    /// Whether a thread spinning in a blocking wait (`wait_all`) should run queued tasks while it waits. The main thread
    /// always does. With the single thread executor every waiting thread must: it has no worker threads, so a program's
    /// own `std::thread` waiting in `wait_all` (while the main thread is busy elsewhere, e.g. joining it) is the only
    /// thread that can run the tasks it waits for, including the one that serves incoming messages (SCHED-ST1).
    pub(crate) fn runs_tasks_while_waiting(&self) -> bool {
        self.is_single_thread() || std::thread::current().id() == *crate::MAIN_THREAD
    }

    pub(crate) fn new(
        executor: Arc<Executor>,
        active_message_engine: RegisteredActiveMessages,
        am_stall_mark: Arc<AtomicUsize>,
        status: Arc<AtomicU8>,
        panic: Arc<AtomicU8>,
    ) -> Self {
        Self {
            executor,
            active_message_engine,
            num_ams: Arc::new(AtomicUsize::new(0)),
            max_ams: Arc::new(AtomicUsize::new(0)),
            num_tasks: Arc::new(AtomicUsize::new(0)),
            max_tasks: Arc::new(AtomicUsize::new(0)),
            am_stall_mark,
            status,
            panic,
            lamellae_tasks: AtomicUsize::new(3), // Comm Task, Alloc Task, Error Task
        }
    }

    /// Let waiting threads drive lamellae progress directly (first hook wins)
    pub(crate) fn set_progress_hook(&self, hook: ProgressHook) {
        self.executor.set_progress_hook(hook);
    }

    /// Set how many long running tasks the lamellae keeps alive (default 3)
    pub(crate) fn set_lamellae_tasks(&self, n: usize) {
        self.lamellae_tasks.store(n, Ordering::SeqCst);
    }

    pub(crate) fn increment_stall_mark(&self) -> usize {
        self.am_stall_mark.fetch_add(1, Ordering::Release)
    }
    pub(crate) fn submit_am(&self, am: Am) {
        let Some(am) = self.active_message_engine.try_sink(am) else {
            return;
        };
        let num_ams = self.num_ams.clone();
        let am_stall_mark = self.increment_stall_mark();
        let ame = self.active_message_engine.clone();
        num_ams.fetch_add(1, Ordering::Relaxed);
        let am_id = self.max_ams.fetch_add(1, Ordering::Relaxed);
        trace!(target: "tasks", "[AM_ID {am_id}] launched");
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::AmSubmit)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        // println!("am ptr {:p} ", &am);
        let am_future = async move {
            // nobody awaits this task, so a panic it does not catch itself ends the process (see the guard)
            let _panic_guard = crate::lamellar_world::RuntimeThreadPanicGuard;
            trace!(target: "tasks", "[AM_ID {am_id}] execing");
            ame.process_msg(am, am_stall_mark, false).await;
            num_ams.fetch_sub(1, Ordering::Relaxed);
            stats!(
                TASKS_FINISHED
                    .get(&TaskType::AmSubmit)
                    .unwrap()
                    .fetch_add(1, Ordering::Relaxed)
            );
            trace!(target: "tasks", "[AM_ID {am_id}] finished");
        };
        self.executor.submit_task(am_future);
    }

    pub(crate) fn submit_am_thread(&self, am: Am, tid: usize) {
        let num_ams = self.num_ams.clone();
        let am_stall_mark = self.increment_stall_mark();
        let ame = self.active_message_engine.clone();
        num_ams.fetch_add(1, Ordering::Relaxed);
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::AmSubmit)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let am_id = self.max_ams.fetch_add(1, Ordering::Relaxed);
        trace!(target: "tasks", "[AM_ID {am_id}] launched on thread {tid}");
        let am_future = async move {
            // nobody awaits this task, so a panic it does not catch itself ends the process (see the guard)
            let _panic_guard = crate::lamellar_world::RuntimeThreadPanicGuard;
            trace!(target: "tasks", "[AM_ID {am_id}] execing on thread {tid}");
            ame.process_msg(am, am_stall_mark, false).await;
            num_ams.fetch_sub(1, Ordering::Relaxed);
            stats!(
                TASKS_FINISHED
                    .get(&TaskType::AmSubmit)
                    .unwrap()
                    .fetch_add(1, Ordering::Relaxed)
            );
            trace!(target: "tasks", "[AM_ID {am_id}] finished on thread {tid}");
        };
        self.executor.submit_task_thread(am_future, tid);
    }

    #[expect(dead_code)]
    pub(crate) fn submit_am_immediate(&self, am: Am) {
        let num_ams = self.num_ams.clone();
        let am_stall_mark = self.increment_stall_mark();
        let ame = self.active_message_engine.clone();
        num_ams.fetch_add(1, Ordering::Relaxed);
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::AmImmediate)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let am_id = self.max_ams.fetch_add(1, Ordering::Relaxed);
        trace!(target: "tasks", "[AM_ID {am_id}] launched immediate");
        let am_future = async move {
            // nobody awaits this task, so a panic it does not catch itself ends the process (see the guard)
            let _panic_guard = crate::lamellar_world::RuntimeThreadPanicGuard;
            trace!(target: "tasks", "[AM_ID {am_id}] execing immediate");
            ame.process_msg(am, am_stall_mark, false).await;
            num_ams.fetch_sub(1, Ordering::Relaxed);
            stats!(
                TASKS_FINISHED
                    .get(&TaskType::AmImmediate)
                    .unwrap()
                    .fetch_add(1, Ordering::Relaxed)
            );
            trace!(target: "tasks", "[AM_ID {am_id}] finished immediate");
        };
        self.executor.submit_immediate_task(am_future);
    }

    #[expect(dead_code)]
    pub(crate) async fn exec_am(&self, am: Am) {
        let am_stall_mark = self.increment_stall_mark();
        let ame = self.active_message_engine.clone();
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::AmExec)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        self.num_ams.fetch_add(1, Ordering::Relaxed);
        let am_id = self.max_ams.fetch_add(1, Ordering::Relaxed);
        trace!(target: "tasks", "[AM_ID {am_id}] launched");
        trace!(target: "tasks", "[AM_ID {am_id}] execing");
        ame.process_msg(am, am_stall_mark, false).await;
        self.num_ams.fetch_sub(1, Ordering::Relaxed);
        stats!(
            TASKS_FINISHED
                .get(&TaskType::AmExec)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        trace!(target: "tasks", "[AM_ID {am_id}] finished");
    }

    pub(crate) fn submit_remote_am(&self, data: SerializedData, lamellae: &Arc<Lamellae>) {
        let num_ams = self.num_ams.clone();
        let ame = self.active_message_engine.clone();
        num_ams.fetch_add(1, Ordering::Relaxed);
        let am_id = self.max_ams.fetch_add(1, Ordering::Relaxed);
        trace!(target: "tasks", "[AM_ID {am_id}] launched remote");
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::AmRemote)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let lamellae_clone = lamellae.clone();
        trace!(target: "lamellae_debug", "submit_remote_am:  lamellae cnt: {:?}", Arc::strong_count(lamellae));

        let am_future = async move {
            // nobody awaits this task, so a panic it does not catch itself ends the process (see the guard)
            let _panic_guard = crate::lamellar_world::RuntimeThreadPanicGuard;
            trace!(target: "tasks", "[AM_ID {am_id}] execing remote");
            let msg = data.deserialize_header().msg;
            ame.exec_msg(msg, data, &lamellae_clone).await;
            num_ams.fetch_sub(1, Ordering::Relaxed);
            stats!(
                TASKS_FINISHED
                    .get(&TaskType::AmRemote)
                    .unwrap()
                    .fetch_add(1, Ordering::Relaxed)
            );
            trace!(target: "tasks", "[AM_ID {am_id}] finished remote");
        };
        self.executor.submit_task(am_future);
    }

    pub(crate) fn spawn_task<F>(
        &self,
        task: F,
        outstanding_reqs: Option<Arc<[Arc<AMCounters>]>>,
    ) -> LamellarTask<F::Output>
    where
        F: Future<Output: Send> + Send + 'static,
    {
        let num_tasks = self.num_tasks.clone();
        num_tasks.fetch_add(1, Ordering::Relaxed);
        if let Some(reqs) = &outstanding_reqs {
            for cntr in reqs.iter() {
                cntr.inc_outstanding(1);
            }
        }
        let task_id = self.max_tasks.fetch_add(1, Ordering::Relaxed);
        trace!(target: "tasks", "[TASK_ID {task_id}] launched");
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::TaskSpawn)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let future = async move {
            trace!(target: "tasks", "[TASK_ID {task_id}] execing");
            let result = task.await;
            num_tasks.fetch_sub(1, Ordering::Relaxed);
            if let Some(reqs) = &outstanding_reqs {
                for cntr in reqs.iter() {
                    cntr.dec_outstanding(1);
                }
            }
            stats!(
                TASKS_FINISHED
                    .get(&TaskType::TaskSpawn)
                    .unwrap()
                    .fetch_add(1, Ordering::Relaxed)
            );
            trace!(target: "tasks", "[TASK_ID {task_id}] finished");
            result
        };
        self.executor.spawn_task(future, self.executor.clone())
    }

    /// A task whose result is already known (e.g. a completed load/store). Skips the executor and
    /// the task/outstanding counters entirely: nothing is ever in flight.
    pub(crate) fn ready_task<T: Send>(&self, val: T) -> LamellarTask<T> {
        LamellarTask {
            task: LamellarTaskInner::Finished(Some(val)),
            executor: self.executor.clone(),
            task_id: usize::MAX,
        }
    }

    pub(crate) fn submit_task<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let num_tasks = self.num_tasks.clone();
        num_tasks.fetch_add(1, Ordering::Relaxed);
        let task_id = self.max_tasks.fetch_add(1, Ordering::Relaxed);
        trace!(target: "tasks", "[TASK_ID {task_id}] launched");
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::TaskSubmit)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let future = async move {
            // nobody awaits this task, so a panic it does not catch itself ends the process (see the guard)
            let _panic_guard = crate::lamellar_world::RuntimeThreadPanicGuard;
            trace!(target: "tasks", "[TASK_ID {task_id}] execing");
            task.await;
            num_tasks.fetch_sub(1, Ordering::Relaxed);
            stats!(
                TASKS_FINISHED
                    .get(&TaskType::TaskSubmit)
                    .unwrap()
                    .fetch_add(1, Ordering::Relaxed)
            );
            trace!(target: "tasks", "[TASK_ID {task_id}] finished");
        };
        self.executor.submit_task(future);
    }

    pub(crate) fn submit_long_task<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let num_tasks = self.num_tasks.clone();
        num_tasks.fetch_add(1, Ordering::Relaxed);
        let task_id = self.max_tasks.fetch_add(1, Ordering::Relaxed);
        trace!(target: "tasks", "[TASK_ID {task_id}] launched");
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::TaskLongSubmit)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let future = async move {
            // nobody awaits this task, so a panic it does not catch itself ends the process (see the guard)
            let _panic_guard = crate::lamellar_world::RuntimeThreadPanicGuard;
            trace!(target: "tasks", "[TASK_ID {task_id}] execing");
            task.await;
            num_tasks.fetch_sub(1, Ordering::Relaxed);
            stats!(
                TASKS_FINISHED
                    .get(&TaskType::TaskLongSubmit)
                    .unwrap()
                    .fetch_add(1, Ordering::Relaxed)
            );
            trace!(target: "tasks", "[TASK_ID {task_id}] finished");
        };
        self.executor.submit_long_task(future);
    }

    pub(crate) fn submit_immediate_task<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let num_tasks = self.num_tasks.clone();
        num_tasks.fetch_add(1, Ordering::Relaxed);
        let task_id = self.max_tasks.fetch_add(1, Ordering::Relaxed);
        trace!(target: "tasks", "[TASK_ID {task_id}] launched");
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::TaskImmediate)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let future = async move {
            // nobody awaits this task, so a panic it does not catch itself ends the process (see the guard)
            let _panic_guard = crate::lamellar_world::RuntimeThreadPanicGuard;
            task.await;
            num_tasks.fetch_sub(1, Ordering::Relaxed);
            stats!(
                TASKS_FINISHED
                    .get(&TaskType::TaskImmediate)
                    .unwrap()
                    .fetch_add(1, Ordering::Relaxed)
            );
            trace!(target: "tasks", "[TASK_ID {task_id}] finished");
        };
        self.executor.submit_immediate_task(future);
    }

    pub(crate) fn submit_io_task<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let num_tasks = self.num_tasks.clone();
        num_tasks.fetch_add(1, Ordering::Relaxed);
        let task_id = self.max_tasks.fetch_add(1, Ordering::Relaxed);
        trace!(target: "tasks", "[TASK_ID {task_id}] launched");
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::TaskIo)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let future = async move {
            // nobody awaits this task, so a panic it does not catch itself ends the process (see the guard)
            let _panic_guard = crate::lamellar_world::RuntimeThreadPanicGuard;
            task.await;
            num_tasks.fetch_sub(1, Ordering::Relaxed);
            stats!(
                TASKS_FINISHED
                    .get(&TaskType::TaskIo)
                    .unwrap()
                    .fetch_add(1, Ordering::Relaxed)
            );
            trace!(target: "tasks", "[TASK_ID {task_id}] finished");
        };

        self.executor.submit_io_task(future);
    }

    pub(crate) fn exec_task(&self) {
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::TaskExec)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        {
            let _running = crate::warnings::RunningTasks::enter();
            self.executor.exec_task();
        }
        stats!(
            TASKS_FINISHED
                .get(&TaskType::TaskExec)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
    }

    // Runs `f` while telling the underlying executor (if it needs telling, e.g. tokio)
    // that this thread is about to block, so it can free up a worker to keep polling
    // other tasks instead of exhausting the whole pool.
    pub(crate) fn block_in_place<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        self.executor.block_in_place(f)
    }

    pub(crate) fn block_on<F: Future>(&self, task: F) -> F::Output {
        RuntimeWarning::BlockOn.print();
        stats!(
            TASKS_LAUNCHED
                .get(&TaskType::SchedBlockOn)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        let task_id = self.max_tasks.fetch_add(1, Ordering::Relaxed);
        trace!(target: "tasks", "[TASK_ID {task_id}] launched block_on");
        trace!(target: "tasks", "[TASK_ID {task_id}] execing block_on");
        let res = {
            let _running = crate::warnings::RunningTasks::enter();
            // ROFI-B2-LAM1: only with a peer liveness check installed (rofi_c with ROFI_WAIT_TIMEOUT_MS), see PeerWatched
            if crate::lamellae::peer_check_installed() {
                self.executor
                    .block_on(crate::lamellae::PeerWatched::new(task))
            } else {
                self.executor.block_on(task)
            }
        };
        trace!(target: "tasks", "[TASK_ID {task_id}] finished block_on");
        stats!(
            TASKS_FINISHED
                .get(&TaskType::SchedBlockOn)
                .unwrap()
                .fetch_add(1, Ordering::Relaxed)
        );
        res
    }

    #[expect(dead_code)]
    pub(crate) fn get_executor(&self) -> Arc<Executor> {
        self.executor.clone()
    }

    pub(crate) fn print_status(&self) {
        println!(
            "status: {:?} num tasks: {:?} max tasks: {:?} num ams  {:?} max ams {:?}",
            self.status.load(Ordering::SeqCst),
            self.num_tasks.load(Ordering::SeqCst),
            self.max_tasks.load(Ordering::SeqCst),
            self.num_ams.load(Ordering::SeqCst),
            self.max_ams.load(Ordering::SeqCst)
        );
    }

    pub(crate) fn active(&self, additional: usize) -> bool {
        self.status.load(Ordering::SeqCst) == SchedulerStatus::Active as u8
            || self.num_tasks.load(Ordering::SeqCst)
                > self.lamellae_tasks.load(Ordering::Relaxed) + additional // the Lamellae Comm Task, Lamellae Alloc Task, Lamellar Error Task, additional represents a long running task that we dont want to consider when determining if the scheduler is active
    }
    pub(crate) fn num_workers(&self) -> usize {
        self.executor.num_workers()
    }
    pub(crate) fn begin_shutdown(&self) {
        trace!(target: "drop", "entering begin_shutdown");
        self.status
            .store(SchedulerStatus::Finished as u8, Ordering::SeqCst);
        // parked workers re-check the status before they sleep; wake those already asleep
        self.executor.wake_idle();
        trace!(target: "drop", "leaving begin_shutdown");
    }
    pub(crate) fn shutdown(&self) {
        trace!(target: "drop", "entering shutdown");
        let mut timer = std::time::Instant::now();
        while self.panic.load(Ordering::SeqCst) == 0
            && (self.num_tasks.load(Ordering::Relaxed)
                > self.lamellae_tasks.load(Ordering::Relaxed)
                || self.num_ams.load(Ordering::Relaxed) > 0)
        {
            //the Lamellae Comm Task, Lamellae Alloc Task, Lamellar Error Task
            if timer.elapsed().as_secs_f64() > config().deadlock_warning_timeout {
                println!(
                    "shutdown timeout, tasks remaining: {:?} panic: {:?}",
                    self.num_tasks.load(Ordering::Relaxed),
                    self.panic.load(Ordering::SeqCst),
                );
                timer = std::time::Instant::now();
            }
            std::thread::yield_now()
        }
        self.executor.shutdown();
        trace!(target: "drop", "leaving shutdown");
    }
    pub(crate) fn force_shutdown(&self) {
        trace!(target: "drop", "entering force_shutdown");
        self.status
            .store(SchedulerStatus::Panic as u8, Ordering::SeqCst);
        self.executor.force_shutdown();
        trace!(target: "drop", "leaving force_shutdown");
    }

    // the deprecated LamellarWorkStealing2/3 stay selectable until 0.10
    #[allow(deprecated)]
    pub(crate) fn max_threads(executor: &ExecutorType, num_workers: usize) -> usize {
        match executor {
            ExecutorType::LamellarWorkStealing
            | ExecutorType::LamellarWorkStealing2
            | ExecutorType::LamellarWorkStealing3 => std::cmp::max(2, num_workers), // at least one worker + main thread, for more than one worker, the main thread is considered a worker.
            // `num_workers` is the requested thread count, which includes the main thread (see
            // `LamellarWorldBuilder::set_num_threads`). These executors run the main thread
            // separately from their pool (it can't execute pool tasks), so the pool gets
            // `num_workers - 1` threads, and at least one.
            ExecutorType::Smol => std::cmp::max(2, num_workers),
            #[cfg(feature = "tokio-executor")]
            ExecutorType::Tokio => std::cmp::max(2, num_workers),
            ExecutorType::SingleThread => 1,
        }
    }
    #[allow(deprecated)]
    pub(crate) fn create_scheduler(
        executor: ExecutorType,
        num_pes: usize,
        my_pe: usize,
        num_workers: usize,
        panic: Arc<AtomicU8>,
        backend: crate::lamellae::Backend,
    ) -> Scheduler {
        let am_stall_mark = Arc::new(AtomicUsize::new(0));
        let status = Arc::new(AtomicU8::new(SchedulerStatus::Active as u8));
        let executor: Arc<Executor> = Arc::new(match executor {
            ExecutorType::LamellarWorkStealing => {
                WorkStealing::new(num_workers, status.clone(), panic.clone(), my_pe).into()
            }
            ExecutorType::LamellarWorkStealing2 => {
                WorkStealing2::new(num_workers, status.clone(), panic.clone(), my_pe).into()
            }
            ExecutorType::LamellarWorkStealing3 => {
                WorkStealing3::new(num_workers, status.clone(), panic.clone(), my_pe).into()
            }
            ExecutorType::Smol => SmolRt::new(num_workers).into(),

            #[cfg(feature = "tokio-executor")]
            ExecutorType::Tokio => TokioRt::new(num_workers).into(),
            ExecutorType::SingleThread => SingleThread::new(my_pe).into(),
        });

        // auto: the stream ring only exists on shmem, everything else gets adaptive
        let batcher_name = match config().batcher.as_str() {
            "auto" if matches!(backend, crate::lamellae::Backend::Shmem) => "stream",
            "auto" => "adaptive",
            b => b,
        };
        let batcher = match batcher_name {
            "simple" => BatcherType::Simple(SimpleBatcher::new(
                num_pes,
                am_stall_mark.clone(),
                executor.clone(),
            )),
            "direct" => BatcherType::Direct(DirectBatcher::new(
                num_pes,
                my_pe,
                am_stall_mark.clone(),
                executor.clone(),
            )),
            "vec_simple" => BatcherType::VecSimple(VecSimpleBatcher::new(
                num_pes,
                my_pe,
                am_stall_mark.clone(),
                executor.clone(),
            )),
            "team_am" => BatcherType::TeamAm(TeamAmBatcher::new(
                num_pes,
                am_stall_mark.clone(),
                executor.clone(),
            )),
            "vec_team_am" => BatcherType::VecTeamAm(VecTeamAmBatcher::new(
                num_pes,
                my_pe,
                am_stall_mark.clone(),
                executor.clone(),
            )),
            "adaptive" => BatcherType::Adaptive(AdaptiveBatcher::new(
                num_pes,
                executor.clone(),
                false,
                backend,
            )),
            "stream" => BatcherType::Adaptive(AdaptiveBatcher::new(
                num_pes,
                executor.clone(),
                true,
                backend,
            )),
            _ => panic!(
                "[LAMELLAR ERROR] unexpected batcher type please set LAMELLAR_BATCHER to one of 'simple', 'direct', 'vec_simple', 'team_am', 'vec_team_am', 'adaptive', 'stream', or 'auto'"
            ),
        };

        Scheduler::new(
            executor.clone(),
            RegisteredActiveMessages::new(batcher, executor),
            am_stall_mark,
            status,
            panic,
        )
    }

    pub(crate) fn init_batcher_task(&self, scheduler: Arc<Scheduler>, lamellae: &Arc<Lamellae>) {
        if let BatcherType::Direct(batcher) = &self.active_message_engine.batcher {
            batcher.init_batcher_task(scheduler, lamellae);
        }
    }
}
