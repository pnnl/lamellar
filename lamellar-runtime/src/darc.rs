//! Distributed Atomic Reference Counter-- a distributed extension of an [`Arc`] called a [Darc][crate::darc].
//! The atomic reference counter, [`Arc`], is a backbone of safe
//! concurrent programming in Rust, and, in particular, *shared ownership*.
//!
//! The `Darc` provides a similar abstraction within a *distributed* environment.
//! - `Darc`'s have global lifetime tracking and management, meaning that the pointed to objects remain valid and accessible
//!   as long as one reference exists on any PE.
//! - Inner mutability is disallowed by default. If you need to mutate through a Darc use [`Mutex`][std::sync::Mutex], [`RwLock`][std::sync::RwLock], or one of the [`Atomic`][std::sync::atomic]
//!   types. Alternatively, you can also use a [`LocalRwDarc`] or [`GlobalRwDarc`].
//!
//! `Darc`'s are intended to be passed via active messages.
//! - They allow distributed
//!   access to and manipulation of generic Rust objects.  The inner object can exist
//!   on the Rust heap or in a registered memory region.
//! - They are instantiated in registered memory regions.
//! # Examples
//!```
//! use lamellar::active_messaging::prelude::*;
//! use lamellar::darc::prelude::*;
//! use std::sync::atomic::{AtomicUsize, Ordering};
//! use std::sync::Arc;
//!
//!
//! #[lamellar::AmData(Clone)]
//! struct DarcAm {
//!     counter: Darc<AtomicUsize>, //each pe has a local atomicusize
//! }
//!
//! #[lamellar::am]
//! impl LamellarAm for DarcAm {
//!     async fn exec(self) {
//!         self.counter.fetch_add(1, Ordering::SeqCst); //this only updates atomic on the executing pe
//!     }
//!  }
//!
//! fn main(){
//!     let world = LamellarWorldBuilder::new().build();
//!     let my_pe = world.my_pe();
//!     let num_pes = world.num_pes();
//!     let darc_counter = Darc::new(&world, AtomicUsize::new(0)).block().unwrap();
//!     let _ = world.spawn_am_all(DarcAm {counter: darc_counter.clone()});
//!     darc_counter.fetch_add(my_pe, Ordering::SeqCst);
//!     world.wait_all(); // wait for my active message to return
//!     world.barrier(); //at this point all updates will have been performed
//!     assert_eq!(darc_counter.load(Ordering::SeqCst),num_pes+my_pe); //NOTE: the value of darc_counter will be different on each PE
//! }
//!```
#![deny(unsafe_op_in_unsafe_fn)]
use core::marker::PhantomData;
use futures_util::future::join_all;
use serde::{Deserialize, Deserializer};
use std::cmp::PartialEq;
use std::fmt;
use std::hash::Hash;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use tracing::trace;
// use std::time::Instant;

// //use tracing::*;

use crate::{
    IdError, LamellarEnv, LamellarTeam,
    active_messaging::{AMCounters, RemotePtr},
    barrier::Barrier,
    env_var::config,
    lamellae::{
        AllocationType, Backend, CommAlloc, CommAllocAddr, CommAllocRdma, CommInfo, CommMem,
        CommProgress, CommSlice,
    },
    lamellar_team::{IntoLamellarTeam, LamellarTeamRT},
    lamellar_world::LAMELLAES,
    scheduler::LamellarTask,
    warnings::RuntimeWarning,
};

/// prelude for the darc module
pub mod prelude;

pub(crate) mod local_rw_darc;
pub use local_rw_darc::LocalRwDarc;

pub(crate) mod global_rw_darc;
pub use global_rw_darc::GlobalRwDarc;

use self::handle::{DarcHandle, IntoGlobalRwDarcHandle, IntoLocalRwDarcHandle};

pub(crate) mod handle;

static DARC_ID: AtomicUsize = AtomicUsize::new(0);

// next Darc creation sequence number, per team (keyed by team hash); see `DarcInner::uid`
static DARC_UID_SEQ: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashMap<u64, u64>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

// The Darcs that are alive on this PE: uid -> local address of the Darc's allocation.  A Darc handle received from another
// PE is resolved through this map instead of translating the sender's virtual address through the lamellae's allocation
// table: that table can hold a stale entry for an older, already finished Darc that the sender had mapped at the same
// address (Darc teardown is asynchronous and per PE), and an address lookup would return that dead Darc.
static LIVE_DARCS: std::sync::LazyLock<
    parking_lot::RwLock<std::collections::HashMap<(u64, u64), usize>>,
> = std::sync::LazyLock::new(|| parking_lot::RwLock::new(std::collections::HashMap::new()));

#[repr(u64)]
#[derive(PartialEq, Copy, Clone, Debug)]
pub(crate) enum DarcMode {
    Darc,
    LocalRw,
    GlobalRw,
    UnsafeArray,
    ReadOnlyArray,
    GenericAtomicArray,
    NativeAtomicArray,
    NetworkAtomicArray,
    LocalLockArray,
    GlobalLockArray,
    WorldTeam,
    Dropping,
    Dropped,
    RestartDrop,
}

#[lamellar_prof::prof]
impl DarcMode {
    fn drop_am_launched(&self) -> bool {
        matches!(
            self,
            DarcMode::Dropping | DarcMode::Dropped | DarcMode::RestartDrop
        )
    }
}

#[lamellar_prof::prof]
impl Default for DarcMode {
    fn default() -> Self {
        DarcMode::Darc
    }
}

#[lamellar_prof::prof]
/// The `u64` a `DarcMode` is stored as in the Darc's registered memory, where remote PEs write it.
///
/// `DarcMode` is `repr(u64)`, so the stored word *should* always be one of the variants, but it is written by
/// other PEs over the network and read back by this one. Decoding through this checked conversion keeps a torn,
/// stale or corrupt word from being treated as a valid enum value, which would be undefined behaviour if the
/// value were read as `DarcMode` directly (review finding CORE-9). An inherent fn rather than `TryFrom`, which
/// the blanket `impl<T, U: Into<T>> TryFrom<U> for T` reserves while `From<u64>` exists.
impl DarcMode {
    pub(crate) fn from_word(val: u64) -> Result<Self, u64> {
        Ok(match val {
            x if x == DarcMode::Darc as u64 => DarcMode::Darc,
            x if x == DarcMode::LocalRw as u64 => DarcMode::LocalRw,
            x if x == DarcMode::GlobalRw as u64 => DarcMode::GlobalRw,
            x if x == DarcMode::UnsafeArray as u64 => DarcMode::UnsafeArray,
            x if x == DarcMode::ReadOnlyArray as u64 => DarcMode::ReadOnlyArray,
            x if x == DarcMode::GenericAtomicArray as u64 => DarcMode::GenericAtomicArray,
            x if x == DarcMode::NativeAtomicArray as u64 => DarcMode::NativeAtomicArray,
            x if x == DarcMode::NetworkAtomicArray as u64 => DarcMode::NetworkAtomicArray,
            x if x == DarcMode::LocalLockArray as u64 => DarcMode::LocalLockArray,
            x if x == DarcMode::GlobalLockArray as u64 => DarcMode::GlobalLockArray,
            x if x == DarcMode::Dropping as u64 => DarcMode::Dropping,
            x if x == DarcMode::Dropped as u64 => DarcMode::Dropped,
            x if x == DarcMode::RestartDrop as u64 => DarcMode::RestartDrop,
            x if x == DarcMode::WorldTeam as u64 => DarcMode::WorldTeam,
            other => return Err(other),
        })
    }
}

impl From<u64> for DarcMode {
    fn from(val: u64) -> Self {
        DarcMode::from_word(val).unwrap_or_else(|v| panic!("invalid darc mode value {v}"))
    }
}

/// Atomic view of the per-PE `DarcMode` words that other PEs write through the network.
///
/// `CommSlice<DarcMode>::as_slice()[pe]` is a plain read, which the compiler may hoist out of a wait loop;
/// these readers go through `AtomicUsize` instead (`DarcMode` is `repr(u64)`, the same width) and decode with
/// `from_word`, so a wait on a remote PE's mode is a real poll and an unexpected word is reported, not trusted.
trait DarcModeSlice {
    /// This PE's current view of `pe`'s mode. Panics on a word that is not a `DarcMode`.
    fn load_mode(&self, pe: usize) -> DarcMode;
    /// Every PE's mode, for diagnostics. Unknown words are shown as `Err(raw)`.
    fn load_modes(&self) -> Vec<Result<DarcMode, u64>>;
}

impl DarcModeSlice for CommSlice<DarcMode> {
    fn load_mode(&self, pe: usize) -> DarcMode {
        let raw = self.atomic_load_usize(pe, Ordering::SeqCst) as u64;
        DarcMode::from_word(raw).unwrap_or_else(|v| {
            panic!(
                "PE {pe}'s darc mode word is not a DarcMode: {v} (torn or corrupt remote write?)"
            )
        })
    }
    fn load_modes(&self) -> Vec<Result<DarcMode, u64>> {
        (0..self.len())
            .map(|pe| DarcMode::from_word(self.atomic_load_usize(pe, Ordering::SeqCst) as u64))
            .collect()
    }
}

#[lamellar_impl::AmDataRT(Pod, Debug)]
struct FinishedAm {
    cnt: usize,
    src_pe: usize,
    inner_addr: CommAllocAddr, //cant pass the darc itself cause we cant handle generics yet in lamellarAM...
}

#[lamellar_impl::rt_am(Pod)]
impl LamellarAM for FinishedAm {
    async fn exec() {
        trace!(target: "drop", "in finished! {:?}", self);
        // SAFETY: `as_ptr` only casts the address; the use of the pointer is justified below.
        let ptr: *const DarcInner<()> = unsafe { self.inner_addr.as_ptr() };
        // SAFETY: `inner_addr` is the address of this Darc's live allocation, which starts with a DarcInner header; only type-independent fields are read.
        let inner: &DarcInner<()> = unsafe { &*ptr }; //we dont actually care about the "type" we wrap here, we just need access to the meta data for the darc
        inner.dist_cnt.fetch_sub(self.cnt, Ordering::SeqCst);
    }
}

#[doc(hidden)]
#[repr(C)]
pub struct DarcInner<T> {
    // `team` MUST stay the first field: `get_team_and_world` (active_messaging.rs) reads it from offset 0 of a team
    // Darc's allocation.
    team: *const DarcInner<LamellarTeamRT>,
    // Identity of this Darc, the same on every PE of its team: (team hash, creation sequence number within the team).
    // Received Darc handles are resolved by it through `LIVE_DARCS`.
    uid: (u64, u64),
    item: *const T,
    id: usize,
    my_pe: usize,           // with respect to LamellarArch used to create this object
    num_pes: usize,         // with respect to LamellarArch used to create this object
    local_cnt: AtomicUsize, // cnt of times weve cloned for local access
    total_local_cnt: AtomicUsize,
    weak_local_cnt: AtomicUsize, // cnt of times weve cloned for local access with a weak reference
    dist_cnt: AtomicUsize,       // cnt of times weve cloned (serialized) for distributed access
    total_dist_cnt: AtomicUsize,
    ref_cnt_slice: CommSlice<usize>, // array of cnts for accesses from remote pes
    total_ref_cnt_slice: CommSlice<usize>,
    mode_slice: CommSlice<DarcMode>,
    mode_ref_cnt_slice: CommSlice<usize>,
    mode_barrier_slice: CommSlice<usize>,
    barrier: *mut Barrier,
    am_counters: *const AMCounters,
    drop: Option<fn(&mut T) -> bool>,
    valid: AtomicBool,
}
unsafe impl<T> Send for DarcInner<T> {} //we cant create DarcInners without going through the Darc interface which enforces  Sync+Send
unsafe impl<T> Sync for DarcInner<T> {} //we cant create DarcInners without going through the Darc interface which enforces  Sync+Send

/// Distributed atomic reference counter
///
/// The atomic reference counter, [`Arc`], is a backbone of safe
/// concurrent programming in Rust, and, in particular, *shared ownership*.
///
/// The `Darc` provides a similar abstraction within a *distributed* environment.
/// - `Darc`'s have global lifetime, meaning that the pointed to objects remain valid and accessible
///   as long as one reference exists on any PE.
/// - Inner mutability is disallowed by default. If you need to mutate through a Darc use [`Mutex`][std::sync::Mutex], [`RwLock`][std::sync::RwLock], or one of the [`Atomic`][std::sync::atomic]
///   types. Alternatively you can also use a [`LocalRwDarc`] or [`GlobalRwDarc`].
///
/// `Darc`'s are intended to be passed via active messages.
/// - They allow distributed
///   access to and manipulation of generic Rust objects.  The inner object can exist
///   on the Rust heap or in a registered memory region.
/// - They are instantiated in registered memory regions.
///
/// # Examples
///```
/// use lamellar::active_messaging::prelude::*;
/// use lamellar::darc::prelude::*;
/// use std::sync::atomic::{AtomicUsize, Ordering};
/// use std::sync::Arc;
///
/// #[lamellar::AmData(Clone)]
/// struct DarcExampleAm {
///     counter: Darc<AtomicUsize>, //each pe has a local atomicusize
/// }
///
/// #[lamellar::am]
/// impl LamellarAm for DarcExampleAm {
///     async fn exec(self) {
///         self.counter.fetch_add(1, Ordering::SeqCst); //this only updates atomic on the executing pe
///     }
///  }
///
/// fn main(){
///     let world = LamellarWorldBuilder::new().build();
///     let my_pe = world.my_pe();
///     let num_pes = world.num_pes();
///     let darc_counter = Darc::new(&world, AtomicUsize::new(0)).block().unwrap();
///     let _ = world.spawn_am_all(DarcExampleAm {counter: darc_counter.clone()});
///     darc_counter.fetch_add(my_pe, Ordering::SeqCst);
///     world.wait_all(); // wait for my active message to return
///     world.barrier(); //at this point all updates will have been performed
///     assert_eq!(darc_counter.load(Ordering::SeqCst),num_pes+my_pe); //NOTE: the value of darc_counter will be different on each PE
/// }
///```

pub struct Darc<T: 'static> {
    // inner: *mut DarcInner<T>,
    inner: DarcCommPtr<T>,
    src_pe: usize,
    id: usize,
}
// SAFETY: the same bounds as `Arc<T>`: a Darc hands out only `&T` (shared between threads, so `T: Sync`) and its
// last drop may run `T`'s destructor on any thread (so `T: Send`); all reference counts it touches are atomic.
unsafe impl<T: Sync + Send> Send for Darc<T> {}
// SAFETY: see the `Send` impl above.
unsafe impl<T: Sync + Send> Sync for Darc<T> {}

#[lamellar_prof::prof]
impl<T> LamellarEnv for Darc<T> {
    fn my_pe(&self) -> usize {
        self.inner().my_pe
    }
    fn num_pes(&self) -> usize {
        self.inner().num_pes
    }
    fn num_threads_per_pe(&self) -> usize {
        self.inner().darc_rt_team().rt_num_threads_per_pe()
    }
    fn world(&self) -> Arc<LamellarTeam> {
        self.inner().darc_rt_team().user_world()
    }
    fn team(&self) -> Arc<LamellarTeam> {
        self.inner().darc_rt_team().user_team()
    }
}

#[lamellar_prof::prof]
impl<T: 'static> serde::Serialize for Darc<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        __NetworkDarc::from(self).serialize(serializer)
    }
}

#[lamellar_prof::prof]
impl<'de, T: 'static> Deserialize<'de> for Darc<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let ndarc: __NetworkDarc = Deserialize::deserialize(deserializer)?;
        Ok(ndarc.into())
    }
}

/// `WeakDarc` is a version of Darc that holds a non-owning reference to the managed object.
/// (similar to [`Weak`](std::sync::Weak)).
/// The managed object can be accessed by calling [`upgrade`](WeakDarc::upgrade), which returns an `Option<Darc<T>>`
///
/// A `WeakDarc` does not count toward ownership, thus it will not prevent the value stored in the allocation from being dropped,
/// and it makes no guarantees itself about the value still being present, and thus can return `None` from `upgrade()`.
/// Note that a `WeakDarc` does prevent the allocation itself from being deallocated.
///
/// The typical way to obtain a `WeakDarc` is to call [`Darc::downgrade`](Darc::downgrade).
///
/// # Examples
///```
/// use lamellar::active_messaging::prelude::*;
/// use lamellar::darc::prelude::*;
/// use std::sync::atomic::{AtomicUsize, Ordering};
/// use std::sync::Arc;
///
/// #[lamellar::AmData(Clone)]
/// struct WeakDarcAm {
///     counter: Darc<AtomicUsize>, //each pe has a local atomicusize
/// }
///
/// #[lamellar::am]
/// impl LamellarAm for WeakDarcAm {
///     async fn exec(self) {
///         self.counter.fetch_add(1, Ordering::SeqCst); //this only updates atomic on the executing pe
///     }
///  }
///
/// fn main(){
///     let world = LamellarWorldBuilder::new().build();
///     let my_pe = world.my_pe();
///     let num_pes = world.num_pes();
///     let darc_counter = Darc::new(&world, AtomicUsize::new(0)).block().unwrap();
///     let weak = Darc::downgrade(&darc_counter);
///     match weak.upgrade(){
///         Some(counter) => {
///             counter.fetch_add(my_pe, Ordering::SeqCst);
///         }
///         None => {
///             println!("counter is gone");
///         }   
///     }
/// }
///```
///
#[derive(Debug)]
pub struct WeakDarc<T: 'static> {
    inner: DarcCommPtr<T>,
    src_pe: usize,
}
unsafe impl<T: Send> Send for WeakDarc<T> {}
unsafe impl<T: Sync> Sync for WeakDarc<T> {}

#[lamellar_prof::prof]
impl<T> WeakDarc<T> {
    /// Attempts to upgrade the `WeakDarc` to a [Darc], if the inner value has not been dropped.
    ///
    /// Returns `None` if the value has been dropped.
    ///
    /// # Examples
    ///```
    /// use lamellar::darc::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let darc = Darc::new(&world, 42).block().expect("PE in world team");
    /// let weak = Darc::downgrade(&darc);
    /// let upgraded = weak.upgrade();
    /// assert!(upgraded.is_some());
    ///```
    pub fn upgrade(&self) -> Option<Darc<T>> {
        let inner = &*self.inner;
        inner.local_cnt.fetch_add(1, Ordering::SeqCst);
        let id = inner.total_local_cnt.fetch_add(1, Ordering::SeqCst);
        if inner.valid.load(Ordering::SeqCst) {
            Some(Darc {
                inner: self.inner.clone(),
                src_pe: self.src_pe,
                id,
            })
        } else {
            let cnt = inner.local_cnt.fetch_sub(1, Ordering::SeqCst);
            if cnt == 0 {
                panic!("darc dropped too many times");
            }
            None
        }
    }
}

#[lamellar_prof::prof]
impl<T> Drop for WeakDarc<T> {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop WeakDarc");
        let inner = &*self.inner;
        // println!("dropping weak darc\n {:?}", inner);
        inner.weak_local_cnt.fetch_sub(1, Ordering::SeqCst);
        trace!(target: "drop", "end drop WeakDarc");
    }
}

#[lamellar_prof::prof]
impl<T> Clone for WeakDarc<T> {
    fn clone(&self) -> Self {
        let inner = &*self.inner;
        inner.weak_local_cnt.fetch_add(1, Ordering::SeqCst);
        WeakDarc {
            inner: self.inner.clone(),
            src_pe: self.src_pe,
        }
    }
}

#[lamellar_prof::prof]
impl<T> crate::active_messaging::DarcSerde for Darc<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn ser(&self, num_pes: usize, darcs: &mut Vec<RemotePtr>) {
        trace!(target:"darc_clone", "darc ser {:?} ", self.inner());
        // println!("darc ser");
        self.serialize_update_cnts(num_pes);
        trace!(target:"darc_clone", "darc ser {:?} ", self.inner());
        darcs.push(RemotePtr::NetworkDarc(self.clone().into()));
        // self.print();
    }
}

#[lamellar_prof::prof]
impl<T: 'static> DarcInner<T> {
    pub(crate) fn darc_rt_team(&self) -> Darc<LamellarTeamRT> {
        // SAFETY: `self.team` points to the team's live DarcInner for as long as this DarcInner exists.
        unsafe { Darc::cloned_team_from_raw(self.team) }
    }
    pub(crate) fn rt_team(&self) -> &LamellarTeamRT {
        // if self.team.addr() == self.item.addr() {
        //     unsafe { &*self.team as }
        // } else {
        // SAFETY: `self.team` points to the team's live DarcInner for as long as this DarcInner exists.
        unsafe { &*self.team }.item()
        // }
    }

    fn am_counters(&self) -> Arc<AMCounters> {
        // SAFETY: `self.am_counters` came from `Arc::into_raw` and the DarcInner owns one strong count, so the Arc is live.
        unsafe { Arc::increment_strong_count(self.am_counters) };
        // SAFETY: takes ownership of the strong count added just above; the DarcInner's own count is untouched.
        unsafe { Arc::from_raw(self.am_counters) }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn inc_pe_ref_count(&self, pe: usize, amt: usize) -> usize {
        trace!("inc_pe_ref_count pe: {} amt: {} {:?}", pe, amt, self);
        let team_pe = pe;
        // SAFETY: `index_addr` bounds-checks `team_pe` and yields the address of the usize slot inside the Darc's registered allocation, which is aligned and live; the pointer comes from the allocation's address, not from a reference, so it may be written through, and the slot is only accessed atomically.
        let tot_ref_cnt = {
            // SAFETY: `as_mut_ptr` only casts the slot address; the use of the pointer is justified below.
            let p = unsafe {
                self.total_ref_cnt_slice
                    .index_addr(team_pe)
                    .as_mut_ptr::<usize>()
            };
            // SAFETY: see the comment above this block.
            unsafe { AtomicUsize::from_ptr(p) }
        };
        tot_ref_cnt.fetch_add(amt, Ordering::SeqCst);
        // SAFETY: `index_addr` bounds-checks `team_pe` and yields the address of the usize slot inside the Darc's registered allocation, which is aligned and live; the pointer comes from the allocation's address, not from a reference, so it may be written through, and the slot is only accessed atomically.
        let ref_cnt = {
            // SAFETY: `as_mut_ptr` only casts the slot address; the use of the pointer is justified below.
            let p = unsafe { self.ref_cnt_slice.index_addr(team_pe).as_mut_ptr::<usize>() };
            // SAFETY: see the comment above this block.
            unsafe { AtomicUsize::from_ptr(p) }
        };
        ref_cnt.fetch_add(amt, Ordering::SeqCst)
    }

    fn set_dropping(&self) -> DarcMode {
        // SAFETY: `index_addr` bounds-checks `my_pe` and yields the address of this PE's mode slot inside the Darc's registered allocation, which is aligned and live; `DarcMode` is `repr(u64)`, so the slot is a `u64`; the pointer comes from the allocation's address, not from a reference, so it may be written through, and the slot is only accessed atomically.
        let mode = {
            // SAFETY: `as_mut_ptr` only casts the slot address; the use of the pointer is justified below.
            let p = unsafe { self.mode_slice.index_addr(self.my_pe).as_mut_ptr::<u64>() };
            // SAFETY: see the comment above this block.
            unsafe { AtomicU64::from_ptr(p) }
        };
        mode.swap(DarcMode::Dropping as u64, Ordering::SeqCst)
            .into()
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn send_finished(&self) -> Vec<LamellarTask<()>> {
        trace!(
            "[{:?}] in send_finished {:?}",
            std::thread::current().id(),
            self
        );
        // SAFETY: the slice is within the Darc's registered allocation and sized in whole AtomicUsize elements.
        let ref_cnts = unsafe {
            self.ref_cnt_slice
                .as_casted_slice::<AtomicUsize>()
                .expect("invalid ref cnt slice")
        };
        let team = self.darc_rt_team();
        let mut reqs = vec![];
        for pe in 0..ref_cnts.len() {
            let cnt = ref_cnts[pe].swap(0, Ordering::SeqCst);

            if cnt > 0 {
                let my_addr = &raw const *self as usize;
                let pe_addr = team.lamellae.comm().remote_addr(
                    team.arch.world_pe(pe).expect("invalid team member"),
                    my_addr,
                );
                trace!(
                    "[{:?}] sending finished to {:?} {:?} team {:?} {:x}",
                    std::thread::current().id(),
                    pe,
                    cnt,
                    team.team_hash,
                    my_addr
                );
                reqs.push(
                    team.spawn_am_pe_tg(
                        pe,
                        FinishedAm {
                            cnt,
                            src_pe: pe,
                            inner_addr: pe_addr,
                        },
                        Some(self.am_counters()),
                    )
                    .spawn(),
                );
            } else {
                trace!(
                    "[{:?}] no finished to send to {:?} {:?} team {:?} {:x}",
                    std::thread::current().id(),
                    pe,
                    cnt,
                    team.team_hash,
                    &raw const *self as usize
                );
            }
        }
        reqs
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    async fn wait_on_state(
        // inner: WrappedInner<T>,
        inner: DarcCommPtr<T>,
        state: DarcMode,
        extra_cnt: usize,
        reset: bool,
    ) -> bool {
        let team = inner.rt_team();
        let rdma = team.lamellae.comm();
        rdma.thread_flush();
        // Each PE's mode word is written by that PE over the network; poll it atomically (CORE-9 / H-15), never
        // through a plain reference that the compiler may read once and hoist out of the loop.
        for pe in 0..inner.mode_slice.len() {
            let mut timer = std::time::Instant::now();
            while inner.mode_slice.load_mode(pe) != state {
                if inner.local_cnt.load(Ordering::SeqCst) == 1 + extra_cnt {
                    join_all(inner.send_finished()).await;
                }
                if !reset && timer.elapsed().as_secs_f64() > config().deadlock_warning_timeout {
                    println!(
                        "[{:?}][{:?}][WARNING] -- Potential deadlock detected.\n\
                        The runtime is currently waiting for all remaining references to this distributed object to be dropped.\n\
                        The object is likely a {:?} with {:?} remaining local references and {:?} remaining remote references, ref cnts by pe {:?}\n\
                        An example where this can occur can be found at https://docs.rs/lamellar/latest/lamellar/array/struct.ReadOnlyArray.html#method.into_local_lock\n\
                        The deadlock timeout can be set via the LAMELLAR_DEADLOCK_WARNING_TIMEOUT environment variable, the current timeout is {} seconds\n\
                        To view backtrace set RUST_LIB_BACKTRACE=1\n\
                        {}",
                        inner.my_pe,
                        std::thread::current().id(),
                        inner.mode_slice.load_modes(),
                        inner.local_cnt.load(Ordering::SeqCst),
                        inner.dist_cnt.load(Ordering::SeqCst),
                        inner.ref_cnt_slice,
                        config().deadlock_warning_timeout,
                        std::backtrace::Backtrace::capture()
                    );
                    timer = std::time::Instant::now();
                }
                if reset && timer.elapsed().as_secs_f64() > config().deadlock_warning_timeout / 2.0
                {
                    println!(
                        "[{:?}][{:?}][WARNING] -- Sending RestartDrop.\n\
                        The runtime is currently waiting for all remaining references to this distributed object to be dropped. The object is likely a {:?}\n\
                         with {:?} remaining local references and {:?} remaining remote references, ref cnts by pe {:?}\n\
                        To view backtrace set RUST_LIB_BACKTRACE=1\n\
                        {}",
                        inner.my_pe,
                        std::thread::current().id(),
                        inner.mode_slice.load_modes(),
                        inner.local_cnt.load(Ordering::SeqCst),
                        inner.dist_cnt.load(Ordering::SeqCst),
                        inner.ref_cnt_slice,
                        std::backtrace::Backtrace::capture()
                    );
                    return false;
                }
                if reset
                    && inner
                        .mode_slice
                        .load_modes()
                        .contains(&Ok(DarcMode::RestartDrop))
                {
                    return false;
                }
                rdma.thread_flush();
                crate::utils::yield_now().await;
            }
        }
        true
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    async fn broadcast_state(
        // mut inner: WrappedInner<T>,
        inner: DarcCommPtr<T>,
        team: Darc<LamellarTeamRT>,
        state: DarcMode,
    ) {
        let rdma = team.lamellae.comm();
        let my_pe = inner.my_pe;
        trace!(
            "broadcast state {:?} {:?} {:?}",
            state,
            inner.mode_slice.as_ptr(),
            inner.mode_slice.index_addr(my_pe)
        );
        for pe in team.arch.team_iter() {
            trace!("putting state {:?} to pe {}", state, pe);
            inner.mode_slice.put_unmanaged(state, pe, my_pe);
        }
        rdma.thread_wait(); //just need to wait for puts initiaited on this thread to complete
        trace!("broadcasted state {:?}", state);
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    async fn block_on_outstanding(mut inner: DarcCommPtr<T>, state: DarcMode, extra_cnt: usize) {
        trace!(
            "[{:?}] entering block_on_outstanding {:?} {:?}",
            std::thread::current().id(),
            inner.as_ptr(),
            inner.mode_slice.as_ptr(),
        );
        let team = inner.darc_rt_team();
        let orig_state = inner.mode_slice.load_mode(inner.my_pe);

        inner.await_all().await;

        // the field: `team.num_pes()` on a `Darc<LamellarTeamRT>` is `Darc`'s own, the PE count of the team it was created over
        if team.num_pes == 1 {
            trace!(
                "[{:?}] single pe block_on_outstanding {:?} {:?}",
                std::thread::current().id(),
                inner.as_ptr(),
                inner.mode_slice.as_ptr(),
            );
            while inner.local_cnt.load(Ordering::SeqCst) > 1 + extra_cnt {
                crate::utils::yield_now().await;
            }
            // SAFETY: `index_addr` bounds-checks `my_pe` and yields the address of this PE's mode slot inside the Darc's registered allocation, which is aligned and live; `DarcMode` is `repr(u64)`, so the slot is a `u64`; the pointer comes from the allocation's address, not from a reference, and the slot is only accessed atomically.
            {
                // SAFETY: `as_mut_ptr` only casts the slot address; the use of the pointer is justified below.
                let p = unsafe { inner.mode_slice.index_addr(inner.my_pe).as_mut_ptr::<u64>() };
                // SAFETY: see the comment above this block.
                unsafe { AtomicU64::from_ptr(p) }.store(state as u64, Ordering::SeqCst);
            }
        } else {
            trace!(
                "[{:?}] multi pe block_on_outstanding {:?} {:?}",
                std::thread::current().id(),
                inner.as_ptr(),
                inner.mode_slice.as_ptr(),
            );
            let mut outstanding_refs = true;

            let mut prev_ref_cnts = vec![0usize; inner.num_pes];
            let mut barrier_id = 1usize;

            trace!(
                "[{:?}] starting block_on_outstanding loop initial barrier_id: {:?} {:?} {:?} {:?}",
                std::thread::current().id(),
                barrier_id,
                inner.as_ref(),
                inner.local_cnt.load(Ordering::SeqCst),
                extra_cnt
            );

            while inner.local_cnt.load(Ordering::SeqCst) > 1 + extra_cnt {
                crate::utils::yield_now().await;
            }
            trace!(
                "[{:?}] finished waiting for local cnt to meet threshold: {:?} {:?} {:?} {:?}",
                std::thread::current().id(),
                barrier_id,
                inner.as_ref(),
                inner.local_cnt.load(Ordering::SeqCst),
                extra_cnt + 1
            );
            join_all(inner.send_finished()).await;

            trace!(
                "[{:?}] entering initial block_on barrier() {:?}",
                std::thread::current().id(),
                inner.as_ref()
            );
            if !Self::wait_on_state(inner.clone(), orig_state, extra_cnt, false).await {
                panic!("deadlock waiting for original state");
            }
            // SAFETY: `inner.barrier` points to a live barrier created at Darc construction and kept until the Darc is freed.
            let barrier_fut = unsafe { inner.barrier.as_ref().unwrap().async_barrier() };
            barrier_fut.await;
            trace!(
                "[{:?}] leaving initial block_on barrier() {:?}",
                std::thread::current().id(),
                inner.as_ref()
            );

            while outstanding_refs {
                if inner
                    .mode_slice
                    .load_modes()
                    .contains(&Ok(DarcMode::RestartDrop))
                {
                    Self::broadcast_state(inner.clone(), team.clone(), DarcMode::RestartDrop).await;
                    if !(Self::wait_on_state(
                        inner.clone(),
                        DarcMode::RestartDrop,
                        extra_cnt,
                        false,
                    )
                    .await)
                    {
                        panic!("deadlock");
                    }
                    Self::broadcast_state(inner.clone(), team.clone(), orig_state).await;
                    Box::pin(DarcInner::block_on_outstanding(
                        inner.clone(),
                        state,
                        extra_cnt,
                    ))
                    .await;
                    return;
                }
                trace!(
                    "[{:?}] starting block_on loop iteration barrier_id: {:?} {:?}",
                    std::thread::current().id(),
                    barrier_id,
                    inner.as_ref()
                );
                outstanding_refs = false;
                // these hopefully all get set to non zero later otherwise we still need to wait
                for id in inner.mode_barrier_slice.iter_mut() {
                    *id = 0;
                }
                let old_barrier_id = barrier_id; //we potentially will set barrier_id to 0 but want to maintiain the previously highest value
                while inner.local_cnt.load(Ordering::SeqCst) > 1 + extra_cnt {
                    crate::utils::yield_now().await;
                }
                join_all(inner.send_finished()).await;
                // SAFETY: `inner.barrier` points to a live barrier created at Darc construction and kept until the Darc is freed.
                let barrier_fut = unsafe { inner.barrier.as_ref().unwrap().async_barrier() };
                barrier_fut.await;
                trace!(
                    "[{:?}]  finished initial barrier {:?}",
                    std::thread::current().id(),
                    inner.as_ref()
                );

                let old_ref_cnts = inner.total_ref_cnt_slice.to_vec();
                let old_local_cnt = inner.total_local_cnt.load(Ordering::SeqCst);
                let old_dist_cnt = inner.total_dist_cnt.load(Ordering::SeqCst);

                let rdma = team.lamellae.comm();
                for pe in 0..inner.num_pes {
                    if prev_ref_cnts[pe] != old_ref_cnts[pe] {
                        let send_pe = team.arch.single_iter(pe).next().unwrap();
                        trace!(
                            "[{:?}] putting ref cnt {:?} to pe {:?} at offset {:?} {:?}",
                            std::thread::current().id(),
                            old_ref_cnts[pe],
                            send_pe,
                            inner.my_pe,
                            inner.as_ref()
                        );
                        inner.mode_ref_cnt_slice.put_unmanaged(
                            old_ref_cnts[pe],
                            send_pe,
                            inner.my_pe,
                        );
                        outstanding_refs = true;
                        barrier_id = 0;
                    }
                }
                rdma.thread_wait(); //just need to wait for puts initiaited on this thread to complete
                trace!(
                    "[{:?}]  finished putting ref cnts {:?}",
                    std::thread::current().id(),
                    inner.as_ref()
                );
                rdma.thread_flush();
                // SAFETY: `inner.barrier` points to a live barrier created at Darc construction and kept until the Darc is freed.
                let barrier_fut = unsafe { inner.barrier.as_ref().unwrap().async_barrier() };
                barrier_fut.await;
                trace!(
                    "[{:?}]  finished barrier after putting ref cnts {:?}",
                    std::thread::current().id(),
                    inner.as_ref()
                );
                outstanding_refs |= old_local_cnt != inner.total_local_cnt.load(Ordering::SeqCst);
                outstanding_refs |= old_dist_cnt != inner.total_dist_cnt.load(Ordering::SeqCst);

                let mut barrier_sum = 0;
                for pe in 0..inner.num_pes {
                    outstanding_refs |= old_ref_cnts[pe] != inner.total_ref_cnt_slice[pe];
                    barrier_sum += inner.mode_ref_cnt_slice[pe];
                }
                outstanding_refs |= barrier_sum != old_dist_cnt;

                if outstanding_refs {
                    barrier_id = 0;
                }
                rdma.thread_flush();
                // SAFETY: `inner.barrier` points to a live barrier created at Darc construction and kept until the Darc is freed.
                let barrier_fut = unsafe { inner.barrier.as_ref().unwrap().async_barrier() };
                barrier_fut.await;
                trace!(
                    "[{:?}]  finished barrier after checking ref cnts {:?}",
                    std::thread::current().id(),
                    inner.as_ref()
                );

                for pe in 0..inner.num_pes {
                    let send_pe = team.arch.single_iter(pe).next().unwrap();
                    trace!(
                        "[{:?}] putting barrier_id {:?} to pe {:?} at offset {:?} {:?}",
                        std::thread::current().id(),
                        barrier_id,
                        send_pe,
                        inner.my_pe,
                        inner.as_ref()
                    );
                    inner
                        .mode_barrier_slice
                        .put_unmanaged(barrier_id, send_pe, inner.my_pe);
                }
                rdma.thread_wait(); // just need to wait for puts initiaited on this thread to complete
                trace!(
                    "[{:?}]  after putting mode_barrier_slice{:?}",
                    std::thread::current().id(),
                    inner.as_ref()
                );
                //maybe we need to change the above to a get?
                rdma.thread_flush();

                // SAFETY: `inner.barrier` points to a live barrier created at Darc construction and kept until the Darc is freed.
                let barrier_fut = unsafe { inner.barrier.as_ref().unwrap().async_barrier() };
                barrier_fut.await;
                trace!(
                    "[{:?}]  after barrier after putting mode_barrier_slice{:?}",
                    std::thread::current().id(),
                    inner.as_ref()
                );

                for id in inner.mode_barrier_slice.iter_mut() {
                    outstanding_refs |= *id == 0;
                }

                barrier_id = old_barrier_id + 1;
                prev_ref_cnts = old_ref_cnts;
                // SAFETY: `inner.barrier` points to a live barrier created at Darc construction and kept until the Darc is freed.
                let barrier_fut = unsafe { inner.barrier.as_ref().unwrap().async_barrier() };
                barrier_fut.await;
                trace!(
                    "[{:?}]  end of block_on loop iteration barrier_id: {:?} outstanding_refs: {:?} {:?}",
                    std::thread::current().id(),
                    barrier_id,
                    outstanding_refs,
                    inner.as_ref()
                );
            }
            trace!(
                "[{:?}]  all outstanding refs are resolved {:?}",
                std::thread::current().id(),
                inner.as_ref(),
            );
            Self::broadcast_state(inner.clone(), team.clone(), state).await;
            // SAFETY: `inner.barrier` points to a live barrier created at Darc construction and kept until the Darc is freed.
            let barrier_fut = unsafe { inner.barrier.as_ref().unwrap().async_barrier() };
            barrier_fut.await;
            trace!(
                "[{:?}]  after barrier after putting dropped{:?}",
                std::thread::current().id(),
                inner.mode_slice.load_modes()
            );
            if !Self::wait_on_state(inner.clone(), state, extra_cnt, true).await {
                Self::broadcast_state(inner.clone(), team.clone(), DarcMode::RestartDrop).await;
                if !(Self::wait_on_state(inner.clone(), DarcMode::RestartDrop, extra_cnt, false)
                    .await)
                {
                    panic!("deadlock");
                }
                Self::broadcast_state(inner.clone(), team.clone(), orig_state).await;
                Box::pin(DarcInner::block_on_outstanding(
                    inner.clone(),
                    state,
                    extra_cnt,
                ))
                .await;
                return;
            }

            // SAFETY: `inner.barrier` points to a live barrier created at Darc construction and kept until the Darc is freed.
            let barrier_fut = unsafe { inner.barrier.as_ref().unwrap().async_barrier() };
            barrier_fut.await;
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) async fn await_all(&self) {
        self.rt_team().lamellae.comm().wait_all(); //want to wait on ops from all threads
        let mut temp_now = Instant::now();
        let am_counters = self.am_counters();
        let mut orig_reqs = am_counters.send_req_cnt.load(Ordering::SeqCst);
        let mut orig_launched = am_counters.launched_req_cnt.load(Ordering::SeqCst);
        let mut done = false;
        while !done {
            while self.rt_team().panic.load(Ordering::SeqCst) == 0
                && ((am_counters.outstanding_reqs.load(Ordering::SeqCst) > 0)
                    || orig_reqs != am_counters.send_req_cnt.load(Ordering::SeqCst)
                    || orig_launched != am_counters.launched_req_cnt.load(Ordering::SeqCst))
            {
                orig_reqs = am_counters.send_req_cnt.load(Ordering::SeqCst);
                orig_launched = am_counters.launched_req_cnt.load(Ordering::SeqCst);
                crate::utils::yield_now().await;
                if temp_now.elapsed().as_secs_f64() > config().deadlock_warning_timeout {
                    println!(
                        "in darc await_all mype: {:?} cnt: {:?} {:?}",
                        self.rt_team().world_pe,
                        am_counters.send_req_cnt.load(Ordering::SeqCst),
                        am_counters.outstanding_reqs.load(Ordering::SeqCst),
                    );
                    temp_now = Instant::now();
                }
            }
            if am_counters.send_req_cnt.load(Ordering::SeqCst)
                != am_counters.launched_req_cnt.load(Ordering::SeqCst)
            {
                if am_counters.outstanding_reqs.load(Ordering::SeqCst) > 0
                    || orig_reqs != am_counters.send_req_cnt.load(Ordering::SeqCst)
                    || orig_launched != am_counters.launched_req_cnt.load(Ordering::SeqCst)
                {
                    continue;
                }
                println!(
                    "in darc await_all mype: {:?} cnt: {:?} {:?} {:?}",
                    self.rt_team().world_pe,
                    am_counters.send_req_cnt.load(Ordering::SeqCst),
                    am_counters.outstanding_reqs.load(Ordering::SeqCst),
                    am_counters.launched_req_cnt.load(Ordering::SeqCst)
                );
                RuntimeWarning::UnspawnedTask(
                    "`await_all` before all tasks/active messages have been spawned",
                )
                .print();
            }
            done = true;
        }
    }
}

impl<T: 'static> DarcInner<T> {
    fn item(&self) -> &T {
        // SAFETY: `self.item` is a valid pointer to the wrapped item while the DarcInner is alive.
        unsafe { &(*self.item) }
    }
}

impl<T: 'static> fmt::Debug for DarcInner<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:}/{:?}] ", self.my_pe, self.num_pes)?;
        write!(f, "id: {} ", self.id)?;
        write!(f, "lc: {:?} ", self.local_cnt.load(Ordering::SeqCst))?;
        write!(f, "dc: {:?} ", self.dist_cnt.load(Ordering::SeqCst))?;
        write!(f, "wc: {:?} ", self.weak_local_cnt.load(Ordering::SeqCst))?;
        write!(f, "ref_cnt: {:?} ", self.ref_cnt_slice.as_slice())?;
        write!(
            f,
            "am_cnt ({:?},{:?}) ",
            self.am_counters().outstanding_reqs.load(Ordering::Relaxed),
            self.am_counters().send_req_cnt.load(Ordering::Relaxed)
        )?;
        write!(f, "mode {:?} ", self.mode_slice.load_modes())?;
        write!(f, "item addr: {:x} ", self.item as usize)?;
        write!(f, "my addr: {:x} ", std::ptr::from_ref(self) as usize)?;
        Ok(())
    }
}

enum TeamAndItem<T> {
    Team(LamellarTeamRT),
    NonTeam(Darc<LamellarTeamRT>, T),
}

#[lamellar_prof::prof]
impl<T> TeamAndItem<T> {
    fn team(&self) -> &LamellarTeamRT {
        match self {
            TeamAndItem::Team(team_rt) => team_rt,
            TeamAndItem::NonTeam(team_darc, _) => &team_darc,
        }
    }

    fn into_raw(self) -> (*const DarcInner<LamellarTeamRT>, *const T) {
        match self {
            TeamAndItem::Team(team_rt) => {
                let ptr = Box::into_raw(Box::new(team_rt));
                (
                    ptr.cast::<DarcInner<LamellarTeamRT>>().cast_const(),
                    ptr.cast::<T>().cast_const(),
                )
            }
            TeamAndItem::NonTeam(team_darc, item) => (
                Darc::into_raw_team(team_darc),
                Box::into_raw(Box::new(item)).cast_const(),
            ),
        }
    }
}

#[lamellar_prof::prof]
impl Darc<LamellarTeamRT> {
    pub(crate) async fn async_try_new_team_darc(
        team_rt: LamellarTeamRT,
    ) -> Result<Darc<LamellarTeamRT>, IdError> {
        trace!("creating team darc");
        Darc::async_try_new_with_drop_inner(TeamAndItem::Team(team_rt), DarcMode::WorldTeam, None)
            .await
    }

    //reconstructs a Darc<LamellarTeamRT> from a raw pointer without changing ref counts
    ///
    /// # Safety
    /// `ptr` must point to a live, initialized `DarcInner<LamellarTeamRT>` that was allocated by the lamellae
    /// (and so is registered with its allocation table), and the caller must own a reference count to recapture.
    pub(crate) unsafe fn team_from_raw(
        ptr: *const DarcInner<LamellarTeamRT>,
    ) -> Darc<LamellarTeamRT> {
        // SAFETY: the caller guarantees `ptr` points to a live, initialized DarcInner<LamellarTeamRT>.
        let alloc = unsafe { (*ptr).rt_team() }
            .lamellae
            .comm()
            .get_alloc_cloned(CommAllocAddr(ptr as usize))
            .expect("invalid darc ptr");

        let inner: DarcCommPtr<LamellarTeamRT> = DarcCommPtr {
            alloc: alloc.clone(),
            _phantom: PhantomData,
        };

        // SAFETY: the caller guarantees `ptr` points to a live DarcInner.
        let src_pe = unsafe { (*ptr).my_pe };
        // no need to increment local_cnt here since we are recapturing it from raw
        // SAFETY: the caller guarantees `ptr` points to a live DarcInner.
        let id = unsafe { (*ptr).total_local_cnt.fetch_add(1, Ordering::SeqCst) };

        let d = Darc { inner, src_pe, id };
        trace!("reconstructed team darc {:?}", d.inner());
        d
    }

    /// # Safety
    /// `ptr` must point to a live, initialized `DarcInner<LamellarTeamRT>` that was allocated by the lamellae
    /// (and so is registered with its allocation table); the local count is incremented for the returned Darc.
    pub(crate) unsafe fn cloned_team_from_raw(
        ptr: *const DarcInner<LamellarTeamRT>,
    ) -> Darc<LamellarTeamRT> {
        // SAFETY: the caller guarantees `ptr` points to a live, initialized DarcInner<LamellarTeamRT>.
        let alloc = unsafe { (*ptr).rt_team() }
            .lamellae
            .comm()
            .get_alloc_cloned(CommAllocAddr(ptr as usize))
            .expect("invalid darc ptr");

        let inner: DarcCommPtr<LamellarTeamRT> = DarcCommPtr {
            alloc: alloc.clone(),
            _phantom: PhantomData,
        };
        // SAFETY: the caller guarantees `ptr` points to a live DarcInner.
        let src_pe = unsafe { (*ptr).my_pe };

        // we do need to increment local_cnt here since we are cloning
        // SAFETY: the caller guarantees `ptr` points to a live DarcInner.
        unsafe { (*ptr).local_cnt.fetch_add(1, Ordering::SeqCst) };
        // SAFETY: as above, `ptr` points to a live DarcInner.
        let id = unsafe { (*ptr).total_local_cnt.fetch_add(1, Ordering::SeqCst) };

        let d = Darc { inner, src_pe, id };
        trace!(
            "[{}][{}] reconstructed team darc cloned {:?}",
            d.inner().id,
            d.id,
            d.inner()
        );
        d
    }

    pub(crate) fn into_raw_team(self) -> *const DarcInner<LamellarTeamRT> {
        trace!(
            "[{}][{}] {:?} into_raw_team {:?}",
            self.inner().id,
            self.id,
            self.inner(),
            self.inner.as_ptr()
        );
        self.inc_local_cnt(1); // we need this to ensure DarcInner is not dropped
        self.inner.as_ptr()
    }
}

// #[lamellar_prof::prof]
impl<T> Darc<T> {
    /// Downgrade a [Darc] to a [WeakDarc].
    ///
    /// # Examples
    ///```
    /// use lamellar::darc::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let darc = Darc::new(&world, 42).block().expect("PE in world team");
    /// let weak = Darc::downgrade(&darc);
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    #[lamellar_prof::prof]
    pub fn downgrade(the_darc: &Darc<T>) -> WeakDarc<T> {
        trace!("downgrading darc {:?}", the_darc.id);
        the_darc
            .inner()
            .weak_local_cnt
            .fetch_add(1, Ordering::SeqCst);

        let weak = WeakDarc {
            inner: the_darc.inner.clone(),
            src_pe: the_darc.src_pe,
        };
        weak
    }

    pub(crate) fn darc_addr(&self) -> usize {
        self.inner.addr().into()
    }

    #[lamellar_prof::prof]
    pub(crate) async fn into_inner(self) -> T {
        DarcInner::block_on_outstanding(
            self.inner.clone(),
            DarcMode::Dropped,
            1, //extra cnt
        )
        .await;
        trace!("into_inner after block on outstanding {:?}", self.id);
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: `item` came from `Box::into_raw` and this consumes the Darc (ManuallyDrop) so ownership is reclaimed exactly once.
        let item = unsafe { Box::from_raw(this.inner().item.cast_mut()) };
        trace!("into_inner after box from raw");
        // SAFETY: `am_counters` came from `Arc::into_raw`; this reclaims that single owned reference exactly once.
        let _ = unsafe { Arc::from_raw(this.inner().am_counters) };
        trace!("into_inner after am_counters");
        // SAFETY: `barrier` came from `Box::into_raw`; ownership is reclaimed exactly once.
        let _ = unsafe { Box::from_raw(this.inner().barrier) };
        trace!("into_inner after barrier");
        let mut darc_comm_ptr = std::mem::MaybeUninit::uninit();
        // SAFETY: the copies read initialized data from the live allocation into properly sized MaybeUninit storage.
        unsafe {
            std::ptr::copy_nonoverlapping(&raw const this.inner, darc_comm_ptr.as_mut_ptr(), 1);
            let darc_comm_ptr = darc_comm_ptr.assume_init();
            let mut darc_inner = std::mem::MaybeUninit::<DarcInner<T>>::uninit();
            std::ptr::copy_nonoverlapping(
                darc_comm_ptr.alloc.as_ptr::<DarcInner<T>>(),
                darc_inner.as_mut_ptr(),
                1,
            );
            let _darc_inner = darc_inner.assume_init();
        }

        trace!("into_inner after inner_temp");
        *item
    }

    pub(crate) fn inner(&self) -> &DarcInner<T> {
        self.inner.as_ref().expect("invalid darc inner ptr")
    }
    /// Replace the item pointer and the drop hook of this Darc's `DarcInner`, as the `into_*` conversions do once
    /// they own the item.
    ///
    /// Writes the two fields through raw field pointers instead of forming a `&mut DarcInner`: the struct also holds
    /// the reference counts and the `valid` flag, which other threads reach through `&DarcInner`, so a `&mut` to the
    /// whole struct would assert an exclusivity these sites do not need.
    ///
    /// # Safety
    /// No other thread may read or write `item` or `drop` of this `DarcInner` while this runs. The conversions
    /// satisfy this: their outstanding future has completed, so the new handle is the only one to the item.
    unsafe fn set_item_and_drop(&self, item: *const T, drop: Option<fn(&mut T) -> bool>) {
        let inner = self.inner.as_mut_ptr();
        // SAFETY: `inner` points to the live, initialized `DarcInner` of this Darc; only a field address is taken.
        let item_slot = unsafe { &raw mut (*inner).item };
        // SAFETY: as above.
        let drop_slot = unsafe { &raw mut (*inner).drop };
        // SAFETY: both slots are valid, aligned fields of the live `DarcInner`; the caller guarantees no concurrent
        // access to them. Both types are `Copy`, so nothing is dropped by overwriting.
        unsafe { item_slot.write(item) };
        // SAFETY: as above.
        unsafe { drop_slot.write(drop) };
    }
    // #[allow(dead_code)]
    // pub(crate) fn rt_team(&self) -> Darc<LamellarTeamRT> {
    //     self.inner().rt_team()
    // }

    //#[tracing::instrument(skip_all, level = "debug")]
    #[lamellar_prof::prof]
    pub(crate) fn serialize_update_cnts(&self, cnt: usize) {
        trace!(target: "darc_clone", "darc[{:?}] serialize darc cnts {:?}", self.id, self.inner());
        self.inner()
            .dist_cnt
            .fetch_add(cnt, std::sync::atomic::Ordering::SeqCst);
        self.inner()
            .total_dist_cnt
            .fetch_add(cnt, std::sync::atomic::Ordering::SeqCst);
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    #[lamellar_prof::prof]
    pub(crate) fn inc_local_cnt(&self, cnt: usize) -> usize {
        trace!("darc[{:?}] inc_local_cnt {:?}", self.id, self.inner());
        self.inner().local_cnt.fetch_add(cnt, Ordering::SeqCst);
        self.inner()
            .total_local_cnt
            .fetch_add(cnt, Ordering::SeqCst)
    }

    #[doc(hidden)]
    pub fn print(&self) {
        println!(
            "[{:?}]--------\nid: {:?}:{:?} orig: {:?} 0x{:x} item_addr {:?} {:?}\n--------[{:?}]",
            std::thread::current().id(),
            self.inner().id,
            self.id,
            self.src_pe,
            self.inner.addr(),
            self.inner().item,
            self.inner(),
            std::thread::current().id(),
        );
    }
}

fn calc_padding(addr: usize, align: usize) -> usize {
    let rem = addr % align;
    if rem == 0 { 0 } else { align - rem }
}

#[lamellar_prof::prof]
impl<T: Send + Sync> Darc<T> {
    #[doc(alias = "Collective")]
    /// Constructs a new `Darc<T>` on the PEs specified by team.
    ///
    /// This is a blocking collective call amongst all PEs in the team, only returning once every PE in the team has completed the call.
    ///
    /// Returns an error if this PE is not a part of team
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the `team` to enter the constructor call otherwise deadlock will occur (i.e. team barriers are being called internally)
    ///
    /// # Examples
    ///
    /// ```
    /// use lamellar::darc::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    ///
    /// let five = Darc::new(&world,5).block().expect("PE in world team");
    /// ```
    //#[tracing::instrument(skip_all, level = "debug")]
    pub fn new<U: Into<IntoLamellarTeam>>(team: U, item: T) -> DarcHandle<T> {
        let team = team.into().team.clone();
        DarcHandle {
            team: team.clone(),
            launched: false,
            creation_future: Box::pin(Darc::async_try_new_with_drop(
                team,
                item,
                DarcMode::Darc,
                None,
            )),
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) async fn async_try_new_with_drop<U: Into<IntoLamellarTeam>>(
        team: U,
        item: T,
        state: DarcMode,
        drop: Option<fn(&mut T) -> bool>,
    ) -> Result<Darc<T>, IdError> {
        trace!("creating darc with drop");
        Darc::async_try_new_with_drop_inner(
            TeamAndItem::NonTeam(team.into().team.clone(), item),
            state,
            drop,
        )
        .await
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    async fn async_try_new_with_drop_inner(
        team_and_item: TeamAndItem<T>,
        // item: *const T,
        state: DarcMode,
        custom_drop: Option<fn(&mut T) -> bool>,
    ) -> Result<Darc<T>, IdError> {
        trace!(target: "new", "creating darc");
        let timer = Instant::now();
        let team_rt = team_and_item.team();
        let my_pe = team_rt.team_pe?;
        let num_pes = team_rt.num_pes;

        let alloc = if team_rt.num_pes == team_rt.num_world_pes {
            trace!("using global alloc for darc");
            AllocationType::Global
        } else {
            trace!("using sub team alloc for darc");
            AllocationType::Sub(team_rt.get_pes())
        };

        //The DarcInner data structure
        let mut size = std::mem::size_of::<DarcInner<T>>();

        // Ref Cnt Array
        let padding = calc_padding(size, std::mem::align_of::<usize>());
        let ref_cnt_offset = size + padding;
        size += padding + team_rt.num_pes * std::mem::size_of::<usize>();

        // total ref cnt array
        let padding = calc_padding(size, std::mem::align_of::<usize>());
        let total_ref_cnt_offset = size + padding;
        size += padding + team_rt.num_pes * std::mem::size_of::<usize>();

        // mode array
        let padding = calc_padding(size, std::mem::align_of::<DarcMode>());
        let mode_offset = size + padding;
        size += padding + team_rt.num_pes * std::mem::size_of::<DarcMode>();

        //mode ref cnt array
        let padding = calc_padding(size, std::mem::align_of::<usize>());
        let mode_ref_cnt_offset = size + padding;
        size += padding + team_rt.num_pes * std::mem::size_of::<usize>();

        //mode_barrier array
        let padding = calc_padding(size, std::mem::align_of::<usize>());
        let mode_barrier_offset = size + padding;
        size += padding + team_rt.num_pes * std::mem::size_of::<usize>();

        // timer = Instant::now();
        // println!("creating new darc");

        trace!("Darc::new before barrier time: {:?}", timer.elapsed());
        team_rt.async_barrier().await;
        trace!("Darc::new after barrier time: {:?}", timer.elapsed());
        // timer = Instant::now();
        // println!("creating new darc after barrier");
        // The uid is taken under a per-team lock that is held across the (collective) allocation, so the n-th Darc
        // allocated on a team gets the same uid on every member PE: allocations pair up across PEs in call order, and
        // the lock makes the sequence number follow the same order as the allocation calls on each PE.
        let (darc_alloc, uid) = {
            let mut seqs = DARC_UID_SEQ.lock();
            let next = seqs.entry(team_rt.team_hash).or_insert(0);
            let seq = *next;
            *next += 1;
            let a = team_rt
                .lamellae
                .comm()
                .alloc(size, alloc, std::mem::align_of::<DarcInner<T>>())
                .expect("out of memory");
            let uid = (team_rt.team_hash, seq);
            LIVE_DARCS
                .write()
                // SAFETY: the allocation is locally owned; only its address is recorded.
                .insert(uid, unsafe { a.as_mut_ptr::<u8>() } as usize);
            (a, uid)
        };
        trace!("Darc::new after alloc time: {:?}", timer.elapsed());
        // timer = Instant::now();
        trace!(
            "[{:?}] creating new darc[{:?}] {:?} alloc: {:?}",
            std::thread::current().id(),
            DARC_ID.load(Ordering::Relaxed),
            team_rt.team_hash,
            darc_alloc
        );

        trace!("Darc::new after team_ptr time: {:?}", timer.elapsed());
        // timer = Instant::now();
        let am_counters = Arc::new(AMCounters::new());
        let am_counters_ptr = Arc::into_raw(am_counters);
        // println!("Darc::new after am_counters time: {:?}", timer.elapsed());
        // timer = Instant::now();
        let barrier = Box::new(Barrier::new(
            team_rt.world_pe,
            team_rt.num_world_pes,
            team_rt.lamellae.clone(),
            team_rt.arch.clone(),
            team_rt.scheduler.clone(),
            team_rt.panic.clone(),
        ));
        trace!(target: "lamellae_debug", "Darc::new after barrier creation lamellae cnt: {:?}", Arc::strong_count(&team_rt.lamellae));
        let barrier_ptr = Box::into_raw(barrier);
        trace!("Darc::new after barrier_creation {:?}", timer.elapsed());
        // timer = Instant::now();

        //When we create CommSlices from DarcAlloc we ensure that the lifetime of the allocation is tied to the lifetime of the Darc (think of CommSlice as an Arc)
        // SAFETY: `darc_alloc` is a fresh local allocation sized for a DarcInner<T>; it is initialized here before any other access.
        unsafe {
            let darc_temp_ptr = darc_alloc.as_mut_ptr::<DarcInner<T>>();

            let (mut team, item) = team_and_item.into_raw();
            trace!(
                "team ptr: {:p}, item ptr: {:p}, setting darc inner ptrs, start addr: {:?}",
                team, item, darc_temp_ptr
            );
            if team.addr() == item.addr() {
                // this means we are the world team, so we actually need to point to ourself
                team = darc_temp_ptr
                    .cast::<DarcInner<LamellarTeamRT>>()
                    .cast_const();
            }
            (*darc_temp_ptr).team = team; //&team_rt, //Arc::into_raw(temp_team),
            trace!("darc team ptr addr: {:p}", &(*darc_temp_ptr).team);
            (*darc_temp_ptr).item = item;
            trace!("darc item ptr addr: {:p}", &(*darc_temp_ptr).item);
            // let darc_temp = DarcInner {
            trace!("id ptr: {:?}", &raw const (*darc_temp_ptr).id);
            (*darc_temp_ptr).id = DARC_ID.fetch_add(1, Ordering::Relaxed);
            (*darc_temp_ptr).uid = uid;
            trace!("my_pe ptr: {:?}", &raw const (*darc_temp_ptr).my_pe);
            (*darc_temp_ptr).my_pe = my_pe;
            trace!("num_pes ptr: {:?}", &raw const (*darc_temp_ptr).num_pes);
            (*darc_temp_ptr).num_pes = num_pes;
            trace!("local_cnt ptr: {:?}", &raw const (*darc_temp_ptr).local_cnt);
            (*darc_temp_ptr).local_cnt = AtomicUsize::new(1);
            trace!(
                "total_local_cnt ptr: {:?}",
                &raw const (*darc_temp_ptr).total_local_cnt
            );
            (*darc_temp_ptr).total_local_cnt = AtomicUsize::new(1);
            trace!(
                "weak_local_cnt ptr: {:?}",
                &raw const (*darc_temp_ptr).weak_local_cnt
            );
            (*darc_temp_ptr).weak_local_cnt = AtomicUsize::new(0);
            trace!("dist_cnt ptr: {:?}", &raw const (*darc_temp_ptr).dist_cnt);
            (*darc_temp_ptr).dist_cnt = AtomicUsize::new(0);
            trace!(
                "total_dist_cnt ptr: {:?}",
                &raw const (*darc_temp_ptr).total_dist_cnt
            );
            (*darc_temp_ptr).total_dist_cnt = AtomicUsize::new(0);
            trace!(
                "am_counters ptr: {:?}",
                &raw const (*darc_temp_ptr).am_counters
            );
            (*darc_temp_ptr).am_counters = std::ptr::null();
            trace!(
                "creating slices, ref_cnt_slice ptr: {:?}",
                &raw const (*darc_temp_ptr).ref_cnt_slice
            );
            std::ptr::write(
                &raw mut (*darc_temp_ptr).ref_cnt_slice,
                darc_alloc.comm_slice_at_byte_offset(ref_cnt_offset, num_pes),
            );
            trace!(
                "ref_cnt_slice {:?} padding: {:?}",
                (*darc_temp_ptr).ref_cnt_slice,
                calc_padding(
                    (*darc_temp_ptr).ref_cnt_slice.usize_addr(),
                    std::mem::align_of::<usize>()
                )
            );
            std::ptr::write(
                &raw mut (*darc_temp_ptr).total_ref_cnt_slice,
                darc_alloc.comm_slice_at_byte_offset(total_ref_cnt_offset, num_pes),
            );
            trace!(
                "total ref cnt slice {:?} padding: {:?}",
                (*darc_temp_ptr).total_ref_cnt_slice,
                calc_padding(
                    (*darc_temp_ptr).total_ref_cnt_slice.usize_addr(),
                    std::mem::align_of::<usize>()
                )
            );
            std::ptr::write(
                &raw mut (*darc_temp_ptr).mode_slice,
                darc_alloc.comm_slice_at_byte_offset(mode_offset, num_pes),
            );
            trace!(
                "mode slice {:?} padding: {:?}",
                (*darc_temp_ptr).mode_slice,
                calc_padding(
                    (*darc_temp_ptr).mode_slice.usize_addr(),
                    std::mem::align_of::<DarcMode>()
                )
            );
            std::ptr::write(
                &raw mut (*darc_temp_ptr).mode_ref_cnt_slice,
                darc_alloc.comm_slice_at_byte_offset(mode_ref_cnt_offset, num_pes),
            );
            trace!(
                "mode ref cnt slice {:?} padding: {:?}",
                (*darc_temp_ptr).mode_ref_cnt_slice,
                calc_padding(
                    (*darc_temp_ptr).mode_ref_cnt_slice.usize_addr(),
                    std::mem::align_of::<usize>()
                )
            );
            std::ptr::write(
                &raw mut (*darc_temp_ptr).mode_barrier_slice,
                darc_alloc.comm_slice_at_byte_offset(mode_barrier_offset, num_pes),
            );
            trace!(
                "mode barrier slice {:?} padding: {:?}",
                (*darc_temp_ptr).mode_barrier_slice,
                calc_padding(
                    (*darc_temp_ptr).mode_barrier_slice.usize_addr(),
                    std::mem::align_of::<usize>()
                )
            );
            (*darc_temp_ptr).barrier = barrier_ptr;
            (*darc_temp_ptr).am_counters = am_counters_ptr;
            (*darc_temp_ptr).drop = custom_drop;
            (*darc_temp_ptr).valid = AtomicBool::new(true);
        }
        // println!("Darc::new after init time: {:?}", timer.elapsed());
        // timer = Instant::now();

        let d = Darc {
            inner: DarcCommPtr {
                alloc: darc_alloc,
                _phantom: std::marker::PhantomData::<DarcInner<T>>,
            }, //.addr as *mut DarcInner<T>,
            src_pe: my_pe,
            id: 0,
        };
        for elem in d.inner().ref_cnt_slice.clone().iter_mut() {
            *elem = 0;
        }
        for elem in d.inner().total_ref_cnt_slice.clone().iter_mut() {
            *elem = 0;
        }
        for elem in d.inner().mode_slice.clone().iter_mut() {
            *elem = state;
        }
        for elem in d.inner().mode_ref_cnt_slice.clone().iter_mut() {
            *elem = 0;
        }
        for elem in d.inner().mode_barrier_slice.clone().iter_mut() {
            *elem = 0;
        }
        // println!("Darc::new after init slices time: {:?}", timer.elapsed());
        // timer = Instant::now();
        trace!(
            target: "new",
            " [{:?}] created new darc[{:?}] , next_inner_id: {:?} {:?} ",
            std::thread::current().id(),
            d.id,
            DARC_ID.load(Ordering::Relaxed),
            d.inner(),
        );
        d.inner().rt_team().async_barrier().await;
        // println!("Darc::new after final barrier time: {:?}", timer.elapsed());
        Ok(d)
    }

    pub(crate) async fn block_on_outstanding(self, state: DarcMode, extra_cnt: usize) {
        DarcInner::block_on_outstanding(self.inner.clone(), state, extra_cnt).await;
    }

    #[doc(alias = "Collective")]
    /// Converts this Darc into a [LocalRwDarc]
    ///
    /// This returns a handle (which is Future) thats needs to be `awaited` or `blocked` on to perform the operation.
    /// Awaiting/blocking on the handle is a blocking collective call amongst all PEs in the Darc's team, only returning once every PE in the team has completed the call.
    ///
    /// Furthermore, the handle will not return while any additional references outside of the one making this call exist on each PE. It is not possible for the
    /// pointed to object to wrapped by both a Darc and a GlobalRwDarc simultaneously (on any PE).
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
    /// let five_handle = Darc::new(&world,5);
    /// let five_as_localdarc = world.block_on(async move {
    ///     let five = five_handle.await.expect("PE in world team");
    ///     five.into_localrw().await
    /// });
    /// ```
    pub fn into_localrw(self) -> IntoLocalRwDarcHandle<T> {
        let inner = self.inner.clone();
        let team = self.inner().darc_rt_team();
        IntoLocalRwDarcHandle {
            darc: self.into(),
            team,
            launched: false,
            outstanding_future: Box::pin(async move {
                DarcInner::block_on_outstanding(inner, DarcMode::LocalRw, 0).await;
            }),
        }
    }

    #[doc(alias = "Collective")]
    /// Converts this Darc into a [GlobalRwDarc]
    ///
    /// This returns a handle (which is Future) thats needs to be `awaited` or `blocked` on to perform the operation.
    /// Awaiting/blocking on the handle is a blocking collective call amongst all PEs in the Darc's team, only returning once every PE in the team has completed the call.
    ///
    /// Furthermore, the handle will not return while any additional references outside of the one making this call exist on each PE. It is not possible for the
    /// pointed to object to wrapped by both a Darc and a GlobalRwDarc simultaneously (on any PE).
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
    /// let five = Darc::new(&world,5).block().expect("PE in world team");
    /// let five_as_globaldarc = five.into_globalrw().block();
    /// ```
    pub fn into_globalrw(self) -> IntoGlobalRwDarcHandle<T> {
        let inner = self.inner.clone();
        let team = self.inner().darc_rt_team();
        IntoGlobalRwDarcHandle {
            darc: self.into(),
            team,
            launched: false,
            outstanding_future: Box::pin(async move {
                DarcInner::block_on_outstanding(inner, DarcMode::GlobalRw, 0).await;
            }),
        }
    }
}

#[lamellar_prof::prof]
impl<T> Clone for Darc<T> {
    fn clone(&self) -> Self {
        self.inner().local_cnt.fetch_add(1, Ordering::SeqCst);
        let id = self.inner().total_local_cnt.fetch_add(1, Ordering::SeqCst);
        trace! {target:"darc_clone", "[{:?}] darc[{:?}][{id}] cloned from [{:?}] {:?} {:?} {:?}", std::thread::current().id(),self.inner().id,self.id,self.inner,self.inner().local_cnt.load(Ordering::SeqCst),self.inner().total_local_cnt.load(Ordering::SeqCst)};

        Darc {
            inner: self.inner.clone(),
            src_pe: self.src_pe,
            id,
        }
    }
}

impl<T> Deref for Darc<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        self.inner().item()
    }
}

#[lamellar_prof::prof]
impl<T: Hash> Hash for Darc<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (**self).hash(state);
    }
}

#[lamellar_prof::prof]
impl<T: PartialEq> PartialEq for Darc<T> {
    fn eq(&self, other: &Self) -> bool {
        (**self).eq(&**other)
    }
}
impl<T: Eq> Eq for Darc<T> {}

impl<T: fmt::Display> fmt::Display for Darc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

impl<T: fmt::Debug> fmt::Debug for Darc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

// macro_rules! local_mode {
//     ($mode:expr,$mode_refs:ident,$inner:ident) => {{
//         let local_mode = unsafe {
//             (*(((&mut $mode_refs[$inner.my_pe]) as *mut DarcMode) as *mut AtomicU64))
//                 .compare_exchange(
//                     $mode as u64,
//                     DarcMode::Dropping as u64,
//                     Ordering::SeqCst,
//                     Ordering::SeqCst,
//                 )
//         };
//         local_mode == Ok($mode as u64)
//     }};
// }

macro_rules! launch_drop {
    ($mode:ty, $inner:ident, $inner_ptr:expr) => {{
        trace!("launching drop task as {}", stringify!($mode));
        let team = $inner.darc_rt_team();
        // let rdma = team.lamellae.comm();
        for pe in team.arch.team_iter() {
            let dropping = DarcMode::Dropping;
            trace!(
                "[{:?}] putting dropping to pe {:?} at offset {:?} mode_slice ptr: {:?}",
                std::thread::current().id(),
                pe,
                $inner.my_pe,
                $inner.mode_slice.as_ptr()
            );
            $inner
                .mode_slice
                .put_unmanaged::<DarcMode>(dropping, pe, $inner.my_pe);
        }
        team.team_counters.inc_outstanding(1);
        team.world_counters.inc_outstanding(1); //ensure we don't trigger any warnings in wait all
        let am = team.exec_am_local(DroppedWaitAM {
            inner: $inner_ptr,
            my_pe: $inner.my_pe,
            num_pes: $inner.num_pes,
            team: team.clone(),
            phantom: PhantomData::<T>,
        });
        let task = am.spawn();
        team.team_counters.dec_outstanding(1);
        team.world_counters.dec_outstanding(1);
        task
    }};
}

#[lamellar_prof::prof]
impl<T: 'static> Drop for Darc<T> {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn drop(&mut self) {
        // trace!(target: "drop", "begin drop Darc");
        let inner = self.inner();
        let cnt = inner.local_cnt.fetch_sub(1, Ordering::SeqCst);
        // SAFETY: `inner.team` points to the team's live DarcInner.
        trace! {target: "drop", "[{:?}] darc[{:?}][{:?}]  dropped {:?} {:?} {:?}: team: {:?}",std::thread::current().id(),self.inner().id,self.id,self.inner,self.inner().local_cnt.load(Ordering::SeqCst),inner.total_local_cnt.load( Ordering::SeqCst), unsafe{&*inner.team}};

        if cnt == 0 {
            panic!("darc dropped too many times");
        }
        if cnt == 1 {
            trace!("last local darc ref dropped on pe {:?}", inner.my_pe);
            //we are currently the last local ref, if it increases again it must mean someone else has come in and we can probably let them worry about cleaning up...
            if self.inner().ref_cnt_slice.iter().any(|&x| x > 0) {
                //if we have received and accesses from remote pes, send we are finished
                trace!(
                    "last local darc ref dropped on pe {:?} need to send finished.",
                    inner.my_pe
                );
                inner.send_finished();
            }
        }
        // trace!("in drop");
        if inner.local_cnt.load(Ordering::SeqCst) == 0 {
            trace!(target: "drop",
                "no more local references on pe {:?} launching dropped darc am",
                inner.my_pe
            );
            // we have no more current local references so lets try to launch our garbage collecting am

            // let mut mode_refs = self.inner().mode_slice.clone();
            let cur_mode = inner.set_dropping();
            if !cur_mode.drop_am_launched() {
                let task = launch_drop!(cur_mode, inner, self.inner.clone());
                // if we are the world team we need to block here until the drop is complete to ensure the main thread doesn't exit before the drop am completes
                if cur_mode == DarcMode::WorldTeam {
                    task.block();
                }
            } else {
                trace!(
                    target: "drop",
                    "darc drop already in progress on pe {:?} skipping launch",
                    inner.my_pe,
                );
            }

            // match mode_refs[inner.my_pe] {
            //     DarcMode
            //     DarcMode::Dropping | DarcMode::Dropped => {
            //         trace!(
            //             "darc drop already in progress on pe {:?} skipping launch",
            //             inner.my_pe
            //         );
            //         return;
            //     }

            // }
            // if local_mode!(DarcMode::Darc, mode_refs, inner) {
            //     launch_drop!(DarcMode::Darc, inner, self.inner.clone());
            // } else if local_mode!(DarcMode::LocalRw, mode_refs, inner) {
            //     launch_drop!(DarcMode::LocalRw, inner, self.inner.clone());
            // } else if local_mode!(DarcMode::GlobalRw, mode_refs, inner) {
            //     launch_drop!(DarcMode::GlobalRw, inner, self.inner.clone());
            // } else if local_mode!(DarcMode::UnsafeArray, mode_refs, inner) {
            //     launch_drop!(DarcMode::UnsafeArray, inner, self.inner.clone());
            // } else if local_mode!(DarcMode::ReadOnlyArray, mode_refs, inner) {
            //     launch_drop!(DarcMode::ReadOnlyArray, inner, self.inner.clone());
            // } else if local_mode!(DarcMode::LocalLockArray, mode_refs, inner) {
            //     launch_drop!(DarcMode::LocalLockArray, inner, self.inner.clone());
            // } else if local_mode!(DarcMode::GlobalLockArray, mode_refs, inner) {
            //     launch_drop!(DarcMode::GlobalLockArray, inner, self.inner.clone());
            // } else if local_mode!(DarcMode::GenericAtomicArray, mode_refs, inner) {
            //     launch_drop!(DarcMode::GenericAtomicArray, inner, self.inner.clone());
            // } else if local_mode!(DarcMode::NativeAtomicArray, mode_refs, inner) {
            //     launch_drop!(DarcMode::NativeAtomicArray, inner, self.inner.clone());
            // } else if local_mode!(DarcMode::NetworkAtomicArray, mode_refs, inner) {
            //     launch_drop!(DarcMode::NetworkAtomicArray, inner, self.inner.clone());
            // }
        }
        trace!(target: "drop", "end drop Darc");
    }
}

#[lamellar_impl::AmLocalDataRT]
struct DroppedWaitAM<T> {
    inner: DarcCommPtr<T>,
    my_pe: usize,
    num_pes: usize,
    team: Darc<LamellarTeamRT>, //we include this to insure the team isnt dropped until the darc has been fully dropped across the system.
    phantom: PhantomData<T>,
}

impl<T: 'static> std::fmt::Debug for DroppedWaitAM<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // write!(f, "DroppedWaitAM {{ inner_addr: {:?}, mode_addr: {:?}, my_pe: {:?}, num_pes: {:?}, team: {:?} }}", self.inner.addr(), self.inner.mode_slice, self.my_pe, self.num_pes, self.team)
        write!(
            f,
            "DroppedWaitAM {{ inner: {:?}, my_pe: {:?}, num_pes: {:?}, team: {:?} }}",
            self.inner, self.my_pe, self.num_pes, self.team
        )
    }
}

unsafe impl<T> Send for DroppedWaitAM<T> {}
unsafe impl<T> Sync for DroppedWaitAM<T> {}

pub(crate) struct DarcCommPtr<T> {
    alloc: CommAlloc,
    _phantom: std::marker::PhantomData<DarcInner<T>>,
}
impl<T> std::fmt::Debug for DarcCommPtr<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DarcCommPtr {{ alloc: {:?} }}", self.alloc)
    }
}

unsafe impl<T> Send for DarcCommPtr<T> {}
unsafe impl<T> Sync for DarcCommPtr<T> {}

// #[lamellar_prof::prof]
impl<T> DarcCommPtr<T> {
    pub(crate) fn as_ptr(&self) -> *const DarcInner<T> {
        // SAFETY: the allocation is live while `self` exists; only a raw pointer is produced.
        unsafe { self.alloc.as_ptr() }
    }
    pub(crate) fn as_mut_ptr(&self) -> *mut DarcInner<T> {
        // SAFETY: the allocation is live while `self` exists; only a raw pointer is produced.
        unsafe { self.alloc.as_mut_ptr() }
    }
    pub(crate) fn as_ref(&self) -> Option<&DarcInner<T>> {
        // SAFETY: the pointer is derived from the live allocation and is null-checked by `as_ref`.
        unsafe { self.as_ptr().as_ref() }
    }

    pub(crate) fn addr(&self) -> CommAllocAddr {
        self.alloc.comm_addr()
    }

    pub(crate) fn transmute<U>(&self) -> DarcCommPtr<U> {
        DarcCommPtr {
            alloc: CommAlloc {
                inner_alloc: self.alloc.inner_alloc.clone(),
                // alloc_type: self.alloc.alloc_type,
            },
            _phantom: std::marker::PhantomData,
        }
    }
}

#[lamellar_prof::prof]
impl<T> Clone for DarcCommPtr<T> {
    fn clone(&self) -> Self {
        DarcCommPtr {
            alloc: CommAlloc {
                inner_alloc: self.alloc.inner_alloc.clone(),
                // alloc_type: self.alloc.alloc_type,
            },
            _phantom: self._phantom,
        }
    }
}

impl<T> std::ops::Deref for DarcCommPtr<T> {
    type Target = DarcInner<T>;
    fn deref(&self) -> &Self::Target {
        // SAFETY: the allocation is live and initialized with a DarcInner<T>.
        unsafe { self.as_ptr().as_ref().unwrap() }
    }
}
impl<T> std::ops::DerefMut for DarcCommPtr<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the allocation is live and initialized with a DarcInner<T>.
        unsafe { self.as_mut_ptr().as_mut().unwrap() }
    }
}

#[lamellar_impl::rt_am_local]
impl<T: 'static> LamellarAM for DroppedWaitAM<T> {
    //#[tracing::instrument(skip_all, level = "debug")]

    async fn exec(self) {
        // trace!(target: "drop", " begin DroppedWaitAM exec");
        let mut timeout = std::time::Instant::now();

        // SAFETY: `self.inner.team` points to the team's live DarcInner.
        let is_world_team = unsafe { (&*self.inner.team).item.addr() } == self.inner.item.addr();
        trace!(
            target: "drop", "[{:?}] in DroppedWaitAM {:?} {:?} {:?} {:?} {:?} {:?} {:x} {:x} ",
            std::thread::current().id(),
            self.inner,
            self.inner.mode_slice.load_modes(), //
            self.inner.mode_slice,
            self.inner.id,
            self.inner.local_cnt.load(Ordering::SeqCst),
            self.inner.total_local_cnt.load(Ordering::SeqCst),
            // SAFETY: `self.inner.team` points to the team's live DarcInner.
            unsafe { (&*self.inner.team).item.addr() },
            self.inner.item.addr(),
        );

        //if we are the world team we need to account for the extra refs for the world and team darcs available in the am
        //as well as the refs stored in the underlying am handles
        let extra_cnt = if is_world_team { 6 } else { 0 };

        let block_on_fut =
            { DarcInner::block_on_outstanding(self.inner.clone(), DarcMode::Dropped, extra_cnt) };
        block_on_fut.await;

        trace!(
            "[{:?}] past block_on_outstanding {:?}",
            std::thread::current().id(),
            self.inner.as_ref()
        );
        // Poll each PE's mode word atomically (CORE-9 / H-15); see `DarcModeSlice`.
        for pe in 0..self.inner.mode_slice.len() {
            while self.inner.mode_slice.load_mode(pe) != DarcMode::Dropped {
                crate::utils::yield_now().await;

                if self.inner.local_cnt.load(Ordering::SeqCst) == 0 {
                    join_all(self.inner.send_finished()).await;
                }

                if timeout.elapsed().as_secs_f64() > config().deadlock_warning_timeout {
                    println!(
                        "[{:?}][WARNING] -- Potential deadlock detected when trying to free distributed object.\n\
                        The runtime is currently waiting for all remaining references to this distributed object to be dropped.\n\
                        The current status of the object on each pe is {:?} with {:?} remaining local references and {:?} remaining remote references, ref cnts by pe {:?}\n\
                        the deadlock timeout can be set via the LAMELLAR_DEADLOCK_WARNING_TIMEOUT environment variable, the current timeout is {} seconds\n\
                        To view backtrace set RUST_LIB_BACKTRACE=1\n\
                        {}",
                        std::thread::current().id(),
                        self.inner.mode_slice.load_modes(),
                        self.inner.local_cnt.load(Ordering::SeqCst),
                        self.inner.ref_cnt_slice.as_slice(),
                        self.inner.dist_cnt.load(Ordering::SeqCst),
                        config().deadlock_warning_timeout,
                        std::backtrace::Backtrace::capture()
                    );
                    timeout = std::time::Instant::now();
                }
            }
        }
        trace!("after DarcMode::Dropped");
        // SAFETY: the Darc's DarcInner is live and this runs while the Darc is being dropped, before the allocation is released.
        unsafe {
            self.inner.valid.store(false, Ordering::SeqCst);
            while self.inner.dist_cnt.load(Ordering::SeqCst) != 0
                || self.inner.local_cnt.load(Ordering::SeqCst) != extra_cnt
            {
                if self.inner.local_cnt.load(Ordering::SeqCst) == extra_cnt {
                    join_all(self.inner.send_finished()).await;
                }
                if timeout.elapsed().as_secs_f64() > config().deadlock_warning_timeout {
                    println!(
                        "[{:?}][WARNING] --- Potential deadlock detected when trying to free distributed object.\n\
                        The runtime is currently waiting for all remaining references to this distributed object to be dropped.\n\
                        The current status of the object on each pe is {:?} with {:?} remaining local references and {:?} remaining remote references, ref cnts by pe {:?}\n\
                        the deadlock timeout can be set via the LAMELLAR_DEADLOCK_WARNING_TIMEOUT environment variable, the current timeout is {} seconds\n\
                        To view backtrace set RUST_LIB_BACKTRACE=1\n\
                        {}",
                        std::thread::current().id(),
                        self.inner.mode_slice.load_modes(),
                        self.inner.local_cnt.load(Ordering::SeqCst),
                        self.inner.ref_cnt_slice.as_slice(),
                        self.inner.dist_cnt.load(Ordering::SeqCst),
                        config().deadlock_warning_timeout,
                        std::backtrace::Backtrace::capture()
                    );
                    timeout = std::time::Instant::now();
                }
                crate::utils::yield_now().await;
            }

            trace!("going to drop object");

            if let Some(my_drop) = self.inner.drop {
                let mut dropped_done = false;
                while !dropped_done {
                    dropped_done = my_drop(&mut *self.inner.item.cast_mut());
                    crate::utils::yield_now().await;
                }
            }

            let _ = Box::from_raw(self.inner.item.cast_mut());

            trace!("afterdrop object");

            while self.inner.weak_local_cnt.load(Ordering::SeqCst) != 0 {
                //we can't actually free the darc memory until all weak pointers are gone too
                crate::utils::yield_now().await;
            }
            // let _team = Arc::from_raw(self.inner.team); //return to rust to drop appropriately
            // let team = Box::from_raw(self.inner.team as *mut LamellarTeamRT);
            let _am_counters = Arc::from_raw(self.inner.am_counters);
            let _barrier = Box::from_raw(self.inner.barrier);

            //need to make sure we free all the sub allocs so need to copy the inner data out first and then let it drop
            let mut darc_temp = std::mem::MaybeUninit::<DarcInner<T>>::uninit();

            std::ptr::copy_nonoverlapping(
                self.inner.alloc.as_ptr::<DarcInner<T>>(),
                darc_temp.as_mut_ptr(),
                1,
            );

            darc_temp.assume_init();
            // self.team.lamellae.comm().thread_wait(); not sure why we would need to wait here

            trace!("after darc_temp {:?}", &*self.inner.team);
            //recapture the team darc so we can drop it properly
            Darc::team_from_raw(self.inner.team);
            trace!("after team from raw {:?}", &*self.inner.team);
            // this Darc is gone on this PE: stop resolving handles to it (before its allocation is released)
            LIVE_DARCS.write().remove(&self.inner.uid);
            // now we can free the alloc
            // self.team.lamellae.comm().free(self.inner.alloc.clone());
            // in theory this shoudl be done by the drop of CommAlloc
            trace!(
                target: "drop",
                "[{:?}]leaving DroppedWaitAM {:?}",
                std::thread::current().id(),
                self
            );
            // if is_world_team {
            //     self.inner.rt_team().destroy();
            // }
            // trace!(target:"drop", "end DroppedWaitAM exec");
        }
    }
}

#[doc(hidden)]
#[derive(serde::Deserialize, serde::Serialize, Clone)]
pub struct __NetworkDarc {
    inner_addr: CommAllocAddr,
    backend: Backend,
    orig_world_pe: usize,
    orig_team_pe: usize,
    // identity of the Darc (see `DarcInner::uid`); the receiving PE resolves the handle with it (see `LIVE_DARCS`)
    uid: (u64, u64),
}

impl std::fmt::Debug for __NetworkDarc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "NetworkDarc {{ inner_addr: {:x}, backend: {:?}, orig_world_pe: {:?}, orig_team_pe: {:?} }}",
            self.inner_addr, self.backend, self.orig_world_pe, self.orig_team_pe
        )
    }
}

#[lamellar_prof::prof]
impl<T> From<Darc<T>> for __NetworkDarc {
    fn from(darc: Darc<T>) -> Self {
        trace!(target:"darc_clone", "net darc from darc id: {:?} {:?}", darc.id, darc.inner());
        let team = darc.inner().rt_team();
        let ndarc = __NetworkDarc {
            inner_addr: darc.inner.addr(),
            backend: team.lamellae.comm().backend(),
            orig_world_pe: team.world_pe,
            orig_team_pe: team.team_pe.expect("darcs only valid on team members"),
            uid: darc.inner().uid,
        };
        // darc.print();
        ndarc
    }
}

#[lamellar_prof::prof]
impl<T> From<&Darc<T>> for __NetworkDarc {
    fn from(darc: &Darc<T>) -> Self {
        trace!(target:"darc_clone", "net darc from &darc id: {:?} {:?}\n{:?}", darc.id, darc.inner(), std::backtrace::Backtrace::capture());
        let team = darc.inner().rt_team();
        let ndarc = __NetworkDarc {
            inner_addr: darc.inner.addr(),
            backend: team.lamellae.comm().backend(),
            orig_world_pe: team.world_pe,
            orig_team_pe: team.team_pe.expect("darcs only valid on team members"),
            uid: darc.inner().uid,
        };
        // darc.print();
        ndarc
    }
}

#[lamellar_prof::prof]
impl<T> From<__NetworkDarc> for Darc<T> {
    fn from(ndarc: __NetworkDarc) -> Self {
        if let Some(lamellae) = LAMELLAES.read().get(&ndarc.backend) {
            trace!(target: "lamellae_debug", "creating darc from network darc lamellae cnt: {:?} ", Arc::strong_count(lamellae));
            // resolve by identity: the sender's address alone can match a stale table entry (see `LIVE_DARCS`);
            // fall back to the address translation for a Darc that is not registered here
            let live = LIVE_DARCS.read().get(&ndarc.uid).copied();
            let local_addr = match live {
                Some(addr) => CommAllocAddr(addr),
                None => lamellae
                    .comm()
                    .local_addr(ndarc.orig_world_pe, ndarc.inner_addr.0),
            };
            let alloc = lamellae
                .comm()
                .get_alloc_cloned(local_addr)
                .expect("alloc should be valid on remote PE");

            trace!("found alloc: {:?}", alloc);
            let inner = DarcCommPtr {
                alloc,
                _phantom: PhantomData,
            };
            trace!("inner: {:?}", inner.as_ref());
            inner.inc_pe_ref_count(ndarc.orig_team_pe, 1);
            inner.local_cnt.fetch_add(1, Ordering::SeqCst);
            let id = inner.total_local_cnt.fetch_add(1, Ordering::SeqCst);
            trace!(target:"darc_clone","darc from network darc id: {} {:?}", id, inner.as_ref());
            let darc = Darc {
                inner,
                src_pe: ndarc.orig_team_pe,
                id,
            };
            darc
        } else {
            println!(
                "ndarc: 0x{:x} {:?} {:?} {:?} ",
                ndarc.inner_addr, ndarc.backend, ndarc.orig_world_pe, ndarc.orig_team_pe
            );
            panic!("unexepected lamellae backend {:?}", &ndarc.backend);
        }
    }
}
