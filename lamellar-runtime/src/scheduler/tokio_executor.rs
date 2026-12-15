use crate::scheduler::{Executor, LamellarExecutor, LamellarTask, LamellarTaskInner};
use tokio::runtime::Runtime;

use std::sync::Arc;

#[cfg(debug_assertions)]
thread_local! {
    /// How deep this thread is in Lamellar's own `block_in_place` (where `block_on` is allowed).
    static IN_LAMELLAR_BLOCK_IN_PLACE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(debug_assertions)]
struct InLamellarBlockInPlace;

#[cfg(debug_assertions)]
impl InLamellarBlockInPlace {
    fn enter() -> Self {
        IN_LAMELLAR_BLOCK_IN_PLACE.with(|d| d.set(d.get() + 1));
        InLamellarBlockInPlace
    }
}

#[cfg(debug_assertions)]
impl Drop for InLamellarBlockInPlace {
    fn drop(&mut self) {
        IN_LAMELLAR_BLOCK_IN_PLACE.with(|d| d.set(d.get() - 1));
    }
}

#[derive(Debug)]
pub(crate) struct TokioRt {
    max_num_threads: usize,
    rt: Runtime,
}

impl LamellarExecutor for TokioRt {
    fn spawn_task<F>(&self, task: F, executor: Arc<Executor>) -> LamellarTask<F::Output>
    where
        F: Future<Output: Send> + Send + 'static,
    {
        // trace_span!("spawn_task").in_scope(|| {
        let task = self.rt.spawn(task);
        LamellarTask {
            task: LamellarTaskInner::TokioTask(task),
            executor,
            task_id: 0,
        }
        // })
    }
    fn submit_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        // trace_span!("submit_task").in_scope(|| {
        self.rt.spawn(async move { task.await });
        // });
    }

    fn submit_task_thread<F>(&self, task: F, _: usize)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        // trace_span!("submit_task").in_scope(|| {
        self.rt.spawn(async move { task.await });
        // });
    }
    fn submit_io_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        // trace_span!("submit_task").in_scope(|| {
        self.rt.spawn(async move { task.await });
        // });
    }

    fn submit_immediate_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        // trace_span!("submit_task").in_scope(|| {
        self.rt.spawn(async move { task.await });
        // });
    }

    fn block_on<F: Future>(&self, task: F) -> F::Output {
        // debug builds only, see `nested_block_on_check`
        #[cfg(debug_assertions)]
        self.nested_block_on_check();
        // trace_span!("block_on").in_scope(||
        self.rt.block_on(task)
        // )
    }

    // //#[tracing::instrument(skip_all)]
    fn shutdown(&self) {
        // i think we just let tokio do this on drop
        // println!("shutting down tokio runtime");
    }

    // //#[tracing::instrument(skip_all)]
    fn force_shutdown(&self) {
        // i think we just let tokio do this on drop
    }

    // //#[tracing::instrument(skip_all)]
    fn exec_task(&self) {
        // Tokio has no way to run a queued task on the calling thread. Callers sit in a
        // spin loop (barrier, wait_all, blocking_wait, ...) around this call, so yield the
        // core to the workers instead of burning it: with a busy-spinning main thread plus
        // the worker threads, a PE bound to few cores starves its own workers.
        std::thread::yield_now();
    }

    // block_in_place tells tokio's multi-thread runtime this worker thread is about
    // to block, so it spins up/reuses a replacement worker to keep polling other
    // tasks. Only valid inside a runtime worker thread (panics otherwise), so we
    // fall back to calling `f` directly when not on one (e.g. lamellar's MAIN_THREAD).
    fn block_in_place<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        if tokio::runtime::Handle::try_current().is_ok() {
            #[cfg(debug_assertions)]
            let _in_bip = InLamellarBlockInPlace::enter();
            tokio::task::block_in_place(f)
        } else {
            f()
        }
    }

    // fn set_max_workers(&mut self, num_workers: usize) {
    //     self.max_num_threads = num_workers;
    // }

    fn num_workers(&self) -> usize {
        self.max_num_threads
    }

    // fn active(&self) -> bool {
    //     self.status.load(Ordering::SeqCst) == SchedulerStatus::Active as u8
    // }
}

impl TokioRt {
    /// Debug builds: panic with a Lamellar message, instead of tokio's "Cannot start a runtime from within a runtime",
    /// when `block_on` is called from a thread that is driving async tasks (a tokio worker outside `block_in_place`, or a
    /// thread inside any runtime's `block_on`).
    ///
    /// Tokio has no public query for that, and the cheap signals are not exact: a handle (`Handle::try_current`) is also
    /// present inside `block_in_place`, on `spawn_blocking` threads and under `Handle::enter`, where blocking is fine,
    /// and a flag set by Lamellar's own `block_in_place` cannot see one the program calls itself. Deciding from them
    /// would panic in programs that work. So only the cheap negatives are trusted (no handle, or inside Lamellar's
    /// `block_in_place`), and otherwise the thread asks tokio: it blocks on an empty future, with the runtime's panic
    /// hook silent, and sees whether tokio refused. That costs a runtime enter/exit per such call, which is why it is
    /// left out of release builds; there tokio's own panic stays (as do the runtime's blocking-call warnings).
    #[cfg(debug_assertions)]
    fn nested_block_on_check(&self) {
        if cfg!(panic = "abort")
            || IN_LAMELLAR_BLOCK_IN_PLACE.with(std::cell::Cell::get) > 0
            || tokio::runtime::Handle::try_current().is_err()
        {
            return;
        }
        let refused = crate::lamellar_world::silence_panic_hook(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.rt.block_on(async {})))
        })
        .is_err();
        if refused {
            panic!(
                "[LAMELLAR ERROR] block_on (or a blocking call such as `.block()`) was called from inside a tokio runtime, \
                 for example inside an active message or a spawned task on the tokio executor, or under `#[tokio::main]`. \
                 Tokio does not allow a thread that is driving async tasks to block. Use `.await` on the future (or on the \
                 handle) instead, or `spawn()` it and await the returned task. (This check runs in debug builds only.)"
            );
        }
    }

    /// `num_threads` is the requested thread count for the PE and includes the main thread
    /// (as with the work stealing executor). `block_on` does not run pool tasks on the main
    /// thread, so the pool gets one thread fewer, and at least one.
    pub(crate) fn new(num_threads: usize) -> TokioRt {
        TokioRt {
            max_num_threads: num_threads,
            rt: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(num_threads.saturating_sub(1).max(1))
                // worker and blocking-pool threads, as the blocking-call warnings treated every non-main thread before
                .on_thread_start(crate::warnings::mark_executor_worker_thread)
                .enable_all()
                .build()
                .unwrap(),
        }
    }
}
