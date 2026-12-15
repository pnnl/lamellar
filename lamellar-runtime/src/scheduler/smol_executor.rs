use std::sync::Arc;

use crate::scheduler::{Executor, LamellarExecutor, LamellarTask, LamellarTaskInner};

use async_executor::Executor as SmolExecutor;

#[derive(Debug)]
pub(crate) struct SmolRt {
    max_num_threads: usize,
    ex: Arc<SmolExecutor<'static>>,
    // closing this channel completes the workers' shutdown futures so their threads exit
    shutdown_tx: async_channel::Sender<()>,
}

impl LamellarExecutor for SmolRt {
    fn spawn_task<F>(&self, task: F, executor: Arc<Executor>) -> LamellarTask<F::Output>
    where
        F: Future<Output: Send> + Send + 'static,
    {
        // trace_span!("spawn_task").in_scope(|| {
        let task = self.ex.spawn(task);
        LamellarTask {
            task: LamellarTaskInner::SmolTask(Some(task)),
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
        self.ex.spawn(task).detach();
        // });
    }

    fn submit_task_thread<F>(&self, task: F, _: usize)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        // trace_span!("submit_task").in_scope(|| {
        self.ex.spawn(task).detach();
        // });
    }
    fn submit_io_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        // trace_span!("submit_task").in_scope(|| {
        self.ex.spawn(task).detach();
        // });
    }

    fn submit_immediate_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        // trace_span!("submit_task").in_scope(|| {
        self.ex.spawn(task).detach();
        // });
    }

    fn block_on<F: Future>(&self, task: F) -> F::Output {
        // trace_span!("block_on").in_scope(||
        async_io::block_on(task)
        // )
    }

    // //#[tracing::instrument(skip_all)]
    fn shutdown(&self) {
        // the workers are stopped when the executor is dropped
    }

    // //#[tracing::instrument(skip_all)]
    fn force_shutdown(&self) {
        // the workers are stopped when the executor is dropped
    }

    // //#[tracing::instrument(skip_all)]
    fn exec_task(&self) {
        // Callers sit in a spin loop (barrier, wait_all, blocking_wait, ...) around this call: run one queued task on this
        // thread when there is one, so the waiting thread helps drain the queue like it does under the other executors, and
        // otherwise yield the core to the workers (with a busy-spinning main thread plus the worker threads, a PE bound to
        // few cores starves its own workers).
        if !self.ex.try_tick() {
            std::thread::yield_now();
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

impl SmolRt {
    /// `num_threads` is the requested thread count for the PE and includes the main thread
    /// (as with the work stealing executor). `block_on` does not run pool tasks on the main
    /// thread, so the pool gets one thread fewer, and at least one.
    pub(crate) fn new(num_threads: usize) -> SmolRt {
        let num_workers = num_threads.saturating_sub(1).max(1);
        let ex = Arc::new(SmolExecutor::new());
        let (shutdown_tx, shutdown_rx) = async_channel::unbounded::<()>();
        for _ in 0..num_workers {
            let ex = ex.clone();
            let rx = shutdown_rx.clone();
            std::thread::Builder::new()
                .name("lamellar_worker".to_string())
                .spawn(move || {
                    crate::warnings::mark_executor_worker_thread();
                    // an uncaught panic unwinding out of this worker ends the process (see the guard)
                    let _panic_guard = crate::lamellar_world::RuntimeThreadPanicGuard;
                    let _ = async_io::block_on(ex.run(rx.recv()));
                })
                .expect("failed to spawn lamellar_worker thread");
        }
        Self {
            max_num_threads: num_threads,
            ex,
            shutdown_tx,
        }
    }
}

impl Drop for SmolRt {
    fn drop(&mut self) {
        self.shutdown_tx.close();
    }
}
