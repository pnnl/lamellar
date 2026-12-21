//! Target 4 (GRWD-T1): the wait loop of `block_on_local` (scheduler/block_on.rs at 77320f1e) with its one-entry
//! slot, and the fix that helps once after a run in which the future woke itself.
//!
//! Extracted as is: the slot (`AtomicCell<Option<Runnable>>`, here an `AtomicUsize` 0/1 used with `swap`), the
//! schedule function (abort if the slot was full), and the loop. Not extracted but re-implemented: async_task's
//! task state machine. `Task` below follows async_task 4.x's documented behaviour, which the loop relies on: a wake
//! of an idle task schedules it (once), a wake while it runs marks it and `run` schedules it again when the poll
//! returns and returns `true`, a wake of a completed task does nothing. So this checks the loop against that
//! contract, not async_task's own code.

use crate::harness::ev;
use crate::sc::{AtomicBool, AtomicUsize};
use loom::future::AtomicWaker;
use loom::sync::{Arc, Mutex};
use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize as GUsize;
use std::sync::atomic::Ordering::{Relaxed as G, SeqCst};

const SCHEDULED: usize = 1;
const RUNNING: usize = 2;
const COMPLETED: usize = 4;

/// What the `block_on` future waits for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FutureKind {
    /// waits by yielding (`yield_now` in a loop), as the darc conversions do
    Yielding,
    /// registers its waker and is woken by another thread (an AM completing on a worker)
    Waker,
}

pub struct Shared {
    kind: FutureKind,
    state: AtomicUsize,
    slot: AtomicUsize,
    /// what the future waits for: set by the unlock AM (`help` runs it) or by the worker thread
    flag: AtomicBool,
    waker: AtomicWaker,
    /// the executor's queue that `help` drains (one entry: the unlock AM)
    queue: Mutex<VecDeque<()>>,
    /// ghost: other threads still running
    others: GUsize,
}

impl Shared {
    /// `schedule`: put the Runnable in the slot; abort if one was already there.
    fn schedule(&self) {
        if self.slot.swap(1, SeqCst) == 1 {
            panic!("a block_on task was scheduled twice (async_task invariant broken)");
        }
    }

    /// A wake (async_task `Waker::wake`).
    fn wake(&self) {
        let mut s = self.state.load(SeqCst);
        loop {
            if s & (COMPLETED | SCHEDULED) != 0 {
                return;
            }
            match self
                .state
                .compare_exchange(s, s | SCHEDULED, SeqCst, SeqCst)
            {
                Ok(_) => {
                    if s & RUNNING == 0 {
                        self.schedule();
                    }
                    return;
                }
                Err(a) => s = a,
            }
        }
    }

    /// One poll of the future. Returns true when ready.
    fn poll(&self) -> bool {
        if self.flag.load(SeqCst) {
            return true;
        }
        match self.kind {
            FutureKind::Yielding => {
                // yield_now: wake self, Pending
                self.wake();
                false
            }
            FutureKind::Waker => {
                self.waker.register_by_ref(&waker_for(self));
                self.flag.load(SeqCst)
            }
        }
    }

    /// `Runnable::run`: returns true if the task was woken while it ran (and is scheduled again).
    fn run(&self) -> bool {
        let mut s = self.state.load(SeqCst);
        loop {
            match self
                .state
                .compare_exchange(s, (s & !SCHEDULED) | RUNNING, SeqCst, SeqCst)
            {
                Ok(_) => break,
                Err(a) => s = a,
            }
        }
        if self.poll() {
            self.state.store(COMPLETED, SeqCst);
            return false;
        }
        let mut s = self.state.load(SeqCst);
        loop {
            match self.state.compare_exchange(s, s & !RUNNING, SeqCst, SeqCst) {
                Ok(_) => break,
                Err(a) => s = a,
            }
        }
        if s & SCHEDULED != 0 {
            self.schedule();
            true
        } else {
            false
        }
    }

    fn is_finished(&self) -> bool {
        self.state.load(SeqCst) & COMPLETED != 0
    }

    /// `help` (`exec_task`): run one queued task on this thread, or nothing.
    fn help(&self) {
        let job = self.queue.lock().unwrap().pop_front();
        if job.is_some() {
            ev("main", "help runs the unlock AM", 0);
            self.flag.store(true, SeqCst);
            self.waker.wake();
        } else {
            loom::thread::yield_now();
        }
    }
}

fn waker_for(s: &Shared) -> std::task::Waker {
    use std::task::{RawWaker, RawWakerVTable, Waker};
    fn clone(p: *const ()) -> RawWaker {
        RawWaker::new(p, &VT)
    }
    fn wake(p: *const ()) {
        // SAFETY: the pointer is the `Shared` of the current execution, alive until the model's threads join.
        unsafe { &*(p as *const Shared) }.wake();
    }
    fn drop(_: *const ()) {}
    static VT: RawWakerVTable = RawWakerVTable::new(clone, wake, wake, drop);
    // SAFETY: see `wake`.
    unsafe { Waker::from_raw(RawWaker::new(s as *const Shared as *const (), &VT)) }
}

/// The wait loop, with (`fixed`) or without the GRWD-T1 help-once.
fn block_on_loop(s: &Shared, fixed: bool) {
    let mut rounds = 0usize;
    let mut idle = 0usize;
    // the first Runnable is run at once
    s.state.store(SCHEDULED, SeqCst);
    let mut yielded = s.run();
    while !s.is_finished() {
        rounds += 1;
        if rounds > 200 {
            panic!("bound: block_on loop exceeded 200 rounds");
        }
        // other threads run in parallel with this loop on a real machine; let loom schedule them
        loom::thread::yield_now();
        if s.others.load(G) == 0 {
            idle += 1;
            if idle > 16 {
                panic!(
                    "hang: block_on never finishes ({rounds} rounds; the future keeps yielding and help never runs)"
                );
            }
        }
        if fixed && yielded {
            s.help();
        }
        if s.slot.swap(0, SeqCst) == 1 {
            yielded = s.run();
        } else {
            yielded = false;
            s.help();
        }
    }
    ev("main", "block_on done after rounds", rounds);
}

/// Single-thread executor: the future waits for an unlock AM that only `help` on this thread can run. A network
/// thread delivers the unlock AM into the executor queue at some point.
pub fn yielding_single_thread(fixed: bool) {
    let s = Arc::new(Shared {
        kind: FutureKind::Yielding,
        state: AtomicUsize::new(0),
        slot: AtomicUsize::new(0),
        flag: AtomicBool::new(false),
        waker: AtomicWaker::new(),
        queue: Mutex::new(VecDeque::new()),
        others: GUsize::new(1),
    });
    let s2 = s.clone();
    let net = loom::thread::spawn(move || {
        s2.queue.lock().unwrap().push_back(());
        ev("net", "unlock AM queued", 0);
        s2.others.fetch_sub(1, G);
    });
    block_on_loop(&s, fixed);
    net.join().unwrap();
}

/// The future registers its waker; a worker thread completes the work and wakes it at any point, including while
/// the future runs. Checks the slot invariant (never scheduled twice) and that no wake is lost.
pub fn waker_worker(fixed: bool) {
    let s = Arc::new(Shared {
        kind: FutureKind::Waker,
        state: AtomicUsize::new(0),
        slot: AtomicUsize::new(0),
        flag: AtomicBool::new(false),
        waker: AtomicWaker::new(),
        queue: Mutex::new(VecDeque::new()),
        others: GUsize::new(1),
    });
    let s2 = s.clone();
    let w = loom::thread::spawn(move || {
        s2.flag.store(true, SeqCst);
        s2.waker.wake();
        ev("worker", "flag set, woken", 0);
        s2.others.fetch_sub(1, G);
    });
    block_on_loop(&s, fixed);
    w.join().unwrap();
    assert_eq!(s.slot.load(SeqCst), 0, "a Runnable was left in the slot");
}
