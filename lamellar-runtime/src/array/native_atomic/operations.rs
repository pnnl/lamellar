#![deny(unsafe_op_in_unsafe_fn)]
use crate::array::native_atomic::*;
use crate::array::operations::read_only::LocalReadOnlyOps;
// use crate::array::native_atomic::rdma::atomic_store;
// use crate::array::operations::handle::{ArrayFetchOpHandle, BatchOpState, FetchOpState};
use crate::array::*;
// use std::collections::VecDeque;

use std::sync::atomic::{
    AtomicI8, AtomicI16, AtomicI32, AtomicI64, AtomicIsize, AtomicU8, AtomicU16, AtomicU32,
    AtomicU64, AtomicUsize,
};

/// The one compare-exchange-within-epsilon algorithm, shared by every path that offers the operation on a
/// native atomic element: the batch operations below, the element handles in `native_atomic.rs` and
/// `network_atomic.rs`, and the iterator elements in both `iteration.rs` files.
///
/// Semantics, matching the documented contract of every `compare_exchange_epsilon` and the locked
/// (`GenericAtomicArray`) implementation: if the stored value is within `eps` of `current` - strictly,
/// `|stored - current| < eps` - replace it with `new` and return `Ok(stored)`; otherwise leave it and return
/// `Err(stored)`. So `eps <= 0` never swaps, not even on an exact match (the generic array behaves the same
/// way), and a caller who wants an exact compare-and-swap uses `compare_exchange`.
///
/// The distance is the unsigned `abs_diff`, compared against `eps` converted to the same unsigned type, so for
/// signed types a difference of 2^(bits-1) or more is correctly "far" rather than wrapping negative and passing
/// `< eps` (review finding ARR-10). A negative `eps` converts to 0 and therefore never matches.
///
/// The retry loop compares against the value it has *just observed*, never against the caller's `current`.
/// A CAS against `current` can only succeed when the stored value equals `current` exactly, so a value that is
/// within epsilon but not equal makes it fail forever (review finding ARR-7). Each copy of this loop used to be
/// written out by hand per type; the batch copies had been fixed and the element copies had not.
pub(crate) trait EpsilonCompareExchange: Sized + Copy {
    type Atomic;
    /// The unsigned type of the same width (`u8` for `i8` and `u8`, ...).
    type Distance: PartialOrd;
    /// `|self - other|` as the unsigned type; never overflows.
    fn distance(self, other: Self) -> Self::Distance;
    /// `self` as a distance: unsigned values unchanged, negative values clamp to 0.
    fn as_distance(self) -> Self::Distance;
    /// `Atomic::load(SeqCst)`.
    fn load(a: &Self::Atomic) -> Self;
    /// `Atomic::compare_exchange(current, new, SeqCst, SeqCst)`.
    fn compare_exchange(a: &Self::Atomic, current: Self, new: Self) -> Result<Self, Self>;
}

/// See [`EpsilonCompareExchange`]. `a` is the element; `current`, `new` and `eps` are the caller's values.
pub(crate) fn compare_exchange_epsilon<V: EpsilonCompareExchange>(
    a: &V::Atomic,
    current: V,
    new: V,
    eps: V,
) -> Result<V, V> {
    let eps = eps.as_distance();
    let mut observed = V::load(a);
    // Retry against each newly observed value for as long as it stays within epsilon of `current`.
    while observed.distance(current) < eps {
        match V::compare_exchange(a, observed, new) {
            Ok(stored) => return Ok(stored),
            Err(stored) => {
                std::thread::yield_now();
                observed = stored;
            }
        }
    }
    Err(observed)
}

macro_rules! impl_epsilon_compare_exchange {
    ($($t:ty => ($at:ty, $ut:ty)),* $(,)?) => {$(
        impl EpsilonCompareExchange for $t {
            type Atomic = $at;
            type Distance = $ut;
            #[inline]
            fn distance(self, other: Self) -> $ut {
                self.abs_diff(other)
            }
            #[inline]
            fn as_distance(self) -> $ut {
                // Lossless for unsigned types; for signed types a negative epsilon becomes 0 ("never").
                <$ut>::try_from(self).unwrap_or(0)
            }
            #[inline]
            fn load(a: &$at) -> Self {
                a.load(Ordering::SeqCst)
            }
            #[inline]
            fn compare_exchange(a: &$at, current: Self, new: Self) -> Result<Self, Self> {
                a.compare_exchange(current, new, Ordering::SeqCst, Ordering::SeqCst)
            }
        }
    )*};
}

impl_epsilon_compare_exchange!(
    u8 => (AtomicU8, u8), u16 => (AtomicU16, u16), u32 => (AtomicU32, u32), u64 => (AtomicU64, u64),
    usize => (AtomicUsize, usize),
    i8 => (AtomicI8, u8), i16 => (AtomicI16, u16), i32 => (AtomicI32, u32), i64 => (AtomicI64, u64),
    isize => (AtomicIsize, usize),
);

impl<T: ElementOps + 'static> ReadOnlyOps<T> for NativeAtomicArray<T> {
    // fn load<'a>(&self, index: usize) -> ArrayFetchOpHandle<T> {
    //     if self.array.team_rt().lamellae.atomic_avail::<T>() {
    //         let buf: OneSidedMemoryRegion<T> = self.array.team_rt().alloc_one_sided_mem_region(1);
    //         self.network_iatomic_load(index, &buf);
    //         let team = self.team_rt();
    //         team.inc_outstanding(1);
    //         let task = self.spawn(async move {
    //             // team.lamellae.comm().wait();
    //             team.dec_outstanding(1);
    //             vec![unsafe { buf.as_slice().unwrap()[0] }]
    //         });

    //         ArrayFetchOpHandle {
    //             array: self.clone().into(),
    //             state: FetchOpState::Launched(task),
    //         }
    //     } else {
    //         let dummy_val = self.array.dummy_val(); //we dont actually do anything with this except satisfy apis;
    //         self.array
    //             .initiate_batch_fetch_op_2(dummy_val, index, ArrayOpCmd::Load, self.clone().into())
    //             .into()
    //     }
    // }
}

impl<T: ElementOps + 'static> AccessOps<T> for NativeAtomicArray<T> {
    // fn store<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
    //     // println!("in native atomic store");
    //     if self.array.team_rt().lamellae.atomic_avail::<T>() {
    //         // println!("performing network atomic");
    //         self.network_atomic_store(index, val);
    //         let mut req = VecDeque::new();
    //         let team = self.team_rt();
    //         team.inc_outstanding(1);
    //         let task = self.spawn(async move {
    //             team.lamellae.comm().wait();
    //             team.dec_outstanding(1);
    //         });
    //         req.push_back((task, vec![index]));
    //         ArrayOpHandle<T> {
    //             array: self.clone().into(),
    //             state: BatchOpState::Launched(req),
    //         }
    //     } else {
    //         // println!("performing am atomic");
    //         self.array
    //             .initiate_batch_op(val, index, ArrayOpCmd::Store, self.clone().into())
    //             .into()
    //     }
    // }
}

impl<T: ElementArithmeticOps + 'static> ArithmeticOps<T> for NativeAtomicArray<T> {}

impl<T: ElementBitWiseOps + 'static> BitWiseOps<T> for NativeAtomicArray<T> {}

impl<T: ElementMinMaxOps + 'static> MinMaxOps<T> for NativeAtomicArray<T> {}

impl<T: ElementShiftOps + 'static> ShiftOps<T> for NativeAtomicArray<T> {}

impl<T: ElementCompareEqOps + 'static> CompareExchangeOps<T> for NativeAtomicArray<T> {}

impl<T: ElementComparePartialEqOps + 'static> CompareExchangeEpsilonOps<T>
    for NativeAtomicArray<T>
{
}

/// # Safety
///
/// For every method, `val`, `res`, `current` and `eps` must each point to a valid, properly
/// aligned value of the matching atomic's integer type (reinterpreted as `T`); `res` must
/// also be valid for writes.
trait NativeAtomicOps<T, A> {
    unsafe fn local_load(&self, _val: *const T, res: *mut T);
    unsafe fn local_store(&self, val: *const T, _res: *mut T);
    unsafe fn local_swap(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_add(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_sub(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_mul(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_div(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_rem(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_bit_and(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_bit_or(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_bit_xor(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_shl(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_shr(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_min(&self, val: *const T, res: *mut T);
    unsafe fn local_fetch_max(&self, val: *const T, res: *mut T);
    unsafe fn local_compare_exchange(&self, val: *const T, res: *mut T, current: *const T) -> bool;
    unsafe fn local_compare_exchange_epsilon(
        &self,
        val: *const T,
        res: *mut T,
        current: *const T,
        eps: *const T,
    ) -> bool;
}

macro_rules! ImplNativeAtomicOps {
    ($t:ty,$at:ty) => {
        impl<T: Dist> NativeAtomicOps<T, $at> for $at {
            unsafe fn local_load(&self, _val: *const T, res: *mut T) {
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&self.load(Ordering::SeqCst)).cast::<T>());
                }
            }
            unsafe fn local_store(&self, val: *const T, _res: *mut T) {
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                self.store(unsafe { *val.cast::<$t>() }, Ordering::SeqCst);
            }
            unsafe fn local_swap(&self, val: *const T, res: *mut T) {
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let old = self.update(Ordering::SeqCst, Ordering::SeqCst, |_| val_t);
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                }
            }
            unsafe fn local_fetch_add(&self, val: *const T, res: *mut T) {
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(
                        &self.fetch_add(*val.cast::<$t>(), Ordering::SeqCst),
                    )
                    .cast::<T>());
                }
            }
            unsafe fn local_fetch_sub(&self, val: *const T, res: *mut T) {
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(
                        &self.fetch_sub(*val.cast::<$t>(), Ordering::SeqCst),
                    )
                    .cast::<T>());
                }
            }
            unsafe fn local_fetch_mul(&self, val: *const T, res: *mut T) {
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old.wrapping_mul(val_t);
                while self
                    .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old.wrapping_mul(val_t);
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                }
            }
            unsafe fn local_fetch_div(&self, val: *const T, res: *mut T) {
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old / val_t;
                while self
                    .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old / val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                }
            }
            unsafe fn local_fetch_rem(&self, val: *const T, res: *mut T) {
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old % val_t;
                while self
                    .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old % val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                }
            }
            unsafe fn local_fetch_bit_and(&self, val: *const T, res: *mut T) {
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old & val_t;
                while self
                    .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old & val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                }
            }
            unsafe fn local_fetch_bit_or(&self, val: *const T, res: *mut T) {
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old | val_t;
                while self
                    .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old | val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                }
            }
            unsafe fn local_fetch_bit_xor(&self, val: *const T, res: *mut T) {
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old ^ val_t;
                while self
                    .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old ^ val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                }
            }
            unsafe fn local_fetch_shl(&self, val: *const T, res: *mut T) {
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old << val_t;
                while self
                    .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old << val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                }
            }
            unsafe fn local_fetch_shr(&self, val: *const T, res: *mut T) {
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old >> val_t;
                while self
                    .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old >> val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                }
            }
            unsafe fn local_fetch_min(&self, val: *const T, res: *mut T) {
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let old = self.fetch_min(val_t, Ordering::SeqCst);
                // SAFETY: caller guarantees `res` is valid for writes of `T`; `T` is `$t` (selected by its `TypeId`), so the pointer cast is an identity.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                }
            }
            unsafe fn local_fetch_max(&self, val: *const T, res: *mut T) {
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let old = self.fetch_max(val_t, Ordering::SeqCst);
                // SAFETY: caller guarantees `res` is valid for writes of `T`; `T` is `$t` (selected by its `TypeId`), so the pointer cast is an identity.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                }
            }
            unsafe fn local_compare_exchange(
                &self,
                val: *const T,
                res: *mut T,
                current: *const T,
            ) -> bool {
                // SAFETY: caller guarantees `current` points to a valid, aligned `$t`.
                let current_t = unsafe { *current.cast::<$t>() };
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                match self.compare_exchange(current_t, val_t, Ordering::SeqCst, Ordering::SeqCst) {
                    Ok(old) => {
                        // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                        unsafe {
                            *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>());
                        }
                        true
                    }
                    Err(new) => {
                        // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                        unsafe {
                            *res = *(std::ptr::from_ref::<$t>(&new).cast::<T>());
                        }
                        false
                    }
                }
            }
            unsafe fn local_compare_exchange_epsilon(
                &self,
                val: *const T,
                res: *mut T,
                current: *const T,
                epsilon: *const T,
            ) -> bool {
                // SAFETY: caller guarantees `current`, `epsilon` and `val` point to valid, aligned `$t`s.
                let (current_t, epsilon_t, val_t) = unsafe {
                    (
                        *current.cast::<$t>(),
                        *epsilon.cast::<$t>(),
                        *val.cast::<$t>(),
                    )
                };
                let (done, observed) =
                    match compare_exchange_epsilon::<$t>(self, current_t, val_t, epsilon_t) {
                        Ok(v) => (true, v),
                        Err(v) => (false, v),
                    };
                // SAFETY: caller guarantees `res` is valid for writes of `T`; `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer cast is an identity.
                unsafe {
                    *res = *(std::ptr::from_ref::<$t>(&observed).cast::<T>());
                }
                done
            }
        }
    };
}

ImplNativeAtomicOps!(u8, AtomicU8);
ImplNativeAtomicOps!(u16, AtomicU16);
ImplNativeAtomicOps!(u32, AtomicU32);
ImplNativeAtomicOps!(u64, AtomicU64);
ImplNativeAtomicOps!(usize, AtomicUsize);
ImplNativeAtomicOps!(i8, AtomicI8);
ImplNativeAtomicOps!(i16, AtomicI16);
ImplNativeAtomicOps!(i32, AtomicI32);
ImplNativeAtomicOps!(i64, AtomicI64);
ImplNativeAtomicOps!(isize, AtomicIsize);

impl<T: Dist> __NativeAtomicLocalData<T> {
    fn inner_op<A: NativeAtomicOps<T, A>>(
        &self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        results: &mut Option<Vec<T>>,
        op: unsafe fn(&A, *const T, *mut T),
    ) {
        let data = self
            .as_slice::<A>()
            .expect("Slice to be equivalent of underlying native atomic type");
        if let Some(results) = results.as_mut() {
            let mut new_res = idx_vals
                .map(|(i, val)| {
                    let mut res = val;
                    // SAFETY: `val`, `res` and `current`/`epsilon` point to live locals of type `T`, as the `op` contract requires.
                    unsafe { op(&data[i], &raw const val, &raw mut res) }
                    res
                })
                .collect();
            std::mem::swap(results, &mut new_res);
        } else {
            idx_vals.for_each(|(i, val)| {
                let mut res = val;
                // SAFETY: `val`, `res` and `current`/`epsilon` point to live locals of type `T`, as the `op` contract requires.
                unsafe { op(&data[i], &raw const val, &raw mut res) }
            });
        }
    }
    fn inner_compare_exchange<A: NativeAtomicOps<T, A>>(
        &self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        current: T,
        op: unsafe fn(&A, *const T, *mut T, *const T) -> bool,
    ) -> Vec<Result<T, T>> {
        let data = self
            .as_slice::<A>()
            .expect("Slice to be equivalent of underlying native atomic type");
        idx_vals
            .map(|(i, val)| {
                let mut res = val;
                // SAFETY: `val`, `res` and `current`/`epsilon` point to live locals of type `T`, as the `op` contract requires.
                match unsafe { op(&data[i], &raw const val, &raw mut res, &raw const current) } {
                    true => Ok(res),
                    false => Err(res),
                }
            })
            .collect()
    }
    fn inner_compare_exchange_epsilon<A: NativeAtomicOps<T, A>>(
        &self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        current: T,
        epsilon: T,
        op: unsafe fn(&A, *const T, *mut T, *const T, *const T) -> bool,
    ) -> Vec<Result<T, T>> {
        let data = self
            .as_slice::<A>()
            .expect("Slice to be equivalent of underlying native atomic type");
        idx_vals
            .map(|(i, val)| {
                let mut res = val;
                // SAFETY: `val`, `res` and `current`/`epsilon` point to live locals of type `T`, as the `op` contract requires.
                match unsafe {
                    op(
                        &data[i],
                        &raw const val,
                        &raw mut res,
                        &raw const current,
                        &raw const epsilon,
                    )
                } {
                    true => Ok(res),
                    false => Err(res),
                }
            })
            .collect()
    }
}

macro_rules! local_op {
    ($self:expr, $idx_vals:expr, $fetch:expr, $op:ident) => {{
        let mut results = match $fetch {
            true => Some(Vec::new()),
            false => None,
        };
        let t = std::any::TypeId::of::<T>();
        paste::paste! {
            if t == std::any::TypeId::of::<i8>() {
                $self.inner_op::<AtomicI8>($idx_vals, &mut results, AtomicI8::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<i16>() {
                $self.inner_op::<AtomicI16>($idx_vals, &mut results, AtomicI16::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<i32>() {
                $self.inner_op::<AtomicI32>($idx_vals, &mut results, AtomicI32::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<i64>() {
                $self.inner_op::<AtomicI64>($idx_vals, &mut results, AtomicI64::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<isize>() {
                $self.inner_op::<AtomicIsize>($idx_vals, &mut results, AtomicIsize::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<u8>() {
                $self.inner_op::<AtomicU8>($idx_vals, &mut results, AtomicU8::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<u16>() {
                $self.inner_op::<AtomicU16>($idx_vals, &mut results, AtomicU16::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<u32>() {
                $self.inner_op::<AtomicU32>($idx_vals, &mut results, AtomicU32::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<u64>() {
                $self.inner_op::<AtomicU64>($idx_vals, &mut results, AtomicU64::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<usize>() {
                $self.inner_op::<AtomicUsize>($idx_vals, &mut results, AtomicUsize::[<local_ $op>]);
            }
            else {
                panic!("invalid native atomic type!");
            }
        }

        results
    }};
}

impl<T: Dist + ElementOps> LocalAccessOps<T> for __NativeAtomicLocalData<T> {
    fn local_store(&mut self, idx_vals: impl Iterator<Item = (usize, T)>) {
        local_op!(self, idx_vals, false, store);
    }

    fn local_swap(&mut self, idx_vals: impl Iterator<Item = (usize, T)>) -> Vec<T> {
        local_op!(self, idx_vals, true, swap).unwrap()
    }
}

impl<T: Dist + ElementArithmeticOps> LocalArithmeticOps<T> for __NativeAtomicLocalData<T> {
    fn local_fetch_add(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_add)
    }

    fn local_fetch_sub(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_sub)
    }

    fn local_fetch_mul(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_mul)
    }

    fn local_fetch_div(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_div)
    }

    fn local_fetch_rem(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_rem)
    }
}

impl<T: Dist + ElementBitWiseOps> LocalBitWiseOps<T> for __NativeAtomicLocalData<T> {
    fn local_fetch_bit_and(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_bit_and)
    }

    fn local_fetch_bit_or(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_bit_or)
    }

    fn local_fetch_bit_xor(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_bit_xor)
    }
}

impl<T: Dist + ElementMinMaxOps> LocalMinMaxOps<T> for __NativeAtomicLocalData<T> {
    fn local_fetch_min(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_min)
    }

    fn local_fetch_max(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_max)
    }
}

impl<T: ElementOps> LocalReadOnlyOps<T> for __NativeAtomicLocalData<T> {
    fn local_load<'a>(&self, idx_vals: impl Iterator<Item = (usize, T)>) -> Vec<T> {
        local_op!(self, idx_vals, true, load).unwrap()
    }
}

impl<T: Dist + ElementShiftOps> LocalShiftOps<T> for __NativeAtomicLocalData<T> {
    fn local_fetch_shl(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_shl)
    }

    fn local_fetch_shr(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>> {
        local_op!(self, idx_vals, fetch, fetch_shr)
    }
}

impl<T: Dist + ElementCompareEqOps> LocalCompareExchangeOps<T> for __NativeAtomicLocalData<T> {
    fn local_compare_exchange(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        current: T,
    ) -> Vec<Result<T, T>> {
        let t = std::any::TypeId::of::<T>();
        if t == std::any::TypeId::of::<i8>() {
            self.inner_compare_exchange::<AtomicI8>(
                idx_vals,
                current,
                AtomicI8::local_compare_exchange,
            )
        } else if t == std::any::TypeId::of::<i16>() {
            self.inner_compare_exchange::<AtomicI16>(
                idx_vals,
                current,
                AtomicI16::local_compare_exchange,
            )
        } else if t == std::any::TypeId::of::<i32>() {
            self.inner_compare_exchange::<AtomicI32>(
                idx_vals,
                current,
                AtomicI32::local_compare_exchange,
            )
        } else if t == std::any::TypeId::of::<i64>() {
            self.inner_compare_exchange::<AtomicI64>(
                idx_vals,
                current,
                AtomicI64::local_compare_exchange,
            )
        } else if t == std::any::TypeId::of::<isize>() {
            self.inner_compare_exchange::<AtomicIsize>(
                idx_vals,
                current,
                AtomicIsize::local_compare_exchange,
            )
        } else if t == std::any::TypeId::of::<u8>() {
            self.inner_compare_exchange::<AtomicU8>(
                idx_vals,
                current,
                AtomicU8::local_compare_exchange,
            )
        } else if t == std::any::TypeId::of::<u16>() {
            self.inner_compare_exchange::<AtomicU16>(
                idx_vals,
                current,
                AtomicU16::local_compare_exchange,
            )
        } else if t == std::any::TypeId::of::<u32>() {
            self.inner_compare_exchange::<AtomicU32>(
                idx_vals,
                current,
                AtomicU32::local_compare_exchange,
            )
        } else if t == std::any::TypeId::of::<u64>() {
            self.inner_compare_exchange::<AtomicU64>(
                idx_vals,
                current,
                AtomicU64::local_compare_exchange,
            )
        } else if t == std::any::TypeId::of::<usize>() {
            self.inner_compare_exchange::<AtomicUsize>(
                idx_vals,
                current,
                AtomicUsize::local_compare_exchange,
            )
        } else {
            panic!("invalid native atomic type!");
        }
    }
}

impl<T: Dist + ElementComparePartialEqOps> LocalCompareExchangeOpsEpsilon<T>
    for __NativeAtomicLocalData<T>
{
    fn local_compare_exchange_epsilon(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        current: T,
        eps: T,
    ) -> Vec<Result<T, T>> {
        let t = std::any::TypeId::of::<T>();
        if t == std::any::TypeId::of::<i8>() {
            self.inner_compare_exchange_epsilon::<AtomicI16>(
                idx_vals,
                current,
                eps,
                AtomicI16::local_compare_exchange_epsilon,
            )
        } else if t == std::any::TypeId::of::<i32>() {
            self.inner_compare_exchange_epsilon::<AtomicI32>(
                idx_vals,
                current,
                eps,
                AtomicI32::local_compare_exchange_epsilon,
            )
        } else if t == std::any::TypeId::of::<i64>() {
            self.inner_compare_exchange_epsilon::<AtomicI64>(
                idx_vals,
                current,
                eps,
                AtomicI64::local_compare_exchange_epsilon,
            )
        } else if t == std::any::TypeId::of::<isize>() {
            self.inner_compare_exchange_epsilon::<AtomicIsize>(
                idx_vals,
                current,
                eps,
                AtomicIsize::local_compare_exchange_epsilon,
            )
        } else if t == std::any::TypeId::of::<u8>() {
            self.inner_compare_exchange_epsilon::<AtomicU8>(
                idx_vals,
                current,
                eps,
                AtomicU8::local_compare_exchange_epsilon,
            )
        } else if t == std::any::TypeId::of::<u16>() {
            self.inner_compare_exchange_epsilon::<AtomicU16>(
                idx_vals,
                current,
                eps,
                AtomicU16::local_compare_exchange_epsilon,
            )
        } else if t == std::any::TypeId::of::<u32>() {
            self.inner_compare_exchange_epsilon::<AtomicU32>(
                idx_vals,
                current,
                eps,
                AtomicU32::local_compare_exchange_epsilon,
            )
        } else if t == std::any::TypeId::of::<u64>() {
            self.inner_compare_exchange_epsilon::<AtomicU64>(
                idx_vals,
                current,
                eps,
                AtomicU64::local_compare_exchange_epsilon,
            )
        } else if t == std::any::TypeId::of::<usize>() {
            self.inner_compare_exchange_epsilon::<AtomicUsize>(
                idx_vals,
                current,
                eps,
                AtomicUsize::local_compare_exchange_epsilon,
            )
        } else {
            panic!("invalid native atomic type!");
        }
    }
}

#[cfg(test)]
mod epsilon_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{
        AtomicBool, AtomicI8, AtomicI32, AtomicI64, AtomicIsize, AtomicU8, AtomicU32, Ordering,
    };
    use std::time::Duration;

    fn epsilon_cas(a: &AtomicU32, val: u32, current: u32, eps: u32) -> (bool, u32) {
        let mut res = 0u32;
        // SAFETY: `val`, `current` and `eps` are live, aligned `u32` locals and `res` is a live `u32` local; `T` is `u32`.
        let ok = unsafe {
            <AtomicU32 as NativeAtomicOps<u32, AtomicU32>>::local_compare_exchange_epsilon(
                a, &val, &mut res, &current, &eps,
            )
        };
        (ok, res)
    }

    #[test]
    fn exact_match_swaps() {
        let a = AtomicU32::new(100);
        assert_eq!(epsilon_cas(&a, 200, 100, 10), (true, 100));
        assert_eq!(a.load(Ordering::SeqCst), 200);
    }

    #[test]
    fn value_within_epsilon_swaps() {
        let a = AtomicU32::new(103);
        assert_eq!(epsilon_cas(&a, 200, 100, 10), (true, 103));
        assert_eq!(a.load(Ordering::SeqCst), 200);
    }

    #[test]
    fn value_outside_epsilon_does_not_swap() {
        let a = AtomicU32::new(150);
        assert_eq!(epsilon_cas(&a, 200, 100, 10), (false, 150));
        assert_eq!(a.load(Ordering::SeqCst), 150);
    }

    /// The documented contract is `|stored - current| < eps`, so `eps = 0` can never be satisfied, not even by
    /// an exact match; that is `compare_exchange`'s job. The locked `GenericAtomicArray` element behaves the same
    /// way, and the two must agree.
    #[test]
    fn zero_epsilon_never_swaps_even_on_exact_match() {
        let a = AtomicU32::new(100);
        assert_eq!(epsilon_cas(&a, 200, 100, 0), (false, 100));
        assert_eq!(a.load(Ordering::SeqCst), 100);
        assert_eq!(
            compare_exchange_epsilon::<i32>(&AtomicI32::new(7), 7, 9, 0),
            Err(7)
        );
    }

    /// ARR-10: the distance is `abs_diff`, an unsigned value. Casting it back to the signed element type made a
    /// difference of 200 on `i8` read as -56, which is below any positive epsilon, so the swap went through.
    #[test]
    fn signed_distance_does_not_wrap() {
        let a = AtomicI8::new(-100);
        assert_eq!(compare_exchange_epsilon::<i8>(&a, 100, 0, 1), Err(-100));
        assert_eq!(a.load(Ordering::SeqCst), -100);
        // The genuinely-close signed case still swaps.
        let b = AtomicI8::new(-100);
        assert_eq!(compare_exchange_epsilon::<i8>(&b, -98, 0, 3), Ok(-100));
        assert_eq!(b.load(Ordering::SeqCst), 0);
        // i64: values more than 2^63 apart.
        let c = AtomicI64::new(i64::MIN);
        assert_eq!(
            compare_exchange_epsilon::<i64>(&c, i64::MAX, 0, 1),
            Err(i64::MIN)
        );
    }

    /// A negative epsilon has no meaning as a tolerance; it converts to a distance of 0 and never matches.
    #[test]
    fn negative_epsilon_never_swaps() {
        let a = AtomicI32::new(5);
        assert_eq!(compare_exchange_epsilon::<i32>(&a, 5, 9, -1), Err(5));
        assert_eq!(a.load(Ordering::SeqCst), 5);
    }

    /// The helper is what the element handles and iterator elements call; this pins its direct contract for an
    /// exact match with a positive epsilon and for each signedness.
    #[test]
    fn helper_contract_across_types() {
        assert_eq!(
            compare_exchange_epsilon::<u8>(&AtomicU8::new(10), 10, 11, 1),
            Ok(10)
        );
        assert_eq!(
            compare_exchange_epsilon::<u8>(&AtomicU8::new(10), 11, 12, 1),
            Err(10)
        );
        assert_eq!(
            compare_exchange_epsilon::<u8>(&AtomicU8::new(10), 11, 12, 2),
            Ok(10)
        );
        assert_eq!(
            compare_exchange_epsilon::<isize>(&AtomicIsize::new(-3), -1, 0, 3),
            Ok(-3)
        );
        assert_eq!(
            compare_exchange_epsilon::<isize>(&AtomicIsize::new(-3), -1, 0, 2),
            Err(-3)
        );
    }

    /// The value changes (but stays within epsilon) between the first failed attempt and the retry. The retry must
    /// compare against the value it just observed; comparing against the first observed value spins until the value
    /// happens to return to it, which here is never.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "200,000 CAS iterations with a thread: far too slow under miri"
    )]
    fn retry_uses_the_latest_observed_value() {
        let a = Arc::new(AtomicU32::new(103));
        let go = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let toggler = {
            let (a, go, stop) = (a.clone(), go.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    if go.swap(false, Ordering::SeqCst) {
                        a.store(104, Ordering::SeqCst);
                    } else {
                        std::hint::spin_loop();
                    }
                }
            })
        };
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let (a, go) = (a.clone(), go.clone());
            std::thread::spawn(move || {
                for _ in 0..200_000 {
                    a.store(103, Ordering::SeqCst);
                    go.store(true, Ordering::SeqCst);
                    let (ok, _) = epsilon_cas(&a, 200, 100, 10);
                    if !ok {
                        tx.send(false).ok();
                        return;
                    }
                }
                tx.send(true).ok();
            });
        }
        let result = rx.recv_timeout(Duration::from_secs(120));
        stop.store(true, Ordering::SeqCst);
        toggler.join().unwrap();
        assert_eq!(
            result,
            Ok(true),
            "epsilon compare-exchange failed or livelocked"
        );
    }
}

/// Result of [`direct_single_op`]: nothing (the op returns no value), the old value, or a compare-exchange result.
pub(crate) enum DirectOpResult<T> {
    None,
    Val(T),
    Res(Result<T, T>),
}

fn direct_single_op_on<T: Dist, A: NativeAtomicOps<T, A>>(
    a: &A,
    op: ArrayOpCmd<T>,
    val: T,
) -> DirectOpResult<T> {
    // In every call below `vp`, `rp` and the `current`/`eps` pointers point to live locals of type `T`, and the caller
    // of `direct_single_op` chose `A` as the atomic type whose integer type is `T` (by `TypeId`).
    let mut res = val;
    let (vp, rp) = (&raw const val, &raw mut res);
    let fetched = |f: unsafe fn(&A, *const T, *mut T)| {
        // SAFETY: see above; `f` is one of `A`'s `NativeAtomicOps` functions.
        unsafe { f(a, vp, rp) };
        // SAFETY: `rp` points to the live local `res`, which `f` wrote.
        DirectOpResult::Val(unsafe { *rp })
    };
    match op {
        ArrayOpCmd::Add | ArrayOpCmd::FetchAdd => fetched(A::local_fetch_add),
        ArrayOpCmd::Sub | ArrayOpCmd::FetchSub => fetched(A::local_fetch_sub),
        ArrayOpCmd::Mul | ArrayOpCmd::FetchMul => fetched(A::local_fetch_mul),
        ArrayOpCmd::Div | ArrayOpCmd::FetchDiv => fetched(A::local_fetch_div),
        ArrayOpCmd::Rem | ArrayOpCmd::FetchRem => fetched(A::local_fetch_rem),
        ArrayOpCmd::And | ArrayOpCmd::FetchAnd => fetched(A::local_fetch_bit_and),
        ArrayOpCmd::Or | ArrayOpCmd::FetchOr => fetched(A::local_fetch_bit_or),
        ArrayOpCmd::Xor | ArrayOpCmd::FetchXor => fetched(A::local_fetch_bit_xor),
        ArrayOpCmd::Shl | ArrayOpCmd::FetchShl => fetched(A::local_fetch_shl),
        ArrayOpCmd::Shr | ArrayOpCmd::FetchShr => fetched(A::local_fetch_shr),
        ArrayOpCmd::Min | ArrayOpCmd::FetchMin => fetched(A::local_fetch_min),
        ArrayOpCmd::Max | ArrayOpCmd::FetchMax => fetched(A::local_fetch_max),
        ArrayOpCmd::Store | ArrayOpCmd::Put => {
            // SAFETY: see the comment at the top of this function.
            unsafe { A::local_store(a, vp, rp) };
            DirectOpResult::None
        }
        ArrayOpCmd::Load | ArrayOpCmd::Get => fetched(A::local_load),
        ArrayOpCmd::Swap => fetched(A::local_swap),
        ArrayOpCmd::CompareExchange(current) => {
            // SAFETY: see the comment at the top of this function.
            let ok = unsafe { A::local_compare_exchange(a, vp, rp, &raw const current) };
            // SAFETY: `local_compare_exchange` wrote the observed value to `rp`.
            let r = unsafe { *rp };
            DirectOpResult::Res(if ok { Ok(r) } else { Err(r) })
        }
        ArrayOpCmd::CompareExchangeEps(current, eps) => {
            // SAFETY: see the comment at the top of this function.
            let ok = unsafe {
                A::local_compare_exchange_epsilon(a, vp, rp, &raw const current, &raw const eps)
            };
            // SAFETY: `local_compare_exchange_epsilon` wrote the observed value to `rp`.
            let r = unsafe { *rp };
            DirectOpResult::Res(if ok { Ok(r) } else { Err(r) })
        }
    }
}

/// Whether `T` is one of the integer types [`direct_single_op`] handles (those of `NATIVE_ATOMICS`).
#[inline]
pub(crate) fn is_native_atomic_type<T: 'static>() -> bool {
    use std::any::TypeId;
    let t = TypeId::of::<T>();
    [
        TypeId::of::<u8>(),
        TypeId::of::<u16>(),
        TypeId::of::<u32>(),
        TypeId::of::<u64>(),
        TypeId::of::<usize>(),
        TypeId::of::<i8>(),
        TypeId::of::<i16>(),
        TypeId::of::<i32>(),
        TypeId::of::<i64>(),
        TypeId::of::<isize>(),
    ]
    .contains(&t)
}

/// PERF-ATOM2: applies one array operation to the element of a native-atomic array at `elem`, with the same CPU atomic
/// (`NativeAtomicOps`) that the owning PE's operation AM applies, so it is coherent with the owner's local accessors
/// and with every other PE's operations. Used when `elem` is this PE's own element, or a same-node PE's element mapped
/// into this process through the backend's on-node shared memory.
///
/// # Safety
/// `elem` must point to a live, aligned element of a native-atomic array whose element type is `T` (one of the integer
/// types in `NATIVE_ATOMICS`), accessed only atomically for the duration of the call.
pub(crate) unsafe fn direct_single_op<T: Dist>(
    elem: *mut T,
    op: ArrayOpCmd<T>,
    val: T,
) -> DirectOpResult<T> {
    macro_rules! on {
        ($($t:ty => $at:ty),*) => {{
            let t = std::any::TypeId::of::<T>();
            $(if t == std::any::TypeId::of::<$t>() {
                // SAFETY: `elem` is a live, aligned `T` (caller), `T` is `$t` (same `TypeId`), and `$at` has the size and
                // alignment of `$t`; all accesses are atomic.
                return direct_single_op_on::<T, $at>(unsafe { &*elem.cast::<$at>() }, op, val);
            })*
            panic!("direct_single_op: {} is not a native atomic type", std::any::type_name::<T>())
        }};
    }
    on!(u8 => AtomicU8, u16 => AtomicU16, u32 => AtomicU32, u64 => AtomicU64, usize => AtomicUsize,
        i8 => AtomicI8, i16 => AtomicI16, i32 => AtomicI32, i64 => AtomicI64, isize => AtomicIsize)
}

/// PERF-ATOM2: one operation on one native-atomic element mapped in this process (see `UnsafeArray::direct_elem`),
/// held by its handle and applied when the handle is first polled, blocked on or spawned, as an AM-based operation
/// is launched then. A handle that is dropped unused applies nothing, as the handle docs say. (Boxed so that the
/// handle state types need no extra bounds on their element type.)
pub(crate) struct DirectOp<T>(Box<dyn FnOnce() -> DirectOpResult<T> + Send + Sync>);

/// The element pointer a [`DirectOp`] carries to the thread that applies it.
struct ElemPtr<T>(*mut T);
// SAFETY: the pointer is into the array's memory, which the handle holding the op keeps alive (its `array` field), and
// the element is only accessed through atomics, from whichever thread applies the op.
unsafe impl<T> Send for ElemPtr<T> {}
// SAFETY: as above; `&ElemPtr` only copies the pointer out.
unsafe impl<T> Sync for ElemPtr<T> {}
impl<T> ElemPtr<T> {
    // a method, so that a closure captures the whole (`Send`) wrapper rather than its raw-pointer field
    fn get(&self) -> *mut T {
        self.0
    }
}

impl<T: Dist> DirectOp<T> {
    /// # Safety
    /// As for [`direct_single_op`], and the array that `elem` belongs to must outlive this op.
    pub(crate) unsafe fn new(elem: *mut T, op: ArrayOpCmd<T>, val: T) -> Self {
        let elem = ElemPtr(elem);
        Self(Box::new(move || {
            // SAFETY: the contract of `new`.
            unsafe { direct_single_op(elem.get(), op, val) }
        }))
    }
}

impl<T> DirectOp<T> {
    /// Applies the op.
    pub(crate) fn apply(self) -> DirectOpResult<T> {
        (self.0)()
    }

    /// Applies an op that returns the old value (a fetch op, load or swap).
    pub(crate) fn fetch(self) -> T {
        match self.apply() {
            DirectOpResult::Val(v) => v,
            _ => unreachable!("a fetch op returns a value"),
        }
    }

    /// Applies an op that returns a result (compare-exchange).
    pub(crate) fn result(self) -> Result<T, T> {
        match self.apply() {
            DirectOpResult::Res(v) => v,
            _ => unreachable!("a compare-exchange returns a result"),
        }
    }
}
