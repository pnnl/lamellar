//! Extraction of the lock-owner side of `DistRwLock` (darc/global_rw_darc.rs at 77320f1e) with the GLA-SLOW1 FIFO
//! wait queue: `acquire` (fast path and queueing), `can_grant`, `take`, `grant_waiting`, `reader_unlock`,
//! `release_writer`, the collective-write watchers and arrival barriers, `Waiter`, `QueuedRequest::wait` and its
//! `Drop`, and the read guard's local clone count. `parking_lot::Mutex` becomes `loom::sync::Mutex`,
//! `futures_util::task::AtomicWaker` becomes `loom::future::AtomicWaker`; everything else is copied.
//!
//! A `LockAm` and its `UnlockAm` run on the lock-owner PE; the requesting PE's critical section runs in between.
//! Here one loom thread is one request: it awaits the lock (as the LockAm does), runs the critical section on the
//! guarded data, and releases (as the UnlockAm does). The data is a loom `UnsafeCell`, so loom reports a reader and
//! a writer (or two writers) that are not ordered by the lock.
//!
//! Ghost state (not in the runtime): each request takes an arrival ticket under the queue mutex when it enters
//! `acquire`, and every grant appends the ticket to a grant log, also under the mutex, so FIFO order can be
//! checked: requests are granted in the order they arrived.

use crate::harness::ev;
use crate::sc::{AtomicBool, AtomicUsize};
use loom::cell::UnsafeCell;
use loom::future::AtomicWaker;
use loom::sync::{Arc, Mutex};
use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::Ordering::SeqCst;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    Read,
    Write(usize),
}

#[derive(Debug)]
struct Waiter {
    granted: AtomicBool,
    waker: AtomicWaker,
    /// ghost: arrival ticket
    ticket: usize,
}

impl Waiter {
    fn new(ticket: usize) -> Waiter {
        Waiter {
            granted: AtomicBool::new(false),
            waker: AtomicWaker::new(),
            ticket,
        }
    }
    fn grant(&self) {
        self.granted.store(true, SeqCst);
        self.waker.wake();
    }
    fn is_granted(&self) -> bool {
        self.granted.load(SeqCst)
    }
}

#[derive(Default)]
struct WaitQueue {
    queue: VecDeque<(Want, Arc<Waiter>)>,
    watchers: Vec<(usize, Arc<Waiter>)>,
    /// ghost: next arrival ticket and the grant log (tickets in grant order)
    next_ticket: usize,
    grants: Vec<usize>,
}

impl WaitQueue {
    fn len(&self) -> usize {
        self.queue.len() + self.watchers.len()
    }
}

/// Ghost occupancy of the critical section.
#[derive(Default)]
pub struct Occupancy {
    readers_in: usize,
    writers_in: usize,
}

pub struct DistRwLock {
    num_pes: usize,
    readers: AtomicUsize,
    writer: AtomicUsize,
    lock_arrivals: AtomicUsize,
    unlock_arrivals: AtomicUsize,
    waiters: Mutex<WaitQueue>,
    data: UnsafeCell<u64>,
    occ: StdMutex<Occupancy>,
}

impl DistRwLock {
    pub fn new(num_pes: usize) -> DistRwLock {
        DistRwLock {
            num_pes,
            readers: AtomicUsize::new(0),
            writer: AtomicUsize::new(num_pes),
            lock_arrivals: AtomicUsize::new(0),
            unlock_arrivals: AtomicUsize::new(0),
            waiters: Mutex::new(WaitQueue::default()),
            data: UnsafeCell::new(0),
            occ: StdMutex::new(Occupancy::default()),
        }
    }

    pub fn dirty_num_locks(&self) -> usize {
        let mut locks = 0;
        locks += self.readers.load(SeqCst);
        if self.writer.load(SeqCst) != self.num_pes {
            locks += 1;
        }
        if self.lock_arrivals.load(SeqCst) != self.unlock_arrivals.load(SeqCst) {
            locks += 1;
        }
        locks += self.waiters.lock().unwrap().len();
        locks
    }

    fn collective_barrier_target(&self, collective_cnt: usize) -> usize {
        (collective_cnt - self.num_pes) * self.num_pes
    }

    fn can_grant(&self, want: Want) -> bool {
        let free = self.writer.load(SeqCst) == self.num_pes;
        match want {
            Want::Read => free,
            Want::Write(_) => free && self.readers.load(SeqCst) == 0,
        }
    }

    fn take(&self, want: Want, q: &mut WaitQueue) {
        match want {
            Want::Read => {
                self.readers.fetch_add(1, SeqCst);
            }
            Want::Write(id) => {
                self.writer.store(id, SeqCst);
                q.watchers.retain(|(cnt, w)| {
                    if *cnt == id {
                        w.grant();
                        false
                    } else {
                        true
                    }
                });
            }
        }
    }

    fn grant_waiting(&self, q: &mut WaitQueue) {
        while let Some(&(want, _)) = q.queue.front() {
            if !self.can_grant(want) {
                break;
            }
            let (want, waiter) = q.queue.pop_front().expect("front exists");
            self.take(want, q);
            q.grants.push(waiter.ticket);
            waiter.grant();
        }
    }

    /// The first part of `acquire`: the fast path, or queue the request. `None` means granted at once.
    fn enqueue(&self, want: Want) -> Option<Arc<Waiter>> {
        let mut q = self.waiters.lock().unwrap();
        let ticket = q.next_ticket;
        q.next_ticket += 1;
        if q.queue.is_empty() && self.can_grant(want) {
            self.take(want, &mut q);
            q.grants.push(ticket);
            return None;
        }
        let waiter = Arc::new(Waiter::new(ticket));
        q.queue.push_back((want, waiter.clone()));
        Some(waiter)
    }

    pub async fn acquire(&self, want: Want) {
        let waiter = self.enqueue(want);
        if let Some(waiter) = waiter {
            QueuedRequest {
                lock: self,
                waiter,
                done: false,
            }
            .wait()
            .await;
        }
    }

    pub async fn async_collective_writer_lock(&self, pe: usize, collective_cnt: usize) {
        if pe == 0 {
            self.acquire(Want::Write(collective_cnt)).await;
        } else {
            let waiter = {
                let mut q = self.waiters.lock().unwrap();
                if self.writer.load(SeqCst) == collective_cnt {
                    None
                } else {
                    let waiter = Arc::new(Waiter::new(usize::MAX));
                    q.watchers.push((collective_cnt, waiter.clone()));
                    Some(waiter)
                }
            };
            if let Some(waiter) = waiter {
                QueuedRequest {
                    lock: self,
                    waiter,
                    done: false,
                }
                .wait()
                .await;
            }
        }
        let target = self.collective_barrier_target(collective_cnt);
        self.lock_arrivals.fetch_add(1, SeqCst);
        while self.lock_arrivals.load(SeqCst) < target {
            yield_now().await;
        }
    }

    pub fn reader_unlock(&self) {
        let mut q = self.waiters.lock().unwrap();
        self.readers.fetch_sub(1, SeqCst);
        self.grant_waiting(&mut q);
    }

    pub fn release_writer(&self, id: usize) {
        let mut q = self.waiters.lock().unwrap();
        if let Err(val) = self
            .writer
            .compare_exchange(id, self.num_pes, SeqCst, SeqCst)
        {
            drop(q);
            panic!("should not be trying to unlock another pes lock {id} {val}");
        }
        self.grant_waiting(&mut q);
    }

    pub async fn collective_writer_unlock(&self, pe: usize, collective_cnt: usize) {
        if collective_cnt != self.writer.load(SeqCst) {
            panic!("ERROR: Mismatched collective lock calls");
        }
        let target = self.collective_barrier_target(collective_cnt);
        self.unlock_arrivals.fetch_add(1, SeqCst);
        while self.unlock_arrivals.load(SeqCst) < target {
            yield_now().await;
        }
        if pe == 0 {
            self.release_writer(collective_cnt);
        }
    }

    /// The critical section: read or write the data, with ghost occupancy checks.
    pub fn critical(&self, who: &'static str, write: bool) {
        {
            let mut o = self.occ.lock().unwrap();
            if write {
                assert!(
                    o.readers_in == 0 && o.writers_in == 0,
                    "mutual exclusion: {who} writes while the lock is held"
                );
                o.writers_in += 1;
            } else {
                assert!(
                    o.writers_in == 0,
                    "mutual exclusion: {who} reads while a writer holds the lock"
                );
                o.readers_in += 1;
            }
        }
        ev(
            who,
            if write {
                "in write section"
            } else {
                "in read section"
            },
            0,
        );
        if write {
            self.data.with_mut(|p| unsafe { *p += 1 });
        } else {
            self.data.with(|p| unsafe { std::ptr::read(p) });
        }
        let mut o = self.occ.lock().unwrap();
        if write {
            o.writers_in -= 1;
        } else {
            o.readers_in -= 1;
        }
    }

    /// End-of-execution checks: FIFO grant order and a free lock with nothing queued.
    pub fn check_end(&self) {
        let q = self.waiters.lock().unwrap();
        let mut sorted = q.grants.clone();
        sorted.sort();
        assert_eq!(
            q.grants, sorted,
            "FIFO: grants out of arrival order {:?}",
            q.grants
        );
        drop(q);
        assert_eq!(self.dirty_num_locks(), 0, "lock not free at the end");
    }

    pub fn grants(&self) -> Vec<usize> {
        self.waiters.lock().unwrap().grants.clone()
    }
}

struct QueuedRequest<'a> {
    lock: &'a DistRwLock,
    waiter: Arc<Waiter>,
    done: bool,
}

impl QueuedRequest<'_> {
    async fn wait(mut self) {
        poll_fn(|cx| {
            if self.waiter.is_granted() {
                return Poll::Ready(());
            }
            self.waiter.waker.register_by_ref(cx.waker());
            if self.waiter.is_granted() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        self.done = true;
    }
}

impl Drop for QueuedRequest<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut q = self.lock.waiters.lock().unwrap();
        if self.waiter.is_granted() {
            return;
        }
        q.queue.retain(|(_, w)| !Arc::ptr_eq(w, &self.waiter));
        q.watchers.retain(|(_, w)| !Arc::ptr_eq(w, &self.waiter));
        self.lock.grant_waiting(&mut q);
    }
}

/// `crate::utils::yield_now`: wake self, return Pending once.
fn yield_now() -> impl Future<Output = ()> {
    let mut yielded = false;
    poll_fn(move |cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            loom::thread::yield_now();
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
}

fn noop_waker() -> Waker {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    // SAFETY: the vtable functions ignore the data pointer.
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

// ---------------------------------------------------------------------------------------------------------------
// Scenarios (target 2)

/// One request: acquire `want`, run the critical section, release.
fn request(l: &DistRwLock, who: &'static str, want: Want) {
    loom::future::block_on(l.acquire(want));
    ev(who, "granted", 0);
    l.critical(who, matches!(want, Want::Write(_)));
    match want {
        Want::Read => l.reader_unlock(),
        Want::Write(id) => l.release_writer(id),
    }
    ev(who, "released", 0);
}

/// Runs the requests, one loom thread each (the first on the model's main thread), and checks the end state.
pub fn requests(num_pes: usize, wants: &'static [Want]) {
    const NAMES: [&str; 4] = ["r0", "r1", "r2", "r3"];
    let l = Arc::new(DistRwLock::new(num_pes));
    let mut hs = vec![];
    for (i, w) in wants.iter().enumerate().skip(1) {
        let l2 = l.clone();
        let w = *w;
        hs.push(loom::thread::spawn(move || request(&l2, NAMES[i], w)));
    }
    request(&l, NAMES[0], wants[0]);
    for h in hs {
        h.join().unwrap();
    }
    l.check_end();
}

/// A queued request is cancelled (its LockAm future dropped, as at shutdown) while another request waits behind it.
/// The holder `r0` and the request behind (`r2`) must both get the lock; if the cancelled one was granted before
/// its future was dropped, it holds the lock and releases it (as its matching unlock would).
pub fn cancel_queued() {
    let l = Arc::new(DistRwLock::new(3));
    let l1 = l.clone();
    let c = loom::thread::spawn(move || {
        let mut fut = Box::pin(l1.acquire(Want::Write(1)));
        let w = noop_waker();
        let mut cx = Context::from_waker(&w);
        let granted = matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Ready(()));
        if granted {
            ev("r1", "granted at once", 0);
            drop(fut);
            l1.critical("r1", true);
            l1.release_writer(1);
        } else {
            ev("r1", "cancel", 0);
            drop(fut);
            // granted between the poll and the drop: the lock is held for this request
            let held = l1.writer.load(SeqCst) == 1;
            if held {
                ev("r1", "was granted before the cancel", 0);
                l1.release_writer(1);
            }
        }
    });
    let l2 = l.clone();
    let r = loom::thread::spawn(move || request(&l2, "r2", Want::Read));
    request(&l, "r0", Want::Write(0));
    c.join().unwrap();
    r.join().unwrap();
    // FIFO is not checked here: a cancelled request leaves the log with a gap or as granted-and-released
    assert_eq!(l.dirty_num_locks(), 0, "lock not free at the end");
}

/// A collective write on a 2-PE team (rank 0 takes the write lock under `collective_cnt`, rank 1 waits as a
/// watcher), racing a reader. Both arrival barriers are included.
pub fn collective_vs_reader() {
    let num_pes = 2;
    let cnt = num_pes + 1; // first collective_write
    let l = Arc::new(DistRwLock::new(num_pes));
    let l1 = l.clone();
    let p1 = loom::thread::spawn(move || {
        loom::future::block_on(async {
            l1.async_collective_writer_lock(1, cnt).await;
            ev("pe1", "collective granted", 0);
            l1.collective_writer_unlock(1, cnt).await;
        });
    });
    let l2 = l.clone();
    let r = loom::thread::spawn(move || request(&l2, "rd", Want::Read));
    loom::future::block_on(async {
        l.async_collective_writer_lock(0, cnt).await;
        ev("pe0", "collective granted", 0);
        l.critical("pe0", true);
        l.collective_writer_unlock(0, cnt).await;
    });
    p1.join().unwrap();
    r.join().unwrap();
    l.check_end();
}

/// The read guard's local clone count (`GlobalRwDarcReadGuard` Clone/Drop): two clones dropped on two threads at
/// once send exactly one UnlockAm.
pub fn read_guard_clones() {
    let local_cnt = Arc::new(AtomicUsize::new(1));
    let unlocks = Arc::new(AtomicUsize::new(0));
    // clone
    local_cnt.fetch_add(1, SeqCst);
    let (c2, u2) = (local_cnt.clone(), unlocks.clone());
    let h = loom::thread::spawn(move || {
        if c2.fetch_sub(1, SeqCst) == 1 {
            u2.fetch_add(1, SeqCst);
        }
    });
    if local_cnt.fetch_sub(1, SeqCst) == 1 {
        unlocks.fetch_add(1, SeqCst);
    }
    h.join().unwrap();
    assert_eq!(
        unlocks.load(SeqCst),
        1,
        "read guard sent {} unlocks",
        unlocks.load(SeqCst)
    );
}
