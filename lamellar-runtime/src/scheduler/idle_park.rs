//! IDLE-PARK1: idle worker threads of the default work-stealing executor park (sleep) after a bounded spin.
//!
//! Before this, every worker thread spun for good, so with one PE per core group and every core in use (16 PEs x 4
//! threads on a 64-core node) a busy system daemon had to preempt one of the PE threads. When the thread it lands on is
//! the one every other PE waits for (a PE's main thread in a barrier), every PE of the job waits as long (120-250 ms
//! stalls on a large InfiniBand cluster, LAT-TAIL1). With parking, a PE that has nothing to run gives cores back to the OS.
//!
//! # Policy
//!
//! - A worker that runs no *foreground* task for `spin` (`LAMELLAR_IDLE_SPIN_US`) parks. Background tasks (the
//!   backend's receive loop and the batchers: long-running futures that poll and yield, submitted with
//!   `submit_long_task`) do not count as work; they would otherwise keep every worker busy for good.
//! - Worker 0 never parks. It keeps running the background tasks, so the network is polled and other PEs' requests are
//!   served while the main thread computes, exactly as before. The main thread is not a pool worker and never parks.
//! - A parked worker sleeps at most `park_max` (`LAMELLAR_IDLE_PARK_MAX_US`), then makes one pass over the queues
//!   (which also runs the background tasks: a bounded-rate poll for the case where worker 0 is busy in a long task) and,
//!   if it found no foreground task, parks again without spinning.
//! - Queueing a foreground task wakes one parked worker, unless the queueing thread is a worker of this pool that is
//!   rescheduling the task it is running (a task that yields): that worker goes back to the queues right after.
//!
//! # Why no wakeup is lost
//!
//! A task queued by a producer `P` while a worker `W` goes to sleep. Both sides store, then issue a `SeqCst` fence, then
//! load:
//!
//! - `P`: pushes the task (the injector's tail index), `fence(SeqCst)`, loads `sleepers`; wakes one if it is non-zero.
//! - `W`: stores `PARKED` in its slot and increments `sleepers`, `fence(SeqCst)`, then re-checks the queues (and the
//!   scheduler status) before it parks.
//!
//! The two fences are ordered one way or the other in the single total order of `SeqCst` operations. If `P`'s fence
//! comes first, `W`'s re-check sees the task and `W` does not sleep. If `W`'s fence comes first, `P` sees
//! `sleepers > 0` and wakes a parked worker. A wake is a `PARKED -> AWAKE` compare-exchange on the slot followed by
//! `Thread::unpark`; `unpark` before `park` leaves a token, so `park` then returns at once; the worker only treats
//! itself as woken once it sees `AWAKE` in its slot, so spurious returns from `park` are harmless. Whoever wins the
//! compare-exchange (a waker, or the worker cancelling or timing out) decrements `sleepers`, exactly once.
//!
//! The re-check must find a foreground task among background ones in the shared injector, which cannot be peeked: the
//! worker takes up to `len()` (read after its fence) tasks one by one and runs them; it cancels the sleep if one of them
//! was a foreground task. Tasks the worker reschedules while it does so are background tasks (a foreground one cancels
//! the sleep), which need no wake: worker 0 runs them. Before announcing itself the worker drains its own local queue,
//! so it never sleeps on tasks only it would find.
//!
//! The skipped wake for a self-rescheduling task is safe for the same reason: `async_task` calls the schedule function
//! with `woken_while_running` on the thread that just ran the task, after the poll; if that thread is a worker of this
//! pool it returns to its loop, and it either finds the task or re-checks before parking (and running a foreground task
//! cancels the park).
//!
//! Liveness never depends on a wake: worker 0 and the main thread do not park, and every parked worker wakes after
//! `park_max`. Shutdown wakes all parked workers (and a worker does not park once the scheduler is no longer active).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering, fence};
use std::thread::Thread;
use std::time::{Duration, Instant};

/// Set in a runnable's metadata (its task id) for a background task: a long-running polling future (see the module
/// docs). Task ids come from a counter that never gets near this bit.
pub(crate) const BACKGROUND_TASK: usize = 1 << (usize::BITS - 1);

const AWAKE: u8 = 0;
const PARKED: u8 = 1;

#[derive(Debug, Default)]
struct Slot {
    state: AtomicU8,
    thread: OnceLock<Thread>,
}

/// The parking lot of one work-stealing pool: one slot per worker thread (slot 0 never parks).
#[derive(Debug)]
pub(crate) struct IdleParking {
    /// `None`: never park (the behaviour before IDLE-PARK1); pushes then skip the fence as well.
    spin: Option<Duration>,
    park_max: Duration,
    sleepers: AtomicUsize,
    next: AtomicUsize,
    slots: Vec<Slot>,
}

/// How a park attempt ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Parked {
    /// A producer woke this worker: spin again for the full budget.
    Woken,
    /// `park_max` passed: make one pass over the queues, then park again without spinning.
    TimedOut,
}

impl IdleParking {
    pub(crate) fn new(workers: usize, spin: Option<Duration>, park_max: Duration) -> Self {
        IdleParking {
            spin,
            park_max,
            sleepers: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
            slots: (0..workers).map(|_| Slot::default()).collect(),
        }
    }

    /// The spin budget, `None` when workers never park.
    pub(crate) fn spin(&self) -> Option<Duration> {
        self.spin
    }

    /// Whether worker `w` may park at all (worker 0 never does).
    pub(crate) fn may_park(&self, w: usize) -> bool {
        self.spin.is_some() && w != 0 && w < self.slots.len()
    }

    /// Records the calling thread as worker `w` (called once by each worker thread when it starts).
    pub(crate) fn register(&self, w: usize) {
        if let Some(s) = self.slots.get(w) {
            let _ = s.thread.set(std::thread::current());
        }
    }

    /// Called after a foreground task was pushed: wakes one parked worker if there is one. The fence pairs with the one
    /// in [`announce`](Self::announce) (see the module docs).
    #[inline]
    pub(crate) fn notify(&self) {
        if self.spin.is_none() {
            return;
        }
        fence(Ordering::SeqCst);
        if self.sleepers.load(Ordering::Relaxed) != 0 {
            self.wake_one();
        }
    }

    /// Called after a task was pushed to worker `w`'s own queue: wakes that worker if it is parked (same fence pairing).
    #[inline]
    pub(crate) fn notify_worker(&self, w: usize) {
        if self.spin.is_none() {
            return;
        }
        fence(Ordering::SeqCst);
        if let Some(s) = self.slots.get(w)
            && s.state.load(Ordering::Relaxed) == PARKED
        {
            self.wake(s);
        }
    }

    #[cold]
    fn wake_one(&self) {
        let n = self.slots.len();
        let start = self.next.fetch_add(1, Ordering::Relaxed);
        for k in 0..n {
            if self.wake(&self.slots[(start + k) % n]) {
                return;
            }
        }
    }

    fn wake(&self, s: &Slot) -> bool {
        if s.state
            .compare_exchange(PARKED, AWAKE, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            self.sleepers.fetch_sub(1, Ordering::Relaxed);
            if let Some(t) = s.thread.get() {
                t.unpark();
            }
            true
        } else {
            false
        }
    }

    /// Wakes every parked worker (shutdown, panic). The fence pairs with the one in [`announce`](Self::announce), so a
    /// worker that announces itself after the caller's status store sees that store in its re-check.
    pub(crate) fn wake_all(&self) {
        fence(Ordering::SeqCst);
        for s in &self.slots {
            self.wake(s);
        }
    }

    /// Step 1 of parking: worker `w` announces it is about to sleep. The caller must then re-check the queues and the
    /// scheduler status and call [`cancel`](Self::cancel) if it found anything, or [`park`](Self::park) otherwise.
    pub(crate) fn announce(&self, w: usize) {
        let s = &self.slots[w];
        s.state.store(PARKED, Ordering::SeqCst);
        self.sleepers.fetch_add(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// The re-check found work: worker `w` stays awake (unless a waker already set it awake, which is the same).
    pub(crate) fn cancel(&self, w: usize) {
        let s = &self.slots[w];
        if s.state
            .compare_exchange(PARKED, AWAKE, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            self.sleepers.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Step 2: sleep until woken or `park_max` has passed.
    pub(crate) fn park(&self, w: usize) -> Parked {
        let s = &self.slots[w];
        let deadline = Instant::now() + self.park_max;
        loop {
            if s.state.load(Ordering::Acquire) == AWAKE {
                return Parked::Woken;
            }
            let now = Instant::now();
            if now >= deadline {
                if s.state
                    .compare_exchange(PARKED, AWAKE, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    self.sleepers.fetch_sub(1, Ordering::Relaxed);
                    return Parked::TimedOut;
                }
                return Parked::Woken;
            }
            std::thread::park_timeout(deadline - now);
        }
    }

    #[cfg(test)]
    fn sleepers(&self) -> usize {
        self.sleepers.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn never_park_and_worker_zero() {
        let p = IdleParking::new(3, None, Duration::from_millis(1));
        assert!(!p.may_park(1));
        let p = IdleParking::new(3, Some(Duration::ZERO), Duration::from_millis(1));
        assert!(!p.may_park(0));
        assert!(p.may_park(1) && p.may_park(2));
        assert!(!p.may_park(3));
    }

    #[test]
    fn cancel_and_timeout_keep_the_count() {
        let p = IdleParking::new(2, Some(Duration::ZERO), Duration::from_micros(200));
        p.register(1);
        p.announce(1);
        assert_eq!(p.sleepers(), 1);
        p.cancel(1);
        assert_eq!(p.sleepers(), 0);
        p.cancel(1); // a second cancel is a no-op
        assert_eq!(p.sleepers(), 0);
        p.announce(1);
        assert_eq!(p.park(1), Parked::TimedOut);
        assert_eq!(p.sleepers(), 0);
    }

    /// A producer that pushes and notifies while the worker announces and re-checks: the item is always either seen by
    /// the re-check or the worker is woken (never left asleep until the timeout with an item queued).
    #[test]
    fn no_lost_wakeup() {
        for _ in 0..2000 {
            // a fresh lot per round: a slot keeps the first thread that registers (in the pool, its one worker)
            let p = Arc::new(IdleParking::new(
                2,
                Some(Duration::ZERO),
                Duration::from_secs(5),
            ));
            let item = Arc::new(AtomicBool::new(false));
            let worker = {
                let (p, item) = (p.clone(), item.clone());
                std::thread::spawn(move || {
                    p.register(1);
                    p.announce(1);
                    if item.load(Ordering::SeqCst) {
                        p.cancel(1);
                        return Parked::Woken;
                    }
                    p.park(1)
                })
            };
            item.store(true, Ordering::SeqCst);
            p.notify();
            let t0 = Instant::now();
            assert_eq!(worker.join().unwrap(), Parked::Woken);
            assert!(t0.elapsed() < Duration::from_secs(4), "lost wakeup");
            assert_eq!(p.sleepers(), 0);
        }
    }

    #[test]
    fn wake_all_wakes_everyone() {
        let p = Arc::new(IdleParking::new(
            4,
            Some(Duration::ZERO),
            Duration::from_secs(5),
        ));
        let hs: Vec<_> = (1..4)
            .map(|w| {
                let p = p.clone();
                std::thread::spawn(move || {
                    p.register(w);
                    p.announce(w);
                    p.park(w)
                })
            })
            .collect();
        while p.sleepers() < 3 {
            std::thread::yield_now();
        }
        p.wake_all();
        for h in hs {
            assert_eq!(h.join().unwrap(), Parked::Woken);
        }
        assert_eq!(p.sleepers(), 0);
    }
}
