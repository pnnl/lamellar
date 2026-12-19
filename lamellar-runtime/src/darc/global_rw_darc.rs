//! This module defines the `GlobalRwDarc` type, which provides a distributed read-write lock mechanism across multiple processing elements (PEs).

use core::marker::PhantomData;
use futures_util::task::AtomicWaker;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::VecDeque;
use std::fmt;
use std::future::poll_fn;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::Poll;
use tracing::{debug, trace};

use crate::{
    LamellarEnv, LamellarTeam,
    active_messaging::RemotePtr,
    darc::{__NetworkDarc, Darc, DarcCommPtr, DarcInner, DarcMode},
    lamellae::{CommAllocAddr, CommMem},
    lamellar_team::{IntoLamellarTeam, LamellarTeamRT},
};

use super::CommAlloc;
use super::handle::{
    GlobalRwDarcCollectiveWriteHandle, GlobalRwDarcHandle, GlobalRwDarcReadHandle,
    GlobalRwDarcWriteHandle, IntoDarcHandle, IntoLocalRwDarcHandle,
};

#[derive(serde::Serialize, serde::Deserialize, Debug)]
enum LockType {
    Read,
    Write,
    CollectiveWrite(usize),
}

#[derive(Debug)]
#[repr(C)]
pub(crate) struct DistRwLock<T> {
    readers: AtomicUsize,
    writer: AtomicUsize,
    lock_arrivals: AtomicUsize,
    unlock_arrivals: AtomicUsize,
    collective_cnt: AtomicUsize,
    /// On the lock-owner PE (team rank 0), the requests waiting for the lock, granted in arrival order (GLA-SLOW1).
    /// Every change of `readers` and `writer` is made with it locked. Unused on the other PEs.
    waiters: parking_lot::Mutex<WaitQueue>,
    // local_cnt: AtomicUsize, //eventually we can do an optimization potentially where if we already have the global lock and another local request comes in we keep it (although this could cause starvation)
    // local_state: Mutex<Option<LockType>>,
    team: Darc<LamellarTeamRT>,
    data: std::cell::UnsafeCell<T>,
}

// SAFETY: `Send` with `T: Send` as for `RwLock<T>`. `Sync` is NOT fully justified (BE-DARC1): like `RwLock<T>` it
// needs `T: Send + Sync`, because read guards on several threads share `&T`; with only `T: Send` a `Cell`-like item can
// be raced through `GlobalRwDarc::read`.
unsafe impl<T: Send> Send for DistRwLock<T> {}
// SAFETY: see the `Send` impl above (BE-DARC1).
unsafe impl<T: Send> Sync for DistRwLock<T> {}

/// # Safety
///
/// The lock is assumed to be allocated in rdma able memory (so we can look up the corresponding address on a remote pe).
/// since this is intended to be wrapped by a Darc there should be no issues
/// usage outside of a darc is undefined
impl<T> DistRwLock<T> {
    pub(crate) fn new<U: Into<IntoLamellarTeam>>(data: T, team: U) -> DistRwLock<T> {
        let team = team.into().team.clone();
        DistRwLock {
            readers: AtomicUsize::new(0),
            writer: AtomicUsize::new(team.num_pes),
            lock_arrivals: AtomicUsize::new(0),
            unlock_arrivals: AtomicUsize::new(0),
            collective_cnt: AtomicUsize::new(team.num_pes + 1),
            waiters: parking_lot::Mutex::new(WaitQueue::default()),
            // local_cnt: AtomicUsize::new(0),
            // local_state: Mutex::new(None),
            team,
            data: std::cell::UnsafeCell::new(data),
        }
    }
    pub(crate) fn into_inner(self) -> T {
        self.data.into_inner()
    }

    pub(crate) fn dirty_num_locks(&self) -> usize {
        let mut locks = 0;
        locks += self.readers.load(Ordering::SeqCst);
        if self.writer.load(Ordering::SeqCst) != self.team.num_pes {
            locks += 1;
        }
        if self.lock_arrivals.load(Ordering::SeqCst) != self.unlock_arrivals.load(Ordering::SeqCst)
        {
            locks += 1;
        }
        // requests still waiting will take the lock
        locks += self.waiters.lock().len();
        locks
    }

    /// Cumulative arrival count (across the whole lifetime of this lock) required for
    /// every PE to have arrived at the given `collective_cnt` generation's barrier.
    /// `collective_cnt` starts at `num_pes + 1` and increases by 1 per `collective_write()`
    /// call, so this converts it back into a 1-indexed generation number and scales by
    /// `num_pes` to get the running total needed for that generation to be fully arrived.
    fn collective_barrier_target(&self, collective_cnt: usize) -> usize {
        (collective_cnt - self.team.num_pes) * self.team.num_pes
    }

    /// Whether `want` can be granted now, ignoring the queue: a read share needs no writer, the write lock needs no
    /// writer and no readers. Called with `waiters` locked.
    fn can_grant(&self, want: Want) -> bool {
        let free = self.writer.load(Ordering::SeqCst) == self.team.num_pes;
        match want {
            Want::Read => free,
            Want::Write(_) => free && self.readers.load(Ordering::SeqCst) == 0,
        }
    }

    /// Takes `want` (which `can_grant` allowed). Called with `waiters` locked. Taking the write lock under a
    /// collective id wakes that collective write's other participants.
    fn take(&self, want: Want, q: &mut WaitQueue) {
        match want {
            Want::Read => {
                self.readers.fetch_add(1, Ordering::SeqCst);
            }
            Want::Write(id) => {
                self.writer.store(id, Ordering::SeqCst);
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

    /// Grants queued requests from the front, in arrival order, for as long as the front one can be granted: a run
    /// of readers together, or one writer. Called with `waiters` locked, after every release.
    fn grant_waiting(&self, q: &mut WaitQueue) {
        while let Some(&(want, _)) = q.queue.front() {
            if !self.can_grant(want) {
                break;
            }
            let (want, waiter) = q.queue.pop_front().expect("front exists");
            self.take(want, q);
            waiter.grant();
        }
    }

    /// Takes `want` on the lock-owner PE: at once when nothing is queued and it is compatible with the holders,
    /// otherwise after every request that arrived before it (GLA-SLOW1). A waiting request is woken when granted
    /// and does not poll the lock in between.
    async fn acquire(&self, want: Want) {
        let waiter = {
            let mut q = self.waiters.lock();
            if q.queue.is_empty() && self.can_grant(want) {
                self.take(want, &mut q);
                return;
            }
            let waiter = Arc::new(Waiter::default());
            q.queue.push_back((want, waiter.clone()));
            waiter
        };
        QueuedRequest {
            lock: self,
            waiter,
            done: false,
        }
        .wait()
        .await;
    }

    async fn async_reader_lock(&self, _pe: usize) {
        self.acquire(Want::Read).await;
    }

    async fn async_writer_lock(&self, pe: usize) {
        self.acquire(Want::Write(pe)).await;
    }

    async fn async_collective_writer_lock(&self, pe: usize, collective_cnt: usize) {
        debug!(target: "darc::global_rw", pe, collective_cnt, writer = self.writer.load(Ordering::SeqCst), lock_arrivals = self.lock_arrivals.load(Ordering::SeqCst), "async_collective_writer_lock: entering");
        // first lets set the normal writer lock, but will set it to a unique id all the PEs should have (it is initialized to num_pes+1 and is incremented by one after each lock)
        if pe == 0 {
            self.async_writer_lock(collective_cnt).await;
        } else {
            // wait (woken, not polling) until rank 0 holds the write lock under this collective id; the write lock is
            // granted only with no readers, and no reader is granted while it is held
            let waiter = {
                let mut q = self.waiters.lock();
                if self.writer.load(Ordering::SeqCst) == collective_cnt {
                    None
                } else {
                    let waiter = Arc::new(Waiter::default());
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
        // at this point at least PE pe and PE 0 have entered the lock,
        // and PE 0 has obtained the global lock
        // we need to ensure everyone else has.
        let target = self.collective_barrier_target(collective_cnt);
        let arrived = self.lock_arrivals.fetch_add(1, Ordering::SeqCst) + 1;
        debug!(target: "darc::global_rw", pe, collective_cnt, arrived, target, "async_collective_writer_lock: entered collective barrier, waiting for all PEs");
        while self.lock_arrivals.load(Ordering::SeqCst) < target {
            crate::utils::yield_now().await;
        }
        debug!(target: "darc::global_rw", pe, collective_cnt, "async_collective_writer_lock: all PEs entered, lock acquired");
        //at this point we have to global write lock and everyone has entered the collective write lock
    }

    /// # Safety
    ///
    /// The lock must be held when calling this method.
    unsafe fn reader_unlock(&self, _pe: usize) {
        let mut q = self.waiters.lock();
        self.readers.fetch_sub(1, Ordering::SeqCst);
        self.grant_waiting(&mut q);
    }

    /// Releases the write lock held under `id`, then grants what was waiting for it.
    fn release_writer(&self, pe: usize, id: usize) {
        let mut q = self.waiters.lock();
        if let Err(val) =
            self.writer
                .compare_exchange(id, self.team.num_pes, Ordering::SeqCst, Ordering::SeqCst)
        {
            drop(q);
            panic!(
                "should not be trying to unlock another pes lock {:?} {:?}",
                pe, val
            );
        }
        self.grant_waiting(&mut q);
    }

    /// # Safety
    ///
    /// The lock must be held when calling this method.
    unsafe fn writer_unlock(&self, pe: usize) {
        self.release_writer(pe, pe);
    }

    async unsafe fn collective_writer_unlock(&self, pe: usize, collective_cnt: usize) {
        debug!(target: "darc::global_rw", pe, collective_cnt, writer = self.writer.load(Ordering::SeqCst), unlock_arrivals = self.unlock_arrivals.load(Ordering::SeqCst), "collective_writer_unlock: entering");
        if collective_cnt != self.writer.load(Ordering::SeqCst) {
            panic!(
                "ERROR: Mismatched collective lock calls {collective_cnt} {:?}",
                self.writer.load(Ordering::SeqCst)
            );
        }
        // wait for everyone to enter the collective unlock call
        let target = self.collective_barrier_target(collective_cnt);
        let arrived = self.unlock_arrivals.fetch_add(1, Ordering::SeqCst) + 1;
        debug!(target: "darc::global_rw", pe, collective_cnt, arrived, target, "collective_writer_unlock: entered collective barrier, waiting for all PEs");
        while self.unlock_arrivals.load(Ordering::SeqCst) < target {
            crate::utils::yield_now().await;
        }
        debug!(target: "darc::global_rw", pe, collective_cnt, "collective_writer_unlock: all PEs entered unlock");
        //we have all entered the unlock
        //now have pe 0 unlock the global write lock (other PEs are free to finish)
        if pe == 0 {
            self.release_writer(pe, collective_cnt);
        }
    }
}

/// What a queued request on the lock-owner PE waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    /// a share of the read lock
    Read,
    /// the write lock, held under this id (the requester's team rank, or a collective write's `collective_cnt`)
    Write(usize),
}

/// One waiting request. Granting it sets `granted` and wakes the task that waits.
#[derive(Debug, Default)]
struct Waiter {
    granted: AtomicBool,
    waker: AtomicWaker,
}

impl Waiter {
    fn grant(&self) {
        self.granted.store(true, Ordering::SeqCst);
        self.waker.wake();
    }
    fn is_granted(&self) -> bool {
        self.granted.load(Ordering::SeqCst)
    }
}

/// The lock-owner PE's requests that could not be granted when they arrived. `queue` is in arrival order and is
/// granted from the front only, so a writer is never overtaken by later readers and no request starves.
#[derive(Debug, Default)]
struct WaitQueue {
    queue: VecDeque<(Want, Arc<Waiter>)>,
    /// collective-write participants other than rank 0, each waiting for rank 0 to hold the write lock under the
    /// given `collective_cnt`
    watchers: Vec<(usize, Arc<Waiter>)>,
}

impl WaitQueue {
    fn len(&self) -> usize {
        self.queue.len() + self.watchers.len()
    }
}

/// A request in the `WaitQueue`, waited on by the lock AM. If the AM's future is dropped before the request is
/// granted (shutdown), the request leaves the queue so that it cannot be granted to no one and block the requests
/// behind it.
struct QueuedRequest<'a, T> {
    lock: &'a DistRwLock<T>,
    waiter: Arc<Waiter>,
    done: bool,
}

impl<T> QueuedRequest<'_, T> {
    async fn wait(mut self) {
        poll_fn(|cx| {
            if self.waiter.is_granted() {
                return Poll::Ready(());
            }
            self.waiter.waker.register(cx.waker());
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

impl<T> Drop for QueuedRequest<'_, T> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut q = self.lock.waiters.lock();
        if self.waiter.is_granted() {
            return; // granted after all: the lock is held as requested and released by the matching unlock
        }
        q.queue.retain(|(_, w)| !Arc::ptr_eq(w, &self.waiter));
        q.watchers.retain(|(_, w)| !Arc::ptr_eq(w, &self.waiter));
        self.lock.grant_waiting(&mut q);
    }
}

#[lamellar_impl::AmDataRT(Debug)]
struct LockAm {
    rwlock_addr: CommAllocAddr,
    orig_pe: usize, //with respect to the team
    lock_type: LockType,
}
#[lamellar_impl::rt_am]
impl LamellarAM for LockAm {
    async fn exec() {
        // println!("In lock am {:?}", self);
        // let lock = {
        // let inner = unsafe { &*(self.rwlock_addr as *mut DarcInner<DistRwLock<()>>) };
        let ptr: *const DarcInner<DistRwLock<()>> = self.rwlock_addr.as_ptr();
        // SAFETY: `rwlock_addr` is the requester's `DarcInner` translated with `remote_addr` to the same offset of
        // PE 0's copy of this symmetric allocation, and the AM is counted in that darc's `am_counters`, which every PE
        // waits on before the darc is freed, so the object is alive. Its item is already a `DistRwLock`: a
        // `GlobalRwDarc` exists only once `into_globalrw` returned (or `GlobalRwDarc::new`, which builds the lock
        // first), and `into_globalrw` returns on any PE only after its closing barrier, which every PE enters after
        // putting its `DistRwLock` in place (GRWD-DROP1). Viewing it as `DistRwLock<()>` reads only the
        // lock words: `DarcInner` and `DistRwLock` are `#[repr(C)]`, `item` is a pointer and `data` is the last
        // field, so the lock fields have the same offsets for every `T`. (The address is trusted as received; CORE-6.)
        let inner: &DarcInner<DistRwLock<()>> = unsafe { &*ptr };
        // inner.deserialize_update_cnts(self.orig_pe);
        let rwlock = inner.item(); //we dont actually care about the "type" we wrap here, we just need access to the meta data for the darc
        match self.lock_type {
            LockType::Read => {
                rwlock.async_reader_lock(self.orig_pe).await;
            }
            LockType::Write => {
                rwlock.async_writer_lock(self.orig_pe).await;
            }
            LockType::CollectiveWrite(cnt) => {
                rwlock.async_collective_writer_lock(self.orig_pe, cnt).await;
            }
        }
        // };
        // println!("finished lock am {:?}", self);
    }
}

#[lamellar_impl::AmDataRT(Debug)]
struct UnlockAm {
    rwlock_addr: CommAllocAddr,
    orig_pe: usize, //with respect to the team
    lock_type: LockType,
}
#[lamellar_impl::rt_am]
impl LamellarAM for UnlockAm {
    async fn exec() {
        // println!("In unlock am {:?}", self);
        // let inner = unsafe { &*(self.rwlock_addr as *mut DarcInner<DistRwLock<()>>) }; //we dont actually care about the "type" we wrap here, we just need access to the meta data for the darc
        let ptr: *const DarcInner<DistRwLock<()>> = self.rwlock_addr.as_ptr();
        // SAFETY: `rwlock_addr` is the requester's `DarcInner` translated with `remote_addr` to the same offset of
        // PE 0's copy of this symmetric allocation, and the AM is counted in that darc's `am_counters`, which every PE
        // waits on before the darc is freed, so the object is alive. Viewing it as `DistRwLock<()>` reads only the
        // lock words: `DarcInner` and `DistRwLock` are `#[repr(C)]`, `item` is a pointer and `data` is the last
        // field, so the lock fields have the same offsets for every `T`. (The address is trusted as received; CORE-6.)
        let inner: &DarcInner<DistRwLock<()>> = unsafe { &*ptr }; // inner.deserialize_update_cnts(self.orig_pe);
        let rwlock = inner.item();

        match self.lock_type {
            LockType::Read => {
                // SAFETY: an UnlockAm is sent only from the Drop of a guard of this kind, after the matching LockAm
                // completed for `orig_pe`, so this releases a lock that PE holds.
                unsafe { rwlock.reader_unlock(self.orig_pe) }
            }
            LockType::Write => {
                // SAFETY: an UnlockAm is sent only from the Drop of a guard of this kind, after the matching LockAm
                // completed for `orig_pe`, so this releases a lock that PE holds.
                unsafe { rwlock.writer_unlock(self.orig_pe) }
            }
            LockType::CollectiveWrite(cnt) => {
                // SAFETY: an UnlockAm is sent only from the Drop of a guard of this kind, after the matching LockAm
                // completed for `orig_pe`, so this releases a lock that PE holds.
                unsafe { rwlock.collective_writer_unlock(self.orig_pe, cnt).await }
            }
        }
        // println!("Finished in unlock am {:?}", self);
    }
}

/// A global read-write `Darc` read handle.
/// Any number of read guards can be held at the same time across the distributed environment.
/// The read lock will be held until all read guards are dropped across the distributed environment.
pub struct GlobalRwDarcReadGuard<T: 'static> {
    pub(crate) darc: GlobalRwDarc<T>,
    pub(crate) marker: PhantomData<&'static mut T>,
    pub(crate) local_cnt: Arc<AtomicUsize>, //this allows us to immediately clone the read guard without launching an AM, and will prevent dropping the global guard until local copies are gone
}

impl<T> Deref for GlobalRwDarcReadGuard<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: a read guard exists only after the global read lock was granted to this PE, and the lock is
        // released only when the last clone of the guard drops, so no write guard (on any PE) is live meanwhile and
        // only shared references to this PE's value exist.
        unsafe { &*self.darc.darc.data.get() }
    }
}

impl<T> Clone for GlobalRwDarcReadGuard<T> {
    fn clone(&self) -> Self {
        tracing::trace!(
            "glboal_rw_darc_read_guard[{:?}] deserialize_update_cnts {:?}",
            self.darc.darc.id,
            self.darc.inner()
        );
        self.local_cnt.fetch_add(1, Ordering::SeqCst);
        GlobalRwDarcReadGuard {
            darc: self.darc.clone(),
            marker: PhantomData,
            local_cnt: self.local_cnt.clone(),
        }
    }
}

impl<T: 'static> Drop for GlobalRwDarcReadGuard<T> {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop GlobalRwDarcReadGuard");
        // println!("dropping global rwdarc read guard");
        if self.local_cnt.fetch_sub(1, Ordering::SeqCst) == 1 {
            let inner = self.darc.inner();
            let team = inner.darc_rt_team();
            let remote_rwlock_addr = team.lamellae.comm().remote_addr(
                team.arch.world_pe(0).expect("team rank 0 exists"), // world PE of the lock holder (team rank 0)
                std::ptr::from_ref::<DarcInner<DistRwLock<T>>>(inner).cast::<()>() as usize,
            );
            let _am = team.spawn_am_pe_tg(
                0,
                UnlockAm {
                    rwlock_addr: remote_rwlock_addr,
                    orig_pe: team.team_pe.expect("darcs cant exist on non team members"),
                    lock_type: LockType::Read,
                },
                Some(inner.am_counters()),
            );
            // am.launch();
            // inner.serialize_update_cnts(1);
        }
        trace!(target: "drop", "end drop GlobalRwDarcReadGuard");
    }
}

//TODO update this so that we print locked if data is locked...
impl<T: fmt::Debug> fmt::Debug for GlobalRwDarcReadGuard<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: a read guard exists only after the global read lock was granted to this PE, and the lock is
        // released only when the last clone of the guard drops, so no write guard (on any PE) is live meanwhile and
        // only shared references to this PE's value exist.
        unsafe { fmt::Debug::fmt(&self.darc.darc.data.get().as_ref(), f) }
    }
}

/// A global read-write `Darc` write guard.
/// A single PE will hold this guard when it has a write lock on the global read-write lock associated with this `GlobalRwDarc`.
/// the lock will not be released until this guard is dropped.
pub struct GlobalRwDarcWriteGuard<T: 'static> {
    pub(crate) darc: GlobalRwDarc<T>,
    pub(crate) marker: PhantomData<&'static mut T>,
}

impl<T> Deref for GlobalRwDarcWriteGuard<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: a write guard exists only while this PE holds the global write lock (`writer` is set by a
        // compare-exchange from "free", so a second thread on the same PE cannot also acquire it) and no reader
        // holds it; the guard is not Clone, so this is the only access to this PE's value until it drops.
        unsafe { &*self.darc.darc.data.get() }
    }
}

impl<T> DerefMut for GlobalRwDarcWriteGuard<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: a write guard exists only while this PE holds the global write lock (`writer` is set by a
        // compare-exchange from "free", so a second thread on the same PE cannot also acquire it) and no reader
        // holds it; the guard is not Clone, so this is the only access to this PE's value until it drops.
        unsafe { &mut *self.darc.darc.data.get() }
    }
}

impl<T: 'static> Drop for GlobalRwDarcWriteGuard<T> {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop GlobalRwDarcWriteGuard");
        // println!("dropping write guard");
        let inner = self.darc.inner();
        let team = inner.darc_rt_team();
        let remote_rwlock_addr = team.lamellae.comm().remote_addr(
            team.arch.world_pe(0).expect("team rank 0 exists"), // world PE of the lock holder (team rank 0)
            std::ptr::from_ref::<DarcInner<DistRwLock<T>>>(inner).cast::<()>() as usize,
        );
        let _am = team.spawn_am_pe_tg(
            0,
            UnlockAm {
                rwlock_addr: remote_rwlock_addr,
                orig_pe: team.team_pe.expect("darcs cant exist on non team members"),
                lock_type: LockType::Write,
            },
            Some(inner.am_counters()),
        );
        // am.launch();
        // inner.serialize_update_cnts(1);
        trace!(target: "drop", "end drop GlobalRwDarcWriteGuard");
    }
}

impl<T: fmt::Debug> fmt::Debug for GlobalRwDarcWriteGuard<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: a write guard exists only while this PE holds the global write lock (`writer` is set by a
        // compare-exchange from "free", so a second thread on the same PE cannot also acquire it) and no reader
        // holds it; the guard is not Clone, so this is the only access to this PE's value until it drops.
        unsafe { fmt::Debug::fmt(&self.darc.darc.data.get().as_ref(), f) }
    }
}
/// A global read-write `Darc` collective write guard, each PE will hold a guard while the collective write lock is held
/// The lock is not released until all PEs have released their individual guards
pub struct GlobalRwDarcCollectiveWriteGuard<T: 'static> {
    pub(crate) darc: GlobalRwDarc<T>,
    pub(crate) collective_cnt: usize,
    pub(crate) marker: PhantomData<&'static mut T>,
}

impl<T> Deref for GlobalRwDarcCollectiveWriteGuard<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: a collective write guard exists only while the collective write lock is held by all PEs (no reader
        // or other writer anywhere); each PE's guard reaches only that PE's value, and the guard is not Clone, so it
        // is the only access to this PE's value until it drops.
        unsafe { &*self.darc.darc.data.get() }
    }
}

impl<T> DerefMut for GlobalRwDarcCollectiveWriteGuard<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: a collective write guard exists only while the collective write lock is held by all PEs (no reader
        // or other writer anywhere); each PE's guard reaches only that PE's value, and the guard is not Clone, so it
        // is the only access to this PE's value until it drops.
        unsafe { &mut *self.darc.darc.data.get() }
    }
}

impl<T: 'static> Drop for GlobalRwDarcCollectiveWriteGuard<T> {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop GlobalRwDarcCollectiveWriteGuard");
        // println!("dropping collective write guard");
        let inner = self.darc.inner();
        let team = inner.darc_rt_team();
        let remote_rwlock_addr = team.lamellae.comm().remote_addr(
            team.arch.world_pe(0).expect("team rank 0 exists"), // world PE of the lock holder (team rank 0)
            std::ptr::from_ref::<DarcInner<DistRwLock<T>>>(inner).cast::<()>() as usize,
        );
        let _am = team.spawn_am_pe_tg(
            0,
            UnlockAm {
                rwlock_addr: remote_rwlock_addr,
                orig_pe: team.team_pe.expect("darcs cant exist on non team members"),
                lock_type: LockType::CollectiveWrite(self.collective_cnt),
            },
            Some(inner.am_counters()),
        );
        // am.launch();
        // inner.serialize_update_cnts(1);
        trace!(target: "drop", "end drop GlobalRwDarcCollectiveWriteGuard");
    }
}

impl<T: fmt::Debug> fmt::Debug for GlobalRwDarcCollectiveWriteGuard<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: a collective write guard exists only while the collective write lock is held by all PEs (no reader
        // or other writer anywhere); each PE's guard reaches only that PE's value, and the guard is not Clone, so it
        // is the only access to this PE's value until it drops.
        unsafe { fmt::Debug::fmt(&self.darc.darc.data.get().as_ref(), f) }
    }
}

/// A global read-write `Darc`
///
/// A single global read-write lock is associated with the `GlobalRwDarc`.
/// Whenever the interior object is accessed (on any PE) the global lock is required to be acquired.
/// When a thread acquires a Write lock it is guaranteed to the only thread with access to
/// the interior object across the entire distributed environment. When a thread acquires a Read lock
/// it may be one of many threads across the distributed environment with access, but none of them will have mutable access.
/// NOTE: Grabbing the lock is a distributed operation and can come with a significant performance penalty
/// - Contrast with a `LocalRwDarc`, where each local PE has a local lock.
/// - Contrast with a `Darc`, which also has local ownership but does not
///   allow modification unless the wrapped object itself provides it, e.g.
///   `AtomicUsize` or `Mutex<..>`.
#[derive(serde::Serialize, serde::Deserialize, Debug)]
pub struct GlobalRwDarc<T: 'static> {
    // pub(crate) darc: Darc<RwLock<Box<(T,MyRwLock)>>>,
    #[serde(
        serialize_with = "globalrw_serialize2",
        deserialize_with = "globalrw_from_ndarc2"
    )]
    pub(crate) darc: Darc<DistRwLock<T>>,
}

// SAFETY: access to the item goes through the `DistRwLock`, so the bounds are those of `DistRwLock<T>` (see there):
// sound for `Send`, while `Sync` with only `T: Send` is the BE-DARC1 gap (concurrent readers share `&T`).
unsafe impl<T: Send> Send for GlobalRwDarc<T> {}
// SAFETY: see the `Send` impl above (BE-DARC1).
unsafe impl<T: Send> Sync for GlobalRwDarc<T> {}

impl<T> LamellarEnv for GlobalRwDarc<T> {
    fn my_pe(&self) -> usize {
        self.darc.my_pe()
    }
    fn num_pes(&self) -> usize {
        self.darc.num_pes()
    }
    fn num_threads_per_pe(&self) -> usize {
        self.darc.num_threads_per_pe()
    }
    fn world(&self) -> Arc<LamellarTeam> {
        self.darc.world()
    }
    fn team(&self) -> Arc<LamellarTeam> {
        self.darc.team().team()
    }
}

impl<T> crate::active_messaging::DarcSerde for GlobalRwDarc<T> {
    fn ser(&self, num_pes: usize, darcs: &mut Vec<RemotePtr>) {
        // println!("in global rw darc ser");
        // match cur_pe {
        //     Ok(cur_pe) => {
        self.darc.serialize_update_cnts(num_pes);
        //     }
        //     Err(err) => {
        //         panic!("can only access darcs within team members ({:?})", err);
        //     }
        // }
        darcs.push(RemotePtr::NetworkDarc(self.darc.clone().into()));
    }
    // fn des(&self, cur_pe: Result<usize, IdError>) {
    // match cur_pe {
    //     Ok(_) => {
    //         self.darc.deserialize_update_cnts();
    //     }
    //     Err(err) => {
    //         panic!("can only access darcs within team members ({:?})", err);
    //     }
    // }
    // }
}

impl<T> GlobalRwDarc<T> {
    pub(crate) fn inner(&self) -> &DarcInner<DistRwLock<T>> {
        self.darc.inner()
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Launches an active message to gather a global read lock associated with this GlobalRwDarc returning a handle representing this operation.
    /// The returned handle must either be await'd `.read().await` within an async context
    /// or it must be blocked on `.read().block()` in a non async context to actually acquire the lock
    ///
    /// After awaiting or blocking on the handle, a RAII guard is returned which will drop the read access of the wrlock when dropped
    ///
    /// # One-sided Operation
    /// The calling PE is responsible for creating and transferring the active message which acquires the lock.
    /// Once acquired this specific instance of the read lock will only be held by the calling PE (until it is dropped)
    /// Other PEs may have separately acquired read locks as well.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::darc::prelude::*;
    /// use lamellar::active_messaging::*;
    ///
    /// #[lamellar::AmData(Clone)]
    /// struct GlobalRwDarcReadAm {
    ///     counter: GlobalRwDarc<usize>, //each pe has a local atomicusize
    /// }
    ///
    /// #[lamellar::am]
    /// impl LamellarAm for GlobalRwDarcReadAm {
    ///     async fn exec(self) {
    ///         let counter = self.counter.read().await; // await until we get the read lock
    ///         println!("the current counter value on pe {} = {}",lamellar::current_pe,*counter);
    ///     }
    ///  }
    /// //-------------
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    /// let counter = GlobalRwDarc::new(&world, 0).block().unwrap();
    /// let _ = world.spawn_am_all(GlobalRwDarcReadAm {counter: counter.clone()});
    /// let guard = counter.read().block();
    /// println!("the current counter value on pe {} main thread = {}",my_pe,*guard);
    /// drop(guard); //release the lock
    /// world.wait_all(); // wait for my active message to return
    /// world.barrier(); //at this point all updates will have been performed
    ///
    ///```
    pub fn read(&self) -> GlobalRwDarcReadHandle<T> {
        // println!("async read");
        let inner = self.inner();
        let team = inner.darc_rt_team();
        let remote_rwlock_addr = team.lamellae.comm().remote_addr(
            team.arch.world_pe(0).expect("team rank 0 exists"), // world PE of the lock holder (team rank 0)
            std::ptr::from_ref::<DarcInner<DistRwLock<T>>>(inner).cast::<()>() as usize,
        );
        let am = team.exec_am_pe_tg(
            0,
            LockAm {
                rwlock_addr: remote_rwlock_addr,
                orig_pe: team.team_pe.expect("darcs cant exist on non team members"),
                lock_type: LockType::Read,
            },
            Some(inner.am_counters()),
        );
        GlobalRwDarcReadHandle {
            darc: self.clone(),
            lock_am: am,
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Launches an active message to gather a global write lock associated with this GlobalRwDarc returning a handle representing this operation.
    /// The returned handle must either be await'd `.write().await` within an async context
    /// or it must be blocked on `.write().block()` in a non async context to actually acquire the lock
    ///
    /// After awaiting or blocking on the handle, a RAII guard is returned which will drop the write access of the wrlock when dropped
    ///
    /// # One-sided Operation
    /// The calling PE is responsible for creating and transferring the active message which acquires the lock.
    /// Once acquired the lock will only be held by the calling PE (until it is dropped)
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::darc::prelude::*;
    /// use lamellar::active_messaging::*;
    ///
    /// #[lamellar::AmData(Clone)]
    /// struct GlobalRwDarcWriteAm {
    ///     counter: GlobalRwDarc<usize>, //each pe has a local atomicusize
    /// }
    ///
    /// #[lamellar::am]
    /// impl LamellarAm for GlobalRwDarcWriteAm {
    ///     async fn exec(self) {
    ///         let mut counter = self.counter.write().await; // await until we get the write lock
    ///         *counter += 1; // although we have the global lock, we are still only modifying the data local to this PE
    ///     }
    ///  }
    /// //-------------
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    ///
    /// let counter = GlobalRwDarc::new(&world, 0).block().unwrap();
    /// let _ = world.spawn_am_all(GlobalRwDarcWriteAm {counter: counter.clone()});
    /// let mut guard = counter.write().block();  //block until we get the write lock
    /// *guard += my_pe;
    /// drop(guard); //release the
    /// world.wait_all(); // wait for my active message to return
    /// world.barrier(); //at this point all updates will have been performed
    ///```
    pub fn write(&self) -> GlobalRwDarcWriteHandle<T> {
        // println!("async write");
        let inner = self.inner();
        let team = inner.darc_rt_team();
        let remote_rwlock_addr = team.lamellae.comm().remote_addr(
            team.arch.world_pe(0).expect("team rank 0 exists"), // world PE of the lock holder (team rank 0)
            std::ptr::from_ref::<DarcInner<DistRwLock<T>>>(inner).cast::<()>() as usize,
        );

        let am = team.exec_am_pe_tg(
            0,
            LockAm {
                rwlock_addr: remote_rwlock_addr,
                orig_pe: team.team_pe.expect("darcs cant exist on non team members"),
                lock_type: LockType::Write,
            },
            Some(inner.am_counters()),
        );
        GlobalRwDarcWriteHandle {
            darc: self.clone(),
            lock_am: am,
        }
    }

    #[doc(alias("Collective"))]
    /// Launches an active message to gather a global collective write lock associated with this GlobalRwDarc returning a handle representing this operation.
    /// The returned handle must either be await'd `.collective_write().await` within an async context
    /// or it must be blocked on `.collective_write().block()` in a non async context to actually acquire the lock
    ///
    /// After awaiting or blocking on the handle, a RAII guard is returned which will drop the write access of the wrlock when dropped
    ///
    /// # Collective Operation
    /// All PEs associated with this GlobalRwDarc must enter the lock call otherwise deadlock may occur.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::darc::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    ///
    /// let counter = GlobalRwDarc::new(&world, 0).block().unwrap();
    /// let mut guard = counter.collective_write().block(); // this will block until all PEs have acquired the lock
    /// *guard += my_pe;
    ///```
    pub fn collective_write(&self) -> GlobalRwDarcCollectiveWriteHandle<T> {
        // println!("async write");
        let inner = self.inner();
        let team = inner.darc_rt_team();
        let remote_rwlock_addr = team.lamellae.comm().remote_addr(
            team.arch.world_pe(0).expect("team rank 0 exists"), // world PE of the lock holder (team rank 0)
            std::ptr::from_ref::<DarcInner<DistRwLock<T>>>(inner).cast::<()>() as usize,
        );
        let collective_cnt = inner.item().collective_cnt.fetch_add(1, Ordering::SeqCst);
        let am = team.exec_am_pe_tg(
            0,
            LockAm {
                rwlock_addr: remote_rwlock_addr,
                orig_pe: team.team_pe.expect("darcs cant exist on non team members"),
                lock_type: LockType::CollectiveWrite(collective_cnt),
            },
            Some(inner.am_counters()),
        );
        GlobalRwDarcCollectiveWriteHandle {
            darc: self.clone(),
            collective_cnt,
            lock_am: am,
        }
    }
}

impl<T: Send> GlobalRwDarc<T> {
    #[doc(alias = "Collective")]
    /// Constructs a new `GlobalRwDarc<T>` on the PEs specified by team.
    ///
    /// This is a blocking collective call amongst all PEs in the team, only returning once every PE in the team has completed the call.
    ///
    /// Returns an error if this PE is not a part of team
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `team` to enter the call otherwise deadlock will occur (i.e. team barriers are being called internally)
    ///
    /// # Examples
    ///
    /// ```
    /// use lamellar::darc::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    ///
    /// let five = GlobalRwDarc::new(&world,5).block().expect("PE in world team");
    /// ```
    pub fn new<U: Clone + Into<IntoLamellarTeam>>(team: U, item: T) -> GlobalRwDarcHandle<T> {
        // Ok(GlobalRwDarc {
        //     darc: Darc::try_new_with_drop(
        //         team.clone(),
        //         DistRwLock::new(item, team),
        //         DarcMode::GlobalRw,
        //         Some(GlobalRwDarc::drop),
        //     )?,
        // })
        let team = team.into().team.clone();
        let locked_item = DistRwLock::new(item, team.clone());
        GlobalRwDarcHandle {
            team: team.clone(),
            launched: false,
            creation_future: Box::pin(Darc::async_try_new_with_drop(
                team.clone(),
                locked_item,
                DarcMode::GlobalRw,
                Some(GlobalRwDarc::drop),
            )),
        }
    }
    pub(crate) fn drop(lock: &mut DistRwLock<T>) -> bool {
        lock.dirty_num_locks() == 0
    }

    // pub(crate) fn try_new<U: Clone + Into<IntoLamellarTeam>>(
    //     team: U,
    //     item: T,
    // ) -> Result<GlobalRwDarc<T>, IdError> {
    //     Ok(GlobalRwDarc {
    //         darc: Darc::try_new(
    //             team.clone(),
    //             DistRwLock::new(item, team),
    //             DarcMode::GlobalRw,
    //         )?,
    //     })
    // }

    #[doc(alias = "Collective")]
    /// Converts this GlobalRwDarc into a regular [Darc]
    ///
    /// This returns a handle (which is Future) thats needs to be `awaited` or `blocked` on to perform the operation.
    /// Awaiting/blocking on the handle is a blocking collective call amongst all PEs in the Darc's team, only returning once every PE in the team has completed the call.
    ///
    /// Furthermore, the handle will not return while any additional references outside of the one making this call exist on each PE. It is not possible for the
    /// pointed to object to wrapped by both a Darc and a GlobalRwDarc simultaneously (on any PE).
    ///
    /// A [`WeakDarc`][crate::darc::WeakDarc] to the item taken before (or while) this conversion runs stops upgrading:
    /// its [`upgrade`][crate::darc::WeakDarc::upgrade] returns `None` from then on, since the item now has a different
    /// type, even if it is later converted back.
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `darc` to await/block the handle otherwise deadlock will occur (i.e. team barriers are being called internally)
    ///
    /// # Examples
    /// ```
    /// use lamellar::darc::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    ///
    /// let five = GlobalRwDarc::new(&world,5).block().expect("PE in world team");
    /// let five_as_darc = five.into_darc().block();
    /// ```
    pub fn into_darc(self) -> IntoDarcHandle<T> {
        crate::darc::live_darc_allow_type::<T>(self.darc.inner().uid);
        // let wrapped_inner = WrappedInner {
        //     inner: NonNull::new(self.darc.inner as *mut DarcInner<T>)
        //         .expect("invalid darc pointer"),
        // };
        // let wrapped_lock = WrappedInner {
        //     inner: NonNull::new(self.darc.inner as *mut DarcInner<DistRwLock<T>>)
        //         .expect("invalid darc pointer"),
        // };
        let inner = self.darc.inner.clone();
        let wrapped_lock = DarcCommPtr {
            alloc: CommAlloc {
                inner_alloc: inner.alloc.inner_alloc.clone(),
                // alloc_type: inner.alloc.alloc_type,
            },
            _phantom: PhantomData::<DarcInner<DistRwLock<T>>>,
        };
        let team = self.darc.inner().darc_rt_team();
        IntoDarcHandle {
            darc: self.into(),
            team,
            launched: false,
            outstanding_future: Box::pin(async move {
                while wrapped_lock.item().dirty_num_locks() != 0 {
                    crate::utils::yield_now().await;
                }
                DarcInner::block_on_conversion(inner, DarcMode::Darc).await;
            }),
        }
    }

    #[doc(alias = "Collective")]
    /// Converts this GlobalRwDarc into a [LocalRwDarc][crate::darc::local_rw_darc::LocalRwDarc].
    ///
    /// This returns a handle (which is Future) thats needs to be `awaited` or `blocked` on to perform the operation.
    /// Awaiting/blocking on the handle is a blocking collective call amongst all PEs in the Darc's team, only returning once every PE in the team has completed the call.
    ///
    /// Furthermore, the handle will not return while any additional references outside of the one making this call exist on each PE. It is not possible for the
    /// pointed to object to wrapped by both a Darc and a LocalRwDarc simultaneously (on any PE).
    ///
    /// A [`WeakDarc`][crate::darc::WeakDarc] to the item taken before (or while) this conversion runs stops upgrading:
    /// its [`upgrade`][crate::darc::WeakDarc::upgrade] returns `None` from then on, since the item now has a different
    /// type, even if it is later converted back.
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `darc` to await/block the handle otherwise deadlock will occur (i.e. team barriers are being called internally)
    ///
    /// # Examples
    /// ```
    /// use lamellar::darc::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    ///
    /// let five = GlobalRwDarc::new(&world,5).block().expect("PE in world team");
    /// let five_as_localdarc = world.block_on(async move {five.into_localrw().await});
    /// ```
    pub fn into_localrw(self) -> IntoLocalRwDarcHandle<T> {
        crate::darc::live_darc_allow_type::<Arc<async_lock::RwLock<T>>>(self.darc.inner().uid);
        // let wrapped_inner = WrappedInner {
        //     inner: NonNull::new(self.darc.inner as *mut DarcInner<T>)
        //         .expect("invalid darc pointer"),
        // };
        let inner = self.darc.inner.clone();
        let wrapped_lock = DarcCommPtr {
            alloc: CommAlloc {
                inner_alloc: inner.alloc.inner_alloc.clone(),
                // alloc_type: inner.alloc.alloc_type,
            },
            _phantom: PhantomData::<DarcInner<DistRwLock<T>>>,
        };
        let team = self.darc.inner().darc_rt_team();
        IntoLocalRwDarcHandle {
            darc: self.into(),
            team,
            launched: false,
            outstanding_future: Box::pin(async move {
                while wrapped_lock.item().dirty_num_locks() != 0 {
                    crate::utils::yield_now().await;
                }
                DarcInner::block_on_conversion(inner, DarcMode::LocalRw).await;
            }),
        }
    }
}

impl<T> Clone for GlobalRwDarc<T> {
    fn clone(&self) -> Self {
        // self.inner().local_cnt.fetch_add(1,Ordering::SeqCst);
        GlobalRwDarc {
            darc: self.darc.clone(),
        }
    }
}

// Formatting takes the (global) read lock, as `LocalRwDarc`'s `Display` does, so it cannot race with a
// writer on this or another PE or alias a live write guard. `Sync` is required by the read handle's
// `block`; every `GlobalRwDarc` constructor already requires `T: Send + Sync`.
impl<T: fmt::Display + Sync + Send> fmt::Display for GlobalRwDarc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.read().block();
        fmt::Display::fmt(&*guard, f)
    }
}

// pub fn globalrw_serialize<S, T>(localrw: &GlobalRwDarc<T>, s: S) -> Result<S::Ok, S::Error>
// where
//     S: Serializer,
// {
//     __NetworkDarc::<T>::from(&localrw.darc).serialize(s)
// }

// pub fn globalrw_from_ndarc<'de, D, T>(deserializer: D) -> Result<GlobalRwDarc<T>, D::Error>
// where
//     D: Deserializer<'de>,
// {
//     let ndarc: __NetworkDarc<T> = Deserialize::deserialize(deserializer)?;
//     // println!("gdarc from net darc");
//     let rwdarc = GlobalRwDarc {
//         darc: Darc::from(ndarc),
//     };
//     // println!("lrwdarc from net darc");
//     // rwdarc.print();
//     Ok(rwdarc)
// }

pub(crate) fn globalrw_serialize2<S, T>(
    globalrw: &Darc<DistRwLock<T>>,
    s: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    __NetworkDarc::from(globalrw).serialize(s)
}

pub(crate) fn globalrw_from_ndarc2<'de, D, T>(
    deserializer: D,
) -> Result<Darc<DistRwLock<T>>, D::Error>
where
    D: Deserializer<'de>,
{
    let ndarc: __NetworkDarc = Deserialize::deserialize(deserializer)?;
    // println!("gdarc from net darc");
    // rwdarc.print();
    Darc::from_network_darc(ndarc, true).map_err(serde::de::Error::custom)
}

// impl<T> From<&Darc<DistRwLock<T>>> for __NetworkDarc {
//     fn from(darc: &Darc<DistRwLock<T>>) -> Self {
//         // println!("rwdarc to net darc");
//         // darc.print();
//         let team = &darc.inner().team();
//         let ndarc = __NetworkDarc {
//             inner_addr: darc.inner as *const u8 as usize,
//             backend: team.lamellae.comm().backend(),
//             orig_world_pe: team.world_pe,
//             orig_team_pe: team.team_pe.expect("darcs only valid on team members"),
//         };
//         ndarc
//     }
// }

// impl<T> From<__NetworkDarc> for Darc<DistRwLock<T>> {
//     fn from(ndarc: __NetworkDarc) -> Self {
//         // println!("rwdarc from net darc");

//         if let Some(lamellae) = LAMELLAES.read().get(&ndarc.backend) {
//             let darc = Darc {
//                 inner: lamellae.comm().local_addr(ndarc.orig_world_pe, ndarc.inner_addr)
//                     as *mut DarcInner<DistRwLock<T>>,
//                 src_pe: ndarc.orig_team_pe,
//                 // phantom: PhantomData,
//             };
//             darc
//         } else {
//             panic!("unexepected lamellae backend {:?}", &ndarc.backend);
//         }
//     }
// }
