use async_task::Builder;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::scheduler::block_on::block_on_local;
use crate::scheduler::{Executor, LamellarExecutor, LamellarTask, LamellarTaskInner};

use tracing::{debug, trace};

static TASK_ID: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
pub(crate) struct SingleThread {
    queue: Arc<Mutex<VecDeque<async_task::Runnable<usize>>>>,
}

impl SingleThread {
    pub(crate) fn new(my_pe: usize) -> Self {
        // the world is built on the thread that later runs this executor: when other PEs share the node, give it a core of its own
        crate::scheduler::placement::pin_current_thread_if_shared(my_pe);
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        Self { queue }
    }

    // fn schedule<F>(&self, task_id: usize, future: F) -> async_task::Task<F::Output,usize>
    // where
    //     F: Future + Send + 'static,
    //     F::Output: Send,
    // {
    //     let queue = self.queue.clone();
    //     let schedule = move |runnable| {

    //         let mut guard = queue.lock().unwrap();
    //         guard.push_back(runnable);
    //          trace!("Scheduled task {:?} on single thread executor", task_id);
    //     };
    //     let (runnable, task) = Builder::new()
    //         .metadata(task_id)
    //         .spawn(move |task_id| async move {
    //             trace!(
    //                 "[{:?}] Running task {:?} on single thread executor",
    //                 std::thread::current().id(),
    //                 task_id
    //             );
    //             future.await
    //         }, schedule);
    //     runnable.schedule();
    //     task
    // }

    fn run_one_task(&self) -> bool {
        let task = {
            let mut guard = self.queue.lock().unwrap();
            guard.pop_front()
        };
        if let Some(run) = task {
            run.run();
            true
        } else {
            false
        }
    }
}

impl LamellarExecutor for SingleThread {
    fn spawn_task<F>(&self, task: F, executor: Arc<Executor>) -> LamellarTask<F::Output>
    where
        F: Future<Output: Send> + Send + 'static,
    {
        let task_id = TASK_ID.fetch_add(1, Ordering::Relaxed);
        let queue = self.queue.clone();
        let schedule = move |runnable| {
            let mut guard = queue.lock().unwrap();
            guard.push_back(runnable);
            // trace!("Scheduled task {:?} on single thread executor", task_id);
        };
        let _id = task_id;
        let (runnable, task) = Builder::new().metadata(task_id).spawn(
            move |_task_id| async move {
                // trace!(
                //     "[{:?}] Running task {id} on single thread executor",
                //     std::thread::current().id(),
                // );
                let res = task.await;
                // trace!(
                //     "[{:?}] Completed task {id} on single thread executor",
                //     std::thread::current().id(),
                // );
                res
            },
            schedule,
        );
        runnable.schedule();
        LamellarTask {
            task: LamellarTaskInner::LamellarTask(Some(task)),
            executor,
            task_id,
        }
    }

    fn submit_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        let task_id = TASK_ID.fetch_add(1, Ordering::Relaxed);
        let queue = self.queue.clone();
        let schedule = move |runnable| {
            let mut guard = queue.lock().unwrap();
            guard.push_back(runnable);
            // trace!("Scheduled task {:?} on single thread executor", task_id);
        };
        let _id = task_id;
        let (runnable, task) = Builder::new().metadata(task_id).spawn(
            move |_task_id| async move {
                // trace!(
                //     "[{:?}] Running task {id} on single thread executor",
                //     std::thread::current().id(),
                // );
                let res = task.await;
                // trace!(
                //     "[{:?}] Completed task {id} on single thread executor",
                //     std::thread::current().id(),
                // );
                res
            },
            schedule,
        );
        runnable.schedule();
        task.detach();
        // Self::detach_task(&mut task_inner);
    }

    fn submit_task_thread<F>(&self, task: F, _tid: usize)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        self.submit_task(task);
    }

    fn submit_io_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        self.submit_task(task);
    }

    fn submit_immediate_task<F>(&self, task: F)
    where
        F: Future<Output: Send> + Send + 'static,
    {
        self.submit_task(task);
    }

    fn exec_task(&self) {
        self.run_one_task();
    }

    /// Runs `future` on the calling thread only (not through the shared queue, which another thread blocking on this
    /// executor could pop), running queued tasks while it waits, and aborts the process if a panic unwinds out of the
    /// wait loop while `future` is still live. See `scheduler::block_on` (BE-SCHED1).
    fn block_on<F: Future>(&self, future: F) -> F::Output {
        let task_id = TASK_ID.fetch_add(1, Ordering::Relaxed);
        block_on_local(future, task_id, || {
            self.run_one_task();
        })
    }

    fn num_workers(&self) -> usize {
        1
    }

    // fn active(&self) -> bool {
    //     self.status.load(Ordering::SeqCst) == SchedulerStatus::Active as u8
    // }

    fn shutdown(&self) {
        debug!("Shutting down SingleThread executor");
        while self.run_one_task() {}
        debug!("SingleThread executor shutdown complete");
    }

    fn force_shutdown(&self) {
        self.shutdown();
    }
}

impl Drop for SingleThread {
    fn drop(&mut self) {
        trace!(target: "drop", "Dropped SingleThread Scheduler");
    }
}
