//! `block_on` for the Lamellar executors (`lamellar` work stealing and `single_thread`): the future runs only on the
//! calling thread, and a panic can never leave it behind (BE-SCHED1).
//!
//! # The problem
//!
//! The public `block_on` (`ActiveMessaging::block_on`, also reached through `LamellarTask::block` and every blocking
//! handle) takes any `F: Future`: it need not be `Send` (it may hold an `Rc`, a `RefCell` borrow or a std
//! `MutexGuard` across an `.await`) and need not be `'static` (it may borrow the caller's stack). The executors wrap it
//! with async_task's `spawn_unchecked`, which leaves two obligations to the caller (its `# Safety` section):
//!
//! 1. if the future is not `Send`, its `Runnable` must be run and dropped on the thread that created it;
//! 2. if it is not `'static`, whatever it borrows must outlive its `Runnable`.
//!
//! Before this module, the `Runnable`'s schedule function pushed a woken task to a queue that other threads drain (the
//! work-stealing injector, or the single-thread executor's queue, which a second thread blocking on the same executor
//! pops). So (1) failed: a non-`Send` future resumed on a worker thread (seen in 64% of resumptions with 4 threads).
//! And (2) failed when a panic unwound out of the wait loop (for example from another task or active message that the
//! wait loop ran on this thread): the caller's frame was freed while the `Runnable` could still be queued or running
//! on a worker.
//!
//! # The design
//!
//! - **A per-call local queue.** Each `block_on` call has its own one-entry slot ([`LocalSlot`]). The task's schedule
//!   function puts a woken `Runnable` into that slot and nowhere else, so no other thread can ever pop it. Wakers can
//!   still be used on any thread (an active message completing on a worker wakes the future, and with
//!   `ROFI_WAIT_TIMEOUT_MS` the peer watchdog thread wakes the waker that `PeerWatched` registered, see
//!   `lamellae::comm`); they only store into the slot. The wait loop on the calling thread takes the `Runnable` from the slot and runs it, and otherwise helps
//!   the executor (`exec_task`, which also drives network progress), as before. It also helps once after a run in
//!   which the future woke itself (a yield), so a future that waits by yielding cannot keep the thread from the work
//!   it waits for (GRWD-T1: on the single-thread executor nothing else would run it). A one-entry slot is enough because
//!   async_task never has more than one `Runnable` per task; a `Runnable` holds no reference to the future's
//!   contents, so moving it into the slot from a waking thread is not "using" it.
//! - **An end-the-process guard.** If a panic unwinds out of `block_on` while the task is still live (neither
//!   completed nor closed), the guard prints why and ends the process without letting the unwind go on: through the
//!   world's panic exit path (the same one an uncaught runtime-thread panic takes: stop the executor, tell the other
//!   PEs, bounded local cleanup, exit status 101), or, when there is no live world (none built yet, or already gone),
//!   by `abort`. The future may borrow from the frames being unwound, so the runtime must never return with it alive,
//!   and the exit path never polls or drops it. When the task has already finished, nothing happens and the panic
//!   carries on as before; in particular a panic inside the `block_on` future itself closes the task
//!   (async_task drops the future on this thread first) and reaches the caller unchanged.
//!
//! Why end the process, rather than the alternatives:
//! - *Leak the task:* not sound. The future would stay reachable through its wakers while the stack it borrows is
//!   reused, and a later wake must not find a dangling future.
//! - *Cancel it (drop the future on this thread) and keep unwinding:* the future is half-way through arbitrary work,
//!   often a collective or an RDMA operation whose handles block or panic when dropped early, and a second panic
//!   during unwinding aborts anyway. The design review (DESIGN-REVIEW 3.3, reviewer's amendment) chose to end the
//!   process; the maintainer chose the world's exit path over a bare `abort`, so the job ends as for any other
//!   uncaught panic (status 101, peers told).
//! - *Keep driving the future to completion before unwinding:* it may be waiting on the very task that panicked, so it
//!   can hang forever.
//!
//! # What users can observe
//!
//! - A `block_on` future (and `.block()` on a handle or task) is polled only on the calling thread. Work it does
//!   between awaits is no longer stolen by idle workers; tasks and active messages it spawns run on the pool as before.
//! - A panic inside the future passed to `block_on` propagates to the caller as before.
//! - A panic in some *other* task or active message that this thread ran while it waited in `block_on` (on the main
//!   thread or a program's own thread; on a worker thread the panic hook already ends the PE when
//!   `LAMELLAR_PANIC_ABORT` is on, the default) now ends the process after the panic has been reported, with the
//!   message `[Lamellar] ending the process: a panic unwound out of `block_on` ...`, instead of unwinding past a live
//!   future (undefined behaviour). With a world it exits with 101 after the world's panic shutdown, as an uncaught
//!   panic does; without one (`block_on` on an executor before the world exists, or after it is gone) it aborts
//!   (`SIGABRT`). Either way `catch_unwind` around such a `block_on` cannot catch it.
//! - Nothing changes in the public API (no new `Send` or `'static` bound; that is the 0.10 half of BE-SCHED1).
//!
//! The `smol` and `tokio` executors run `block_on` on the calling thread with their own implementations and are not
//! affected. The deprecated `lamellar2`/`lamellar3` executors keep their old `block_on` (see their module docs).

use async_task::{Builder, Runnable};
use crossbeam_utils::atomic::AtomicCell;
use std::io::Write;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

/// The per-call local queue: holds the `block_on` task's `Runnable` while it waits to be run by the calling thread.
/// Written by the schedule function (on whichever thread wakes the task), taken only by [`block_on_local`]'s wait loop.
/// `Option<Runnable>` is one pointer wide, so the cell is lock free.
type LocalSlot = AtomicCell<Option<Runnable<usize>>>;

/// Run `future` to completion on the calling thread, calling `help` whenever the future has nothing to do.
///
/// `help` is the executor's "do some other work" step (`exec_task`): it may run other tasks on this thread, drive
/// network progress, or just return. It must not take the future's `Runnable` from anywhere (it cannot: only this
/// function sees the slot). `task_id` is stored as the task's metadata for diagnostics.
///
/// See the module docs for the design and for what happens when a panic unwinds out of here.
pub(crate) fn block_on_local<F: Future>(
    future: F,
    task_id: usize,
    mut help: impl FnMut(),
) -> F::Output {
    let slot: Arc<LocalSlot> = Arc::new(AtomicCell::new(None));
    let schedule = {
        let slot = slot.clone();
        move |runnable: Runnable<usize>| {
            // async_task creates at most one Runnable per task, and this one can only be taken by the wait loop, so
            // the slot is empty here. If that ever failed, dropping the displaced Runnable on this (maybe foreign)
            // thread would drop the future here; abort instead.
            if slot.swap(Some(runnable)).is_some() {
                abort_with("a block_on task was scheduled twice (async_task invariant broken)");
            }
        }
    };
    // SAFETY: `spawn_unchecked` lists the obligations for each bound that it does not check (async_task 4.x,
    // `Builder::spawn_unchecked`, "# Safety"). Here:
    // - `Fut` may be non-`Send`, so its `Runnable` must be run and dropped on this thread. A `Runnable` exists only
    //   (a) as `runnable` below, run on this thread at once, or (b) after `schedule` stored it in `slot`. `slot` is
    //   private to this call and only the wait loop below, on this thread, takes from it, and every `Runnable` it
    //   takes is run immediately. `schedule` never drops one (a second Runnable would abort, above). So every
    //   `Runnable` is run or dropped here; other threads only move it into the slot.
    // - `Fut` may be non-`'static`, so what it borrows must outlive its `Runnable`. This function returns normally
    //   only after `task.is_finished()`: async_task then has no `Runnable` and creates none, since a wake of a
    //   completed or closed task does not schedule it, and the future itself was already dropped (on this thread,
    //   inside `run`). If a panic unwinds out of this function while the task is still live, `EndProcessIfLive` ends
    //   the process before the caller's frames are left, so the borrows stay valid for as long as the process runs.
    //   That exit path never returns to this frame: it either calls `process::exit` (with a live world, after the
    //   world's panic shutdown; off an executor worker that shutdown runs no tasks on this thread, and in any case
    //   nothing on it can reach this call's private slot, so the future is never polled or dropped again), parks for
    //   good (another thread is already exiting), or aborts. A panic on
    //   the way (we are unwinding already) aborts. While the threads that keep running during `exit` might still
    //   wake the task, a wake only stores a `Runnable` into the slot (on the heap), which no one runs.
    //   When the task is finished at that point (for example the future itself panicked, so async_task dropped it
    //   and closed the task), the unwind goes on: the same "no Runnable after finish" argument applies.
    // - `schedule` is `Send + Sync + 'static` (it holds only an `Arc` of an `AtomicCell` of a `Runnable`, which is
    //   `Send + Sync`), so its wakers may be used and dropped on any thread, as async_task's checked `spawn` allows.
    // - The metadata `M = usize` is `Send + Sync + 'static`, and the future closure does not keep a reference to it.
    // - The output may be non-`Send` or borrow: it is written by `run` on this thread and taken by the `poll` below
    //   (or dropped with `task`), also on this thread.
    let (runnable, mut task) = unsafe {
        Builder::new()
            .metadata(task_id)
            .spawn_unchecked(move |_| future, schedule)
    };
    let waker = runnable.waker();
    {
        let _guard = EndProcessIfLive(&task);
        // `run` returns true when the future woke itself while it ran (it yielded, e.g. `yield_now` in a wait
        // loop): its Runnable is back in the slot at once, so help once before running it again. Otherwise a
        // future that waits by yielding never lets the wait loop help, and on the single-thread executor (one
        // thread per PE) the work it waits for (an unlock AM, network progress) never runs (GRWD-T1).
        let mut yielded = runnable.run();
        while !task.is_finished() {
            if yielded {
                help();
            }
            match slot.take() {
                Some(runnable) => {
                    yielded = runnable.run();
                }
                None => {
                    yielded = false;
                    help();
                }
            }
        }
    }
    let cx = &mut Context::from_waker(&waker);
    match Pin::new(&mut task).poll(cx) {
        Poll::Ready(output) => output,
        // a finished task that was not closed has its output ready; a closed one panicked in `run` above, which
        // already unwound out of this function
        Poll::Pending => panic!(
            "block_on task {} finished but its output was not ready",
            task.metadata()
        ),
    }
}

/// Ends the process when it is dropped while the `block_on` task is still live. Only a panic unwinding out of the
/// wait loop drops it in that state (the loop exits only when the task is finished). It never returns: through the
/// world's panic exit path (exit status 101) when a live world exists, otherwise by `abort`.
struct EndProcessIfLive<'a, T>(&'a async_task::Task<T, usize>);

impl<T> Drop for EndProcessIfLive<'_, T> {
    fn drop(&mut self) {
        if !self.0.is_finished() {
            end_process_with_live_task();
        }
    }
}

const LIVE_TASK_MSG: &str = "a panic unwound out of `block_on` while the future passed to it was still pending. The \
     panic came from other work this thread ran while it waited (another task or an active message), and was reported \
     above. That future may borrow from the stack being unwound, so the unwind cannot go on (BE-SCHED1). Catch panics \
     inside tasks and active messages, or let them end the job.";

/// Never returns and never unwinds. Prints why, then ends the process: with a live world through
/// `lamellar_world::exit_with_live_block_on` (the world's panic shutdown: stop the executor, tell the other PEs, exit
/// 101), and with no world (none built yet, or already gone) by `abort`. The `block_on` task is never run again: its
/// `Runnable`, if any, sits in the call's private slot, which nothing on the exit path can reach.
#[cold]
#[inline(never)]
fn end_process_with_live_task() -> ! {
    let _ = std::io::stdout().flush();
    let _ = writeln!(
        std::io::stderr(),
        "[Lamellar] ending the process: {LIVE_TASK_MSG}"
    );
    crate::lamellar_world::exit_with_live_block_on(
        "a panic unwound out of `block_on` with its future still pending (BE-SCHED1)",
    );
    // no live world: nothing to shut down or tell
    abort_with("no live world to shut down, so the process is aborted instead of exiting with 101")
}

#[cold]
fn abort_with(why: &str) -> ! {
    // never panic here (we may already be unwinding): ignore write errors
    let _ = std::io::stdout().flush();
    let _ = writeln!(std::io::stderr(), "[Lamellar] aborting the process: {why}");
    std::process::abort()
}

#[cfg(test)]
mod tests {
    use super::LocalSlot;

    #[test]
    fn local_slot_is_lock_free() {
        assert!(LocalSlot::is_lock_free());
    }
}
