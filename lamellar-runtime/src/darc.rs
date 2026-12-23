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

#[cfg(test)]
mod auto_trait_bounds_test;

#[cfg(test)]
mod stall_warning_test {
    use super::{DarcMode, darc_stall_warning};

    /// DARC-REVIEW1 C4: the drop and conversion waits only warn; the warning names the Darc, this PE, the state and
    /// the PEs that have not reached it.
    #[test]
    fn stall_warning_names_the_lagging_pes() {
        let modes = [
            Ok(DarcMode::Dropped),
            Ok(DarcMode::Dropping),
            Ok(DarcMode::Dropped),
            Err(99),
        ];
        let w = darc_stall_warning((7, 3), 2, DarcMode::Dropped, &modes, 301.0);
        assert!(w.contains("Darc (7, 3) on PE 2"), "{w}");
        assert!(w.contains("state Dropped"), "{w}");
        assert!(w.contains("(team ranks): [1, 3]"), "{w}");
        assert!(w.contains("waited 301 s"), "{w}");
        assert!(w.contains("Still waiting"), "{w}");
    }

    /// The RestartDrop state is gone: no mode word value decodes to anything outside the states a PE writes.
    #[test]
    fn no_restart_state() {
        assert_eq!(DarcMode::from_word(DarcMode::Dropped as u64 + 1), Err(13));
    }
}

static DARC_ID: AtomicUsize = AtomicUsize::new(0);

// next Darc creation sequence number, per team (keyed by team hash); see `DarcInner::uid`
static DARC_UID_SEQ: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashMap<u64, u64>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

// The Darcs that are alive on this PE: uid -> local address of the Darc's allocation.  A Darc handle received from another
// PE is resolved through this map instead of translating the sender's virtual address through the lamellae's allocation
// table: that table can hold a stale entry for an older, already finished Darc that the sender had mapped at the same
// address (Darc teardown is asynchronous and per PE), and an address lookup would return that dead Darc.
//
// Each entry also records the item types the Darc has had on this PE (H-2): a handle is decoded as `Darc<T>` for the
// `T` the receiver asks for, and decoding one as another type (through the public serde impls or the doc-hidden
// `From<__NetworkDarc>`) would reinterpret the item. Checked at decode; nothing extra goes on the wire.
static LIVE_DARCS: std::sync::LazyLock<
    parking_lot::RwLock<std::collections::HashMap<(u64, u64), LiveDarc>>,
> = std::sync::LazyLock::new(|| parking_lot::RwLock::new(std::collections::HashMap::new()));

struct LiveDarc {
    addr: usize,
    // the creation type, then any type an `into_*` conversion has started to produce (see `live_darc_allow_type`)
    types: Vec<DarcItemType>,
}

#[derive(Clone, Copy, Debug)]
struct DarcItemType {
    name: &'static str,
    size: usize,
    align: usize,
}

impl DarcItemType {
    #[inline(always)]
    fn of<T>() -> Self {
        DarcItemType {
            name: std::any::type_name::<T>(),
            size: std::mem::size_of::<T>(),
            align: std::mem::align_of::<T>(),
        }
    }
    #[inline(always)]
    fn same(&self, other: &Self) -> bool {
        self.size == other.size
            && self.align == other.align
            && (std::ptr::eq(self.name, other.name) || self.name == other.name)
    }
}

impl std::fmt::Display for DarcItemType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`{}` (size {}, align {})",
            self.name, self.size, self.align
        )
    }
}

/// H-2: also accept handles to the Darc `uid` decoded with item type `U`. Called when an `into_*` conversion of that
/// Darc is created, before its collective part starts, because other PEs can finish the conversion and send the
/// converted handle before this PE has finished it.
pub(crate) fn live_darc_allow_type<U>(uid: (u64, u64)) {
    let ty = DarcItemType::of::<U>();
    if let Some(entry) = LIVE_DARCS.write().get_mut(&uid)
        && !entry.types.iter().any(|t| t.same(&ty))
    {
        entry.types.push(ty);
    }
}

/// A received Darc handle decoded as the wrong item type (H-2).
pub(crate) struct DarcTypeMismatch {
    requested: DarcItemType,
    have: Vec<DarcItemType>,
    from_pe: usize,
}

impl std::fmt::Display for DarcTypeMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let have = self
            .have
            .iter()
            .map(|t| t.to_string())
            .collect::<Vec<_>>()
            .join(" / ");
        write!(
            f,
            "[LAMELLAR ERROR] a Darc handle received from PE {} was decoded as a Darc of {}, but that Darc holds \
             {have} on this PE. A serialized Darc (or LocalRwDarc/GlobalRwDarc) must be deserialized as the same type \
             it was serialized from (H-2)",
            self.from_pe, self.requested
        )
    }
}

#[cold]
#[inline(never)]
fn darc_type_mismatch(e: DarcTypeMismatch) -> ! {
    panic!("{e}");
}

#[repr(u64)]
#[derive(PartialEq, Copy, Clone, Debug, Default)]
pub(crate) enum DarcMode {
    #[default]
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
}

#[lamellar_prof::prof]
impl DarcMode {
    fn drop_am_launched(&self) -> bool {
        matches!(self, DarcMode::Dropping | DarcMode::Dropped)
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
        let ptr: *const DarcInner<()> = self.inner_addr.as_ptr();
        // SAFETY: `inner_addr` is the address of this Darc's live allocation, which starts with a DarcInner header; only type-independent fields are read.
        let inner: &DarcInner<()> = unsafe { &*ptr }; //we dont actually care about the "type" we wrap here, we just need access to the meta data for the darc
        inner.dist_cnt.fetch_sub(self.cnt, Ordering::SeqCst);
    }
}

#[doc(hidden)]
#[repr(C)]
pub struct DarcInner<T> {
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
    // Local WeakDarcs plus one implicit reference held by the strong side (set at creation, given up by the drop AM
    // once the item is freed), as `std::sync::Arc` does. Whoever brings it to zero releases the header and the team
    // reference (`release_darc_header`), so the drop AM never waits for WeakDarcs (DARC-WAIT1).
    weak_local_cnt: AtomicUsize,
    // Type generation of the item, local to this PE (H-1 / CORE-1). Even while the item is stable, odd while a
    // `into_darc` / `into_localrw` / `into_globalrw` conversion on this PE is in progress; each conversion moves it
    // from even `g` to `g + 1` before it waits for the outstanding references and to `g + 2` once the new item is in
    // place. A `WeakDarc` records it at `downgrade`, and `upgrade` succeeds only when it still reads the recorded,
    // even value, so a weak handle from before (or during) a conversion can never be upgraded to the old item type.
    // WeakDarcs are not serializable, so the counter never needs to agree across PEs.
    generation: AtomicUsize,
    dist_cnt: AtomicUsize, // cnt of times weve cloned (serialized) for distributed access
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
// SAFETY: a DarcInner is reached only through a `Darc`, `WeakDarc` or `DarcCommPtr`, which carry the bounds on `T`
// (see their impls; the remaining gaps are BE-DARC1 and the public `WeakDarc` bounds of BE-DARC2), or by the drop AM
// through the erased `DarcCommPtr<()>` (see `DroppedWaitAM`). These impls stay unbounded: `DarcInner` is doc(hidden)
// pub, so its auto traits are part of the public API. Its own state is atomics, registered-memory
// slices that peers write by RDMA and this PE reads atomically, and pointers to the team's DarcInner, a `Barrier` and
// `AMCounters`, all `Send + Sync`; the barrier and AM counters are kept alive until the drop AM frees the item, the team
// until `release_darc_header` (drop AM or last WeakDarc).
unsafe impl<T> Send for DarcInner<T> {}
// SAFETY: see the `Send` impl above.
unsafe impl<T> Sync for DarcInner<T> {}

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
        Darc::from_network_darc(ndarc, true).map_err(serde::de::Error::custom)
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
    // `DarcInner::generation` as read by the `downgrade` that made this handle (copied by `clone`). `upgrade` fails
    // unless the allocation still has this, even, generation (H-1 / CORE-1).
    generation: usize,
}
// SAFETY: NOT fully justified, see BE-DARC2. A WeakDarc gives no access to `T` itself, but `upgrade` turns it into a
// `Darc<T>`, so like `std::sync::Weak` it is sound to move or share only when `T: Send + Sync`. `Darc::new` requires
// that; `GlobalRwDarc::into_darc` does not (it needs only `T: Send`), so a `!Sync` item can be reached from two
// threads through a WeakDarc sent to another thread and upgraded there.
unsafe impl<T: Send> Send for WeakDarc<T> {}
// SAFETY: see the `Send` impl above (BE-DARC2).
unsafe impl<T: Sync> Sync for WeakDarc<T> {}

#[lamellar_prof::prof]
impl<T> WeakDarc<T> {
    /// Attempts to upgrade the `WeakDarc` to a [Darc], if the inner value has not been dropped.
    ///
    /// Returns `None` if the value has been dropped, and once the drop of the Darc has started on this PE, that is,
    /// once the last [Darc] handle on this PE has been dropped and the distributed drop is under way, even if a Darc
    /// that an active message brought back to this PE is still alive (DARC-UPG2).
    ///
    /// Also returns `None` once the item this handle was created for has been converted: a `WeakDarc` taken
    /// before or during a collective conversion ([`Darc::into_localrw`], [`Darc::into_globalrw`],
    /// [`LocalRwDarc::into_darc`][crate::darc::local_rw_darc::LocalRwDarc::into_darc], and the other `into_*`
    /// conversions) never upgrades afterwards, even after a round trip back to a [Darc] of the same type, because the
    /// conversion moved the item into a new value. A `WeakDarc` downgraded from the [Darc] a conversion returns
    /// upgrades as usual.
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
        // Generation check (H-1 / CORE-1). An odd recorded generation means this handle was made while a conversion
        // was in progress, so it can only refer to the item being replaced and never upgrades; a different current
        // generation means the item has been (or is being) converted.
        //
        // Fast path, before touching the count: once a conversion has started, stale handles fail here without
        // raising `local_cnt`, so threads retrying `upgrade` in a loop cannot keep the conversion's wait for the
        // count from finishing. It is not sufficient on its own: the conversion may start right after it.
        if self.generation & 1 == 1
            || inner.generation.load(Ordering::SeqCst) != self.generation
            || inner.drop_started()
        {
            return None;
        }
        // The check that makes it sound: the count is raised, then `generation` is read again; a conversion bumps
        // `generation` and then reads the count (`DarcInner::block_on_conversion`). All four accesses are SeqCst,
        // so in their single total order either this load precedes the bump, and then the conversion's later loads
        // of `local_cnt` see this increment and it waits for the Darc returned here to be dropped before it touches
        // the item; or this load sees the bump and the upgrade fails. Acquire/Release would not do: each side is a
        // store followed by a load of the other location (Dekker), which needs SeqCst to forbid both loads reading
        // the old values.
        //
        // The drop check (DARC-UPG2) is the same pattern: `set_dropping` stores Dropping in this PE's mode slot and the
        // drop AM then reads `local_cnt`; here the count is raised and then the slot is read. So either the drop AM
        // sees this Darc and waits for it, or this load sees Dropping and the upgrade fails. Without it an upgrade
        // after the drop AM's last count wait made a Darc the drop consensus never saw (found by the protocol model,
        // VERIFY-DARC1): sent to a PE that had freed its copy it was a use after free, and it could leave a PE's
        // final wait without returning a credit, so the sender's drop hung.
        inner.local_cnt.fetch_add(1, Ordering::SeqCst);
        let id = inner.total_local_cnt.fetch_add(1, Ordering::SeqCst);
        if inner.valid.load(Ordering::SeqCst)
            && inner.generation.load(Ordering::SeqCst) == self.generation
            && !inner.drop_started()
        {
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
            // The increment above may have kept a Darc that arrived from another PE from being the last local
            // reference when it was dropped, so its remote reference was not reported finished then; report it now,
            // as `Drop for Darc` does for the last local reference (DARC-UPG2). The allocation is still mapped: this
            // WeakDarc keeps it (`weak_local_cnt`), and after the free every count is zero, so nothing is sent.
            if cnt == 1
                && (0..inner.ref_cnt_slice.len())
                    .any(|pe| inner.ref_cnt_slice.atomic_load_usize(pe, Ordering::SeqCst) > 0)
            {
                inner.send_finished();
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
        if inner.weak_local_cnt.fetch_sub(1, Ordering::SeqCst) == 1 {
            // The count includes the strong side's implicit reference until the drop AM has freed the item, so reaching
            // zero here means the item is gone and this is the last reference of any kind on this PE: the AM has
            // finished its part, and no Darc or other WeakDarc exists (none can be made: `upgrade` fails once `valid` is
            // false, and cloning or downgrading needs a live handle). The SeqCst RMW chain orders this after the AM's
            // writes.
            let erased = self.inner.transmute::<()>();
            // SAFETY: as above, this is the one release of this allocation's header and team reference;
            // `darc_drop_header::<T>` is for this WeakDarc's own `T`, and `erased` keeps the allocation alive.
            unsafe { release_darc_header(&erased, darc_drop_header::<T>) };
        }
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
            // a clone refers to the same item as the original, stale or not
            generation: self.generation,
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

/// The first line of the warning `wait_on_state` prints while it waits: the Darc, this PE, the state waited for, and
/// the PEs whose mode word has not reached it yet (team ranks).
fn darc_stall_warning(
    uid: (u64, u64),
    my_pe: usize,
    state: DarcMode,
    modes: &[Result<DarcMode, u64>],
    waited_s: f64,
) -> String {
    let lagging: Vec<usize> = modes
        .iter()
        .enumerate()
        .filter(|(_, m)| **m != Ok(state))
        .map(|(pe, _)| pe)
        .collect();
    format!(
        "[{my_pe}][WARNING] -- Potential deadlock detected: Darc {uid:?} on PE {my_pe} has waited {waited_s:.0} s for \
         every PE to reach state {state:?}; PEs not there yet (team ranks): {lagging:?}, states by PE: {modes:?}. Still \
         waiting: the runtime is waiting for all remaining references to this distributed object to be dropped."
    )
}

/// Whether any PE's count in `slice` is nonzero (atomic loads, no allocation).
fn has_nonzero_count(slice: &CommSlice<usize>) -> bool {
    (0..slice.len()).any(|pe| slice.atomic_load_usize(pe, Ordering::SeqCst) != 0)
}

/// The current values of a Darc counter array (`ref_cnt_slice` and the like), read atomically: other threads of this PE
/// update them atomically, and peers put into some of them (DARC-REVIEW1 C6; a plain read is a data race).
fn load_counts(slice: &CommSlice<usize>) -> Vec<usize> {
    (0..slice.len())
        .map(|pe| slice.atomic_load_usize(pe, Ordering::SeqCst))
        .collect()
}

#[lamellar_prof::prof]
impl<T: 'static> DarcInner<T> {
    /// `block_on_outstanding` for the `into_darc` / `into_localrw` / `into_globalrw` conversions: first marks the
    /// item's generation as "conversion in progress" (odd), so that no `WeakDarc` taken before or during the
    /// conversion can upgrade from here on (H-1 / CORE-1), then waits for the outstanding references as before. The
    /// conversion's handle calls `end_conversion` once the new item is in place.
    ///
    /// The bump is SeqCst and comes before every `local_cnt` load in `block_on_outstanding` (also SeqCst); with
    /// `upgrade` raising `local_cnt` before reading `generation`, any upgrade that saw the old generation is counted
    /// by those loads, so the conversion waits for that Darc to be dropped (see `WeakDarc::upgrade`).
    ///
    /// `fetch_or` rather than `fetch_add`: if an earlier conversion future was dropped part way (the generation is
    /// already odd), this keeps it odd instead of making it look stable. The item was not replaced in that case,
    /// but the weak handles taken before it stay invalid: conservative, and only after a cancelled collective.
    pub(crate) async fn block_on_conversion(inner: DarcCommPtr<T>, state: DarcMode) {
        inner.generation.fetch_or(1, Ordering::SeqCst);
        // the one remaining local reference is the converting handle
        DarcInner::block_on_outstanding(inner, state, 1).await;
    }

    /// `block_on_conversion` without its closing team barrier, for a conversion whose new item other PEs reach
    /// remotely (`into_globalrw`: the lock and unlock AMs run on team rank 0 and use that PE's `DistRwLock`). The
    /// caller puts the new item in place and then awaits `conversion_barrier`, so no PE returns from the conversion,
    /// and sends a lock AM, before every PE (rank 0 in particular) has its new item in place (GRWD-DROP1). The
    /// barrier count is the same as for the other conversions: the one skipped here is the one awaited after.
    pub(crate) async fn block_on_conversion_unreleased(inner: DarcCommPtr<T>, state: DarcMode) {
        inner.generation.fetch_or(1, Ordering::SeqCst);
        DarcInner::block_on_outstanding_inner(inner, state, 1, false).await;
    }

    /// The closing team barrier of `block_on_outstanding`, or of a conversion begun with
    /// `block_on_conversion_unreleased`.
    pub(crate) async fn conversion_barrier(inner: DarcCommPtr<T>) {
        if inner.num_pes == 1 {
            return; // as in `block_on_outstanding`, which has no barrier on a single PE
        }
        // SAFETY: `inner.barrier` points to a live barrier created at Darc construction and kept until the Darc is freed.
        let barrier_fut = unsafe { inner.barrier.as_ref().unwrap().async_barrier() };
        barrier_fut.await;
    }

    /// Ends a conversion begun by `block_on_conversion`, after the new item and drop hook are in place: the
    /// generation goes from odd to the next even value, so `WeakDarc`s downgraded from the converted Darc upgrade.
    /// SeqCst (at least Release) so that a `downgrade` reading the new value also sees the new item.
    pub(crate) fn end_conversion(&self) {
        let prev = self.generation.fetch_add(1, Ordering::SeqCst);
        debug_assert!(
            prev & 1 == 1,
            "end_conversion without block_on_conversion (generation {prev})"
        );
    }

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
            let p = self
                .total_ref_cnt_slice
                .index_addr(team_pe)
                .as_mut_ptr::<usize>();
            // SAFETY: see the comment above this block.
            unsafe { AtomicUsize::from_ptr(p) }
        };
        tot_ref_cnt.fetch_add(amt, Ordering::SeqCst);
        // SAFETY: `index_addr` bounds-checks `team_pe` and yields the address of the usize slot inside the Darc's registered allocation, which is aligned and live; the pointer comes from the allocation's address, not from a reference, so it may be written through, and the slot is only accessed atomically.
        let ref_cnt = {
            let p = self.ref_cnt_slice.index_addr(team_pe).as_mut_ptr::<usize>();
            // SAFETY: see the comment above this block.
            unsafe { AtomicUsize::from_ptr(p) }
        };
        ref_cnt.fetch_add(amt, Ordering::SeqCst)
    }

    /// Atomically stores `state` in this PE's own mode slot.
    fn store_own_mode(&self, state: DarcMode) {
        let p = self.mode_slice.index_addr(self.my_pe).as_mut_ptr::<u64>();
        // SAFETY: `index_addr` bounds-checks `my_pe` and yields the address of this PE's mode slot inside the Darc's
        // registered allocation, which is aligned and live; `DarcMode` is `repr(u64)`, so the slot is a `u64`; the
        // pointer comes from the allocation's address, not from a reference, and this PE's threads only access the
        // slot atomically.
        unsafe { AtomicU64::from_ptr(p) }.store(state as u64, Ordering::SeqCst);
    }

    /// Whether the drop of this Darc has started on this PE: its own mode slot is Dropping or Dropped. Only this PE
    /// writes that slot (atomically, `set_dropping` and the drop AM), and it never leaves those two states (C4).
    fn drop_started(&self) -> bool {
        matches!(
            self.mode_slice.load_mode(self.my_pe),
            DarcMode::Dropping | DarcMode::Dropped
        )
    }

    fn set_dropping(&self) -> DarcMode {
        // SAFETY: `index_addr` bounds-checks `my_pe` and yields the address of this PE's mode slot inside the Darc's registered allocation, which is aligned and live; `DarcMode` is `repr(u64)`, so the slot is a `u64`; the pointer comes from the allocation's address, not from a reference, so it may be written through, and the slot is only accessed atomically.
        let mode = {
            let p = self.mode_slice.index_addr(self.my_pe).as_mut_ptr::<u64>();
            // SAFETY: see the comment above this block.
            unsafe { AtomicU64::from_ptr(p) }
        };
        // Never move this PE's slot back from Dropped: once the drop AM has set it, a Darc that `upgrade` made from a
        // WeakDarc in the meantime (allowed until the AM clears `valid`) drops through here again, and swapping the
        // slot to Dropping left the AM waiting forever for Dropped (DARC-UPG1). The AM's later local-count wait
        // already waits for such a Darc.
        let mut cur = mode.load(Ordering::SeqCst);
        loop {
            if cur == DarcMode::Dropped as u64 {
                return DarcMode::Dropped;
            }
            match mode.compare_exchange(
                cur,
                DarcMode::Dropping as u64,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(prev) => return prev.into(),
                Err(actual) => cur = actual,
            }
        }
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
        for (pe, ref_cnt) in ref_cnts.iter().enumerate() {
            let cnt = ref_cnt.swap(0, Ordering::SeqCst);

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
    /// Waits until every PE's mode word is `state`. Meanwhile, whenever exactly `local_refs` local references are left
    /// (the same count `block_on_outstanding` waits for, see there), reports the references received from other PEs
    /// as finished: none of them is alive on this PE any more.
    ///
    /// It only ever waits: if the wait lasts `warn_after` seconds it prints a warning naming the PEs that have not
    /// reached `state`, again every `warn_after` seconds while it lasts. (It used to give up after half the deadlock
    /// timeout and start a RestartDrop round, which each PE decided on its own, so a PE that had already finished
    /// could be left out of the restarted barriers: DARC-REVIEW1 C4.)
    async fn wait_on_state(
        // inner: WrappedInner<T>,
        inner: DarcCommPtr<T>,
        state: DarcMode,
        local_refs: usize,
        warn_after: f64,
    ) {
        let team = inner.rt_team();
        let rdma = team.lamellae.comm();
        rdma.thread_flush();
        let start = std::time::Instant::now();
        let mut last_warning = start;
        // Each PE's mode word is written by that PE over the network; poll it atomically (CORE-9 / H-15), never
        // through a plain reference that the compiler may read once and hoist out of the loop.
        for pe in 0..inner.mode_slice.len() {
            while inner.mode_slice.load_mode(pe) != state {
                // P4 (DARC-REVIEW1): `send_finished` swaps every PE's count and clones the team Darc, so call it only
                // when a received reference is left to report. After a call the counts stay zero until another PE's
                // reference arrives, which raises `local_cnt` above `local_refs` first (`from_network_darc`), so this
                // sends once each time the threshold is reached with something new; a count seen here is the same
                // count the swap would have found on this or a later iteration.
                if inner.local_cnt.load(Ordering::SeqCst) == local_refs
                    && has_nonzero_count(&inner.ref_cnt_slice)
                {
                    join_all(inner.send_finished()).await;
                }
                if last_warning.elapsed().as_secs_f64() > warn_after {
                    println!(
                        "{}\n\
                        This PE has {:?} local references and {:?} references held by other PEs, received references by \
                        PE {:?}.\n\
                        An example where this can occur can be found at https://docs.rs/lamellar/latest/lamellar/array/struct.ReadOnlyArray.html#method.into_local_lock\n\
                        The deadlock timeout can be set via the LAMELLAR_DEADLOCK_WARNING_TIMEOUT environment variable, the current timeout is {} seconds\n\
                        To view backtrace set RUST_LIB_BACKTRACE=1\n\
                        {}",
                        darc_stall_warning(
                            inner.uid,
                            inner.my_pe,
                            state,
                            &inner.mode_slice.load_modes(),
                            start.elapsed().as_secs_f64()
                        ),
                        inner.local_cnt.load(Ordering::SeqCst),
                        inner.dist_cnt.load(Ordering::SeqCst),
                        load_counts(&inner.ref_cnt_slice),
                        config().deadlock_warning_timeout,
                        std::backtrace::Backtrace::capture()
                    );
                    last_warning = std::time::Instant::now();
                }
                rdma.thread_flush();
                crate::utils::yield_now().await;
            }
        }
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
            if pe == team.world_pe {
                // this PE's own slot: other threads of this PE (a Darc drop's `set_dropping`) update it atomically, so
                // write it atomically too instead of through a put (a plain copy on the local and shmem backends)
                inner.store_own_mode(state);
                continue;
            }
            // SAFETY: `mode_slice` holds the team's `num_pes` `DarcMode`s at an offset padded to their alignment in the
            // Darc allocation (laid out in `Darc::new` on every team PE, range asserted by `comm_slice_at_byte_offset`),
            // so element `my_pe` (this PE's team rank) is in range and aligned, and the target PE comes from the team's
            // arch. Each element has one writer PE (its rank), whose own threads write it atomically (above); put by value.
            unsafe { inner.mode_slice.put_unmanaged(state, pe, my_pe) };
        }
        rdma.thread_wait(); //just need to wait for puts initiaited on this thread to complete
        trace!("broadcasted state {:?}", state);
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    /// Waits, collectively, until no reference to this Darc is left anywhere except the `local_refs` local ones the
    /// caller accounts for on each PE, and then puts every PE in `state`.
    ///
    /// `local_refs` is the exact number of local `Darc`s that legitimately outlive the wait on this PE: 1 for a
    /// conversion (the converting handle), 0 for the drop of an ordinary Darc (the drop AM holds none), and for a team
    /// Darc, which points to itself, also the `team` clone this function holds (DARC-REVIEW1 C1). Any other live local
    /// Darc, e.g. one held by a running AM that may still send it to another PE, keeps every PE waiting: the
    /// consensus loop below only starts an iteration once this PE is down to `local_refs`.
    async fn block_on_outstanding(inner: DarcCommPtr<T>, state: DarcMode, local_refs: usize) {
        DarcInner::block_on_outstanding_inner(inner, state, local_refs, true).await;
    }

    /// `block_on_outstanding`; with `last_barrier` false it returns before its closing team barrier, which the
    /// caller then awaits itself (see `block_on_conversion_unreleased`).
    async fn block_on_outstanding_inner(
        inner: DarcCommPtr<T>,
        state: DarcMode,
        local_refs: usize,
        last_barrier: bool,
    ) {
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
            while inner.local_cnt.load(Ordering::SeqCst) > local_refs {
                crate::utils::yield_now().await;
            }
            // SAFETY: `index_addr` bounds-checks `my_pe` and yields the address of this PE's mode slot inside the Darc's registered allocation, which is aligned and live; `DarcMode` is `repr(u64)`, so the slot is a `u64`; the pointer comes from the allocation's address, not from a reference, and the slot is only accessed atomically.
            {
                let p = inner.mode_slice.index_addr(inner.my_pe).as_mut_ptr::<u64>();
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
                local_refs
            );

            while inner.local_cnt.load(Ordering::SeqCst) > local_refs {
                crate::utils::yield_now().await;
            }
            trace!(
                "[{:?}] finished waiting for local cnt to meet threshold: {:?} {:?} {:?} {:?}",
                std::thread::current().id(),
                barrier_id,
                inner.as_ref(),
                inner.local_cnt.load(Ordering::SeqCst),
                local_refs
            );
            join_all(inner.send_finished()).await;

            trace!(
                "[{:?}] entering initial block_on barrier() {:?}",
                std::thread::current().id(),
                inner.as_ref()
            );
            Self::wait_on_state(
                inner.clone(),
                orig_state,
                local_refs,
                config().deadlock_warning_timeout,
            )
            .await;
            // SAFETY: `inner.barrier` points to a live barrier created at Darc construction and kept until the Darc is freed.
            let barrier_fut = unsafe { inner.barrier.as_ref().unwrap().async_barrier() };
            barrier_fut.await;
            trace!(
                "[{:?}] leaving initial block_on barrier() {:?}",
                std::thread::current().id(),
                inner.as_ref()
            );

            while outstanding_refs {
                trace!(
                    "[{:?}] starting block_on loop iteration barrier_id: {:?} {:?}",
                    std::thread::current().id(),
                    barrier_id,
                    inner.as_ref()
                );
                outstanding_refs = false;
                // these hopefully all get set to non zero later otherwise we still need to wait
                // Atomic stores, not `&mut` through the shared `DarcInner`: other tasks on this PE hold the same
                // inner, and peers put into these words after the barrier below.
                for pe in 0..inner.mode_barrier_slice.len() {
                    inner
                        .mode_barrier_slice
                        .atomic_store_usize(pe, 0, Ordering::SeqCst);
                }
                let old_barrier_id = barrier_id; //we potentially will set barrier_id to 0 but want to maintiain the previously highest value
                while inner.local_cnt.load(Ordering::SeqCst) > local_refs {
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

                let old_ref_cnts = load_counts(&inner.total_ref_cnt_slice);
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
                        // SAFETY: `mode_ref_cnt_slice` holds the team's `num_pes` `usize`s at an offset padded to their
                        // alignment in the Darc allocation (laid out in `Darc::new` on every team PE, range asserted by
                        // `comm_slice_at_byte_offset`), so element `my_pe` (this PE's team rank) is in range and
                        // aligned, and the target PE comes from the team's arch. Each element has one writer (its rank)
                        // and is read with atomic loads; put by value.
                        unsafe {
                            inner.mode_ref_cnt_slice.put_unmanaged(
                                old_ref_cnts[pe],
                                send_pe,
                                inner.my_pe,
                            )
                        };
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
                for (pe, old_ref_cnt) in old_ref_cnts.iter().enumerate() {
                    outstanding_refs |= *old_ref_cnt
                        != inner
                            .total_ref_cnt_slice
                            .atomic_load_usize(pe, Ordering::SeqCst);
                    // written by peers' puts, completed before the barrier above
                    barrier_sum += inner
                        .mode_ref_cnt_slice
                        .atomic_load_usize(pe, Ordering::SeqCst);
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
                    // SAFETY: `mode_barrier_slice` holds the team's `num_pes` `usize`s at an offset padded to their
                    // alignment in the Darc allocation (laid out in `Darc::new` on every team PE, range asserted by
                    // `comm_slice_at_byte_offset`), so element `my_pe` (this PE's team rank) is in range and aligned,
                    // and the target PE comes from the team's arch. Each element has one writer (its rank) and is read
                    // with atomic loads; put by value.
                    unsafe {
                        inner
                            .mode_barrier_slice
                            .put_unmanaged(barrier_id, send_pe, inner.my_pe)
                    };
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

                // Peers' puts into these words completed before the barrier above (CORE-9: read them atomically).
                for pe in 0..inner.mode_barrier_slice.len() {
                    outstanding_refs |= inner
                        .mode_barrier_slice
                        .atomic_load_usize(pe, Ordering::SeqCst)
                        == 0;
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
            // every PE has put `state` (or is about to): waits only for the puts to land; a stall here is a lost or
            // stuck put, reported at half the deadlock timeout (where this used to start a RestartDrop round)
            Self::wait_on_state(
                inner.clone(),
                state,
                local_refs,
                config().deadlock_warning_timeout / 2.0,
            )
            .await;

            if last_barrier {
                Self::conversion_barrier(inner).await;
            }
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
        // raw count: the WeakDarcs plus 1 until the drop AM has freed the item
        write!(f, "wc: {:?} ", self.weak_local_cnt.load(Ordering::SeqCst))?;
        write!(f, "gen: {:?} ", self.generation.load(Ordering::SeqCst))?;
        write!(f, "ref_cnt: {:?} ", load_counts(&self.ref_cnt_slice))?;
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
            TeamAndItem::NonTeam(team_darc, _) => team_darc,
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
    /// The returned handle refers to the item as it is now: if the item is later converted (for example by
    /// [`Darc::into_localrw`]), or a conversion is already waiting for this Darc to be dropped, it will no longer
    /// upgrade (see [`WeakDarc::upgrade`]).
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
        // one `inner()` (it resolves the allocation's address through `CommAlloc`), not one per field
        let inner = the_darc.inner();
        // `the_darc` is a live `Darc<T>`, so no conversion can have completed since its item was put in place: the
        // value read is that item's (even) generation, or that plus one if a conversion has started and is waiting
        // for `the_darc` to go away, in which case the odd value makes this handle never upgrade. Read before the
        // weak count is raised: the order does not matter (the weak count is not part of the conversion's
        // protocol), and a load right after the locked increment of the same cache line measured ~14 ns slower.
        // SeqCst like the other generation accesses (a plain load on x86).
        let generation = inner.generation.load(Ordering::SeqCst);
        inner.weak_local_cnt.fetch_add(1, Ordering::SeqCst);

        WeakDarc {
            inner: the_darc.inner.clone(),
            src_pe: the_darc.src_pe,
            generation,
        }
    }

    pub(crate) fn darc_addr(&self) -> usize {
        self.inner.addr().into()
    }

    #[lamellar_prof::prof]
    pub(crate) async fn into_inner(self) -> T {
        // two local references remain: this handle, and the clone of the team Darc that `block_on_outstanding` holds,
        // which is this same Darc (the only caller is world teardown, on the world team's Darc)
        DarcInner::block_on_outstanding(self.inner.clone(), DarcMode::Dropped, 2).await;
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
        // as the Drop path does: this Darc is gone on this PE, so stop resolving handles to it before its allocation
        // is released. (The Drop path's `weak_local_cnt` hand-off is not needed here: the only caller is world
        // teardown, on the world team's Darc, of which the runtime never makes a WeakDarc and users cannot.)
        LIVE_DARCS.write().remove(&this.inner().uid);
        {
            // SAFETY: `this` is ManuallyDrop and never used again, so moving the DarcCommPtr out of it leaves exactly
            // one owner; dropping it at the end of this scope releases the allocation.
            let darc_comm_ptr = unsafe { std::ptr::read(&raw const this.inner) };
            // SAFETY: `as_ptr` only casts the allocation's address; the read below justifies its use.
            let inner_ptr = unsafe { darc_comm_ptr.alloc.as_ptr::<DarcInner<T>>() };
            // SAFETY: the allocation starts with the initialized DarcInner and is still live; moving it out lets its
            // CommSlice fields drop (before `darc_comm_ptr`, declared earlier, frees the allocation), and the bytes left
            // in the allocation are never used again.
            let _darc_inner = unsafe { std::ptr::read(inner_ptr) };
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

    /// The number of handles to this Darc on this PE (TEAM-DROP-WARN1: what the world's drop waits on).
    pub(crate) fn local_handles(&self) -> usize {
        self.inner().local_cnt.load(Ordering::SeqCst)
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
            // SAFETY: the allocation is locally owned; only its address is recorded.
            let addr = unsafe { a.as_mut_ptr::<u8>() } as usize;
            LIVE_DARCS.write().insert(
                uid,
                LiveDarc {
                    addr,
                    types: vec![DarcItemType::of::<T>()],
                },
            );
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
        // (scoped so the raw pointers are not held across the awaits below, which would make the future !Send)
        {
            // SAFETY: `as_mut_ptr` only casts the allocation's address; the write below justifies its use.
            let darc_temp_ptr = unsafe { darc_alloc.as_mut_ptr::<DarcInner<T>>() };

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
            let ref_cnt_slice = darc_alloc.comm_slice_at_byte_offset(ref_cnt_offset, num_pes);
            let total_ref_cnt_slice =
                darc_alloc.comm_slice_at_byte_offset(total_ref_cnt_offset, num_pes);
            let mode_slice = darc_alloc.comm_slice_at_byte_offset(mode_offset, num_pes);
            let mode_ref_cnt_slice =
                darc_alloc.comm_slice_at_byte_offset(mode_ref_cnt_offset, num_pes);
            let mode_barrier_slice =
                darc_alloc.comm_slice_at_byte_offset(mode_barrier_offset, num_pes);
            trace!(
                "slice paddings: ref_cnt {:?} total_ref_cnt {:?} mode {:?} mode_ref_cnt {:?} mode_barrier {:?}",
                calc_padding(ref_cnt_slice.usize_addr(), std::mem::align_of::<usize>()),
                calc_padding(
                    total_ref_cnt_slice.usize_addr(),
                    std::mem::align_of::<usize>()
                ),
                calc_padding(mode_slice.usize_addr(), std::mem::align_of::<DarcMode>()),
                calc_padding(
                    mode_ref_cnt_slice.usize_addr(),
                    std::mem::align_of::<usize>()
                ),
                calc_padding(
                    mode_barrier_slice.usize_addr(),
                    std::mem::align_of::<usize>()
                ),
            );
            let darc_inner = DarcInner {
                team,
                uid,
                item,
                id: DARC_ID.fetch_add(1, Ordering::Relaxed),
                my_pe,
                num_pes,
                local_cnt: AtomicUsize::new(1),
                total_local_cnt: AtomicUsize::new(1),
                weak_local_cnt: AtomicUsize::new(1), // the strong side's implicit reference
                generation: AtomicUsize::new(0),
                dist_cnt: AtomicUsize::new(0),
                total_dist_cnt: AtomicUsize::new(0),
                ref_cnt_slice,
                total_ref_cnt_slice,
                mode_slice,
                mode_ref_cnt_slice,
                mode_barrier_slice,
                barrier: barrier_ptr,
                am_counters: am_counters_ptr,
                drop: custom_drop,
                valid: AtomicBool::new(true),
            };
            // SAFETY: `darc_alloc` is a fresh allocation of `size >= size_of::<DarcInner<T>>()` bytes aligned to
            // `align_of::<DarcInner<T>>()`, not yet visible to any other thread or PE, so writing the complete header
            // without reading or dropping the uninitialized bytes is valid.
            unsafe { darc_temp_ptr.write(darc_inner) };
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

    /// `DarcInner::block_on_outstanding` for this handle plus `extra_cnt` other local references the caller holds.
    pub(crate) async fn block_on_outstanding(self, state: DarcMode, extra_cnt: usize) {
        DarcInner::block_on_outstanding(self.inner.clone(), state, 1 + extra_cnt).await;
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
    /// A [`WeakDarc`] to the item taken before (or while) this conversion runs stops upgrading:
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
    /// let five_handle = Darc::new(&world,5);
    /// let five_as_localdarc = world.block_on(async move {
    ///     let five = five_handle.await.expect("PE in world team");
    ///     five.into_localrw().await
    /// });
    /// ```
    pub fn into_localrw(self) -> IntoLocalRwDarcHandle<T> {
        live_darc_allow_type::<Arc<async_lock::RwLock<T>>>(self.inner().uid);
        let inner = self.inner.clone();
        let team = self.inner().darc_rt_team();
        IntoLocalRwDarcHandle {
            darc: self.into(),
            team,
            launched: false,
            outstanding_future: Box::pin(async move {
                DarcInner::block_on_conversion(inner, DarcMode::LocalRw).await;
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
    /// A [`WeakDarc`] to the item taken before (or while) this conversion runs stops upgrading:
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
    /// let five = Darc::new(&world,5).block().expect("PE in world team");
    /// let five_as_globaldarc = five.into_globalrw().block();
    /// ```
    pub fn into_globalrw(self) -> IntoGlobalRwDarcHandle<T> {
        live_darc_allow_type::<crate::darc::global_rw_darc::DistRwLock<T>>(self.inner().uid);
        let inner = self.inner.clone();
        let team = self.inner().darc_rt_team();
        IntoGlobalRwDarcHandle {
            darc: self.into(),
            team,
            launched: false,
            outstanding_future: Box::pin(async move {
                DarcInner::block_on_conversion_unreleased(inner, DarcMode::GlobalRw).await;
            }),
            converted: None,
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
        let rdma = team.lamellae.comm();
        for pe in team.arch.team_iter() {
            if pe == team.world_pe {
                // `set_dropping` already stored Dropping in this PE's own slot, atomically (another thread may update
                // the slot at the same time, so it must not be written by a put, a plain copy on local and shmem)
                continue;
            }
            let dropping = DarcMode::Dropping;
            trace!(
                "[{:?}] putting dropping to pe {:?} at offset {:?} mode_slice ptr: {:?}",
                std::thread::current().id(),
                pe,
                $inner.my_pe,
                $inner.mode_slice.as_ptr()
            );
            // SAFETY: `mode_slice` holds the team's `num_pes` `DarcMode`s at an offset padded to their alignment in the
            // Darc allocation (laid out in `Darc::new` on every team PE, range asserted by `comm_slice_at_byte_offset`),
            // so element `my_pe` (this PE's team rank) is in range and aligned, and the target PE comes from the team's
            // arch. Each element has one writer PE (its rank), whose own threads write it atomically; put by value.
            unsafe { $inner.mode_slice.put_unmanaged::<DarcMode>(dropping, pe, $inner.my_pe) };
        }
        // Complete the puts on this thread, as `broadcast_state` does (DARC-REVIEW1 C7): on a backend whose
        // completions are per thread they were otherwise only completed whenever this thread next made progress,
        // which a user thread may never do, while the other PEs' drop AMs wait for this mode word.
        if $inner.num_pes > 1 {
            rdma.thread_wait();
        }
        team.team_counters.inc_outstanding(1);
        team.world_counters.inc_outstanding(1); //ensure we don't trigger any warnings in wait all
        let am = team.exec_am_local(DroppedWaitAM {
            inner: $inner_ptr.erase(),
            my_pe: $inner.my_pe,
            num_pes: $inner.num_pes,
            team: team.clone(),
            item_ops: DarcItemOps::of::<T>(),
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
            if (0..inner.ref_cnt_slice.len())
                .any(|pe| inner.ref_cnt_slice.atomic_load_usize(pe, Ordering::SeqCst) > 0)
            {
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

// The drop AM is not generic over the Darc's `T` (BE-DARC2): it holds the allocation as `DarcCommPtr<()>` and reaches
// the `T`-specific steps (drop hook, freeing the item, releasing the header) through `DarcItemOps`, fn pointers
// monomorphized for `T` where the AM is built (`Drop for Darc<T>`). So it is `Send`/`Sync` by its fields, and
// `DarcCommPtr<T>` can carry the `T: Send + Sync` bound.
//
// Reading the `T`-independent fields through `DarcCommPtr<()>` (a `&DarcInner<()>` over a `DarcInner<T>`) is sound
// because `DarcInner` is `#[repr(C)]` and `T` occurs only in `item: *const T` and `drop: Option<fn(&mut T) -> bool>`,
// which have the same size and alignment for every (sized) `T`; so every field has the same offset and type in
// `DarcInner<T>` and `DarcInner<()>`. The AM never reads `item`'s pointee or calls `drop` through the `()` view; only
// `DarcItemOps` does, through the real type. (The runtime already reads Darc headers as `DarcInner<()>` elsewhere,
// e.g. `FinishedAm`.)
#[lamellar_impl::AmLocalDataRT]
struct DroppedWaitAM {
    inner: DarcCommPtr<()>,
    my_pe: usize,
    num_pes: usize,
    team: Darc<LamellarTeamRT>, //we include this to insure the team isnt dropped until the darc has been fully dropped across the system.
    item_ops: DarcItemOps,
}

/// The `T`-specific steps of freeing a Darc's allocation, as fn pointers for the Darc's `T` (see `DroppedWaitAM`).
///
/// Each fn must be called with the erased `DarcCommPtr<()>` of a live `DarcInner<T>` allocation for the same `T` that
/// `DarcItemOps::of::<T>` was called with, after every local and remote reference is gone: `run_drop_hook` and
/// `free_item` by the drop AM, `drop_header` through `release_darc_header` (the drop AM or the last WeakDarc).
#[derive(Clone, Copy, Debug)]
struct DarcItemOps {
    /// Calls the item's drop hook once if it has one: `None` if there is no hook, else whether the hook is done.
    run_drop_hook: unsafe fn(&DarcCommPtr<()>) -> Option<bool>,
    /// Drops the boxed item.
    free_item: unsafe fn(&DarcCommPtr<()>),
    /// Moves the `DarcInner<T>` header out of the allocation and drops it (releasing its CommSlices).
    drop_header: unsafe fn(&DarcCommPtr<()>),
}

impl DarcItemOps {
    fn of<T: 'static>() -> Self {
        DarcItemOps {
            run_drop_hook: darc_run_drop_hook::<T>,
            free_item: darc_free_item::<T>,
            drop_header: darc_drop_header::<T>,
        }
    }
}

/// # Safety
/// `inner` is the erased pointer of a live `DarcInner<T>` allocation, and no other reference to its item exists.
unsafe fn darc_run_drop_hook<T: 'static>(inner: &DarcCommPtr<()>) -> Option<bool> {
    // SAFETY: the allocation holds a `DarcInner<T>` for this `T` (caller contract), live while `inner` exists.
    let inner: &DarcInner<T> = unsafe { &*inner.as_ptr().cast::<DarcInner<T>>() };
    let my_drop = inner.drop?;
    // SAFETY: every local and remote reference is gone (caller contract), so this is the only access to the item,
    // which `item` points to until the Box is reclaimed by `darc_free_item`.
    Some(my_drop(unsafe { &mut *inner.item.cast_mut() }))
}

/// # Safety
/// As `darc_run_drop_hook`; called once per allocation, after the drop hook is done.
unsafe fn darc_free_item<T: 'static>(inner: &DarcCommPtr<()>) {
    // SAFETY: the allocation holds a `DarcInner<T>` for this `T` (caller contract), live while `inner` exists.
    let inner: &DarcInner<T> = unsafe { &*inner.as_ptr().cast::<DarcInner<T>>() };
    // SAFETY: `item` came from `Box::into_raw` in the constructor and is reclaimed only here (Drop path) or in
    // `into_inner`, which consumes the Darc instead of dropping it.
    let _ = unsafe { Box::from_raw(inner.item.cast_mut()) };
}

/// # Safety
/// As `darc_run_drop_hook`, and also no WeakDarc remains; called once per allocation (by `release_darc_header`), after
/// the item is freed. Afterwards only the header's plain fields (`team`, `uid`) may be read from the allocation.
unsafe fn darc_drop_header<T: 'static>(inner: &DarcCommPtr<()>) {
    let inner_ptr = inner.as_ptr().cast::<DarcInner<T>>();
    // SAFETY: the allocation starts with the initialized DarcInner<T> and stays live until `inner` drops; the
    // moved-out copy is dropped at once (releasing its CommSlices), and afterwards only its plain fields (`team`,
    // `uid`) are read from the allocation.
    drop(unsafe { std::ptr::read(inner_ptr) });
}

/// The last step of freeing a Darc on this PE, run exactly once by whichever of the drop AM or the last `WeakDarc`
/// takes `weak_local_cnt` to zero: drops the header (releasing its CommSlices) and then returns the team reference
/// the header took in the constructor.
///
/// Ownership: the header lives in the Darc's own registered allocation, which every `DarcCommPtr` (the AM's, each
/// WeakDarc's, each CommSlice) keeps alive through its `Arc<CommAllocInner>`, so it is valid for as long as the
/// caller's `inner`. The team reference is held until this runs, so the team (and, for the world team, world
/// teardown, which waits for the world team's references in `into_inner`) outlives every WeakDarc: a WeakDarc can
/// never read or free into a torn-down lamellae allocation.
///
/// # Safety
/// `inner` is this allocation (erased), `weak_local_cnt` has just been taken to zero by the caller (so no Darc or
/// WeakDarc to it remains on this PE and the item is already freed), and `drop_header` is `darc_drop_header::<T>`
/// for the allocation's `T`.
unsafe fn release_darc_header(inner: &DarcCommPtr<()>, drop_header: unsafe fn(&DarcCommPtr<()>)) {
    let team = inner.team;
    // SAFETY: caller contract: the item is freed and this is the one release, so the header is moved out once, here;
    // afterwards nothing reads it.
    unsafe { drop_header(inner) };
    trace!("after darc_temp {:?}", team);
    // SAFETY: `team` points to the live team DarcInner (this header's reference keeps it alive until now), and this
    // returns the reference count taken by `into_raw` in the constructor, once.
    unsafe { Darc::team_from_raw(team) };
    trace!("after team from raw {:?}", team);
}

impl std::fmt::Debug for DroppedWaitAM {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // write!(f, "DroppedWaitAM {{ inner_addr: {:?}, mode_addr: {:?}, my_pe: {:?}, num_pes: {:?}, team: {:?} }}", self.inner.addr(), self.inner.mode_slice, self.my_pe, self.num_pes, self.team)
        write!(
            f,
            "DroppedWaitAM {{ inner: {:?}, my_pe: {:?}, num_pes: {:?}, team: {:?} }}",
            self.inner, self.my_pe, self.num_pes, self.team
        )
    }
}

pub(crate) struct DarcCommPtr<T> {
    alloc: CommAlloc,
    _phantom: std::marker::PhantomData<DarcInner<T>>,
}
impl<T> std::fmt::Debug for DarcCommPtr<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DarcCommPtr {{ alloc: {:?} }}", self.alloc)
    }
}

// SAFETY: a DarcCommPtr is the registered allocation holding a `DarcInner<T>` (an `Arc`'d `CommAllocInner`) and gives
// out only `&DarcInner<T>` (there is no `DerefMut`), through which the item is reached as `&T` on whichever thread
// holds the pointer; so, like `Arc<T>`, it is sound to move or share only when `T: Send + Sync` (BE-DARC2). The drop
// path, whose `T` is unbounded, uses the erased `DarcCommPtr<()>` instead (see `DroppedWaitAM`).
unsafe impl<T: Send + Sync> Send for DarcCommPtr<T> {}
// SAFETY: see the `Send` impl above.
unsafe impl<T: Send + Sync> Sync for DarcCommPtr<T> {}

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

    /// The same allocation, typed as `DarcCommPtr<()>`, for the `T`-independent drop path (see `DroppedWaitAM`).
    fn erase(self) -> DarcCommPtr<()> {
        DarcCommPtr {
            alloc: self.alloc,
            _phantom: std::marker::PhantomData,
        }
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

#[lamellar_impl::rt_am_local]
impl LamellarAM for DroppedWaitAM {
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
        // The local references that remain during the consensus: none for an ordinary Darc (this AM holds only the
        // erased pointer), and for a team Darc, which points to itself, the ones above plus the `team` clone that
        // `block_on_outstanding` holds (DARC-REVIEW1 C1: this used to be `1 + extra_cnt` for every Darc, so a PE whose
        // last reference was inside a running AM agreed the Darc was unused, and the others freed it under that AM).
        let local_refs = if is_world_team { extra_cnt + 1 } else { 0 };

        let block_on_fut =
            { DarcInner::block_on_outstanding(self.inner.clone(), DarcMode::Dropped, local_refs) };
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
                        self.inner.dist_cnt.load(Ordering::SeqCst),
                        load_counts(&self.inner.ref_cnt_slice),
                        config().deadlock_warning_timeout,
                        std::backtrace::Backtrace::capture()
                    );
                    timeout = std::time::Instant::now();
                }
            }
        }
        trace!("after DarcMode::Dropped");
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
                    self.inner.dist_cnt.load(Ordering::SeqCst),
                    load_counts(&self.inner.ref_cnt_slice),
                    config().deadlock_warning_timeout,
                    std::backtrace::Backtrace::capture()
                );
                timeout = std::time::Instant::now();
            }
            crate::utils::yield_now().await;
        }

        trace!("going to drop object");

        let ops = self.item_ops;
        // SAFETY: `ops` was built for this allocation's `T` in `Drop for Darc<T>` and `self.inner` is that allocation;
        // every local and remote reference is gone (checked above), so this is the only access to the item.
        if let Some(mut dropped_done) = unsafe { (ops.run_drop_hook)(&self.inner) } {
            crate::utils::yield_now().await;
            while !dropped_done {
                // SAFETY: as above.
                dropped_done = unsafe { (ops.run_drop_hook)(&self.inner) }.unwrap_or(true);
                if !dropped_done
                    && timeout.elapsed().as_secs_f64() > config().deadlock_warning_timeout
                {
                    println!(
                        "[{:?}][WARNING] -- Potential deadlock detected when trying to free distributed object.\n\
                        The runtime is currently waiting for the object's drop hook to report that it is done.\n\
                        the deadlock timeout can be set via the LAMELLAR_DEADLOCK_WARNING_TIMEOUT environment variable, the current timeout is {} seconds\n\
                        To view backtrace set RUST_LIB_BACKTRACE=1\n\
                        {}",
                        std::thread::current().id(),
                        config().deadlock_warning_timeout,
                        std::backtrace::Backtrace::capture()
                    );
                    timeout = std::time::Instant::now();
                }
                crate::utils::yield_now().await;
            }
        }

        // SAFETY: as above; the drop hook is done, and the item is freed once, here.
        unsafe { (ops.free_item)(&self.inner) };

        trace!("afterdrop object");

        // The item is gone; release what no WeakDarc can reach. A WeakDarc only reads the header's counters and `valid`
        // (false since above, so `upgrade` returns None), never the barrier, the AM counters or LIVE_DARCS.
        // SAFETY: the DarcInner's own reference from `Arc::into_raw` in the constructor, reclaimed once here.
        let _am_counters = unsafe { Arc::from_raw(self.inner.am_counters) };
        // SAFETY: `barrier` came from `Box::into_raw` in the constructor and is reclaimed once here.
        let _barrier = unsafe { Box::from_raw(self.inner.barrier) };
        // this Darc is gone on this PE: stop resolving handles to it (every PE is in Dropped mode and no remote
        // reference is left, so no handle to it can still arrive)
        LIVE_DARCS.write().remove(&self.inner.uid);

        // Give up the strong side's implicit weak reference instead of waiting for the WeakDarcs (DARC-WAIT1): this AM
        // is counted by wait_all, so waiting here kept wait_all from returning while a WeakDarc was alive. Whoever
        // takes the count to zero, this AM or the last `WeakDarc::drop`, releases the header and the team reference.
        if self.inner.weak_local_cnt.fetch_sub(1, Ordering::SeqCst) == 1 {
            // SAFETY: the count reached zero here, so no WeakDarc is left and none can be made (see `WeakDarc::drop`):
            // this is the one release. `ops.drop_header` was built for this allocation's `T`.
            unsafe { release_darc_header(&self.inner, ops.drop_header) };
        }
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
    /// # Panics
    /// If the handle refers to a Darc whose item type on this PE is not `T` (H-2).
    fn from(ndarc: __NetworkDarc) -> Self {
        Darc::from_network_darc(ndarc, true).unwrap_or_else(|e| darc_type_mismatch(e))
    }
}

impl __NetworkDarc {
    /// Accounts for a Darc handle in an AM result that the runtime discards without decoding (the request's handle
    /// was dropped before the result arrived): the reference the sender counted for it is recorded as received from
    /// the sender and released at once, as if a Darc had been decoded from it and dropped.
    ///
    /// Done on the counts directly (DARC-REVIEW1 C3): this used to decode the handle as a `Darc<()>` and drop it, and
    /// that drop, when it was the last local reference, could win the race with a concurrent drop of the real Darc
    /// and launch the drop AM with the item operations of `()` (the item then leaked without its destructor).
    ///
    /// The remote reference goes in before the local count is read, and `Drop for Darc` takes the local count down
    /// before reading the remote ones (all SeqCst), so either this sees no local Darc and reports the reference
    /// finished here, or the drop of the last local Darc (or the drop AM's waits) reports it.
    pub(crate) fn release_unclaimed(self) {
        let inner: DarcCommPtr<()> = DarcCommPtr {
            alloc: Darc::<()>::network_darc_alloc(&self, false)
                .unwrap_or_else(|e| darc_type_mismatch(e)),
            _phantom: PhantomData,
        };
        // a change the drop consensus must see, as for a decoded Darc
        inner.total_local_cnt.fetch_add(1, Ordering::SeqCst);
        inner.inc_pe_ref_count(self.orig_team_pe, 1);
        if inner.local_cnt.load(Ordering::SeqCst) == 0 {
            // `DarcInner<()>` view of the header: `send_finished` reads only `T`-independent fields (see `DroppedWaitAM`)
            inner.send_finished();
        }
    }
}

#[lamellar_prof::prof]
impl<T> Darc<T> {
    /// Resolves a received handle. With `check_type` it fails, before touching any count, when the Darc's item
    /// type on this PE is not `T`; the serde impls report that as a deserialization error, `From` panics.
    pub(crate) fn from_network_darc(
        ndarc: __NetworkDarc,
        check_type: bool,
    ) -> Result<Self, DarcTypeMismatch> {
        let alloc = Self::network_darc_alloc(&ndarc, check_type)?;
        trace!("found alloc: {:?}", alloc);
        let inner = DarcCommPtr {
            alloc,
            _phantom: PhantomData,
        };
        trace!("inner: {:?}", inner.as_ref());
        // The local count before the remote reference (DARC-REVIEW1 C1). This is the second half of the C1 fix and
        // is needed on its own, besides the exact count in `block_on_outstanding`: with the remote reference first,
        // a drop-consensus iteration can see it, repeat, and report it finished (`send_finished` sees no local
        // Darc) while the `local_cnt` increment lands after the next count wait but before the snapshot, so the
        // consensus ends with this Darc alive and it can later be sent to a PE that has freed it.
        inner.local_cnt.fetch_add(1, Ordering::SeqCst);
        let id = inner.total_local_cnt.fetch_add(1, Ordering::SeqCst);
        inner.inc_pe_ref_count(ndarc.orig_team_pe, 1);
        trace!(target:"darc_clone","darc from network darc id: {} {:?}", id, inner.as_ref());

        Ok(Darc {
            inner,
            src_pe: ndarc.orig_team_pe,
            id,
        })
    }

    /// The local allocation of the Darc a received handle refers to. With `check_type` it fails when the Darc's item
    /// type on this PE is not `T`. Touches no count.
    fn network_darc_alloc(
        ndarc: &__NetworkDarc,
        check_type: bool,
    ) -> Result<CommAlloc, DarcTypeMismatch> {
        if let Some(lamellae) = LAMELLAES.read().get(&ndarc.backend) {
            trace!(target: "lamellae_debug", "creating darc from network darc lamellae cnt: {:?} ", Arc::strong_count(lamellae));
            // resolve by identity: the sender's address alone can match a stale table entry (see `LIVE_DARCS`)
            let live = {
                let live_darcs = LIVE_DARCS.read();
                match live_darcs.get(&ndarc.uid) {
                    Some(entry) => {
                        if check_type {
                            let requested = DarcItemType::of::<T>();
                            if !entry.types.iter().any(|t| t.same(&requested)) {
                                return Err(DarcTypeMismatch {
                                    requested,
                                    have: entry.types.clone(),
                                    from_pe: ndarc.orig_world_pe,
                                });
                            }
                        }
                        Some(entry.addr)
                    }
                    None => None,
                }
            };
            // Every Darc, team Darcs included, is registered on every member PE before `Darc::new` returns on any of
            // them (its closing barrier), and stays registered until it is freed on this PE, which every PE agrees to
            // only when no reference is left anywhere. So a handle that is not registered here refers to a Darc this
            // PE has already freed (a protocol bug), or to none at all. This used to fall back to translating the
            // sender's address, which resolved such a handle to whatever now lives at that address (DARC-REVIEW1 C2).
            let local_addr = match live {
                Some(addr) => CommAllocAddr(addr),
                None => panic!(
                    "a Darc handle (uid {:?}) sent by PE {} arrived on PE {} after that Darc was freed here, or it was \
                     never a Darc of this world; this is a bug in the Darc reference counting, please report it",
                    ndarc.uid,
                    ndarc.orig_world_pe,
                    lamellae.comm().my_pe()
                ),
            };
            Ok(lamellae
                .comm()
                .get_alloc_cloned(local_addr)
                .expect("alloc should be valid on remote PE"))
        } else {
            println!(
                "ndarc: 0x{:x} {:?} {:?} {:?} ",
                ndarc.inner_addr, ndarc.backend, ndarc.orig_world_pe, ndarc.orig_team_pe
            );
            panic!("unexepected lamellae backend {:?}", ndarc.backend);
        }
    }
}
