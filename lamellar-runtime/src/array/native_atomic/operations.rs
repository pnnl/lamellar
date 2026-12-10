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
/// Semantics: if the stored value is within `eps` of `current` (strictly, `|stored - current| < eps`), replace
/// it with `new` and return `Ok(stored)`; otherwise leave it and return `Err(stored)`. The comparison is on the
/// unsigned difference, so it cannot overflow for signed types.
///
/// The retry loop compares against the value it has *just observed*, never against the caller's `current`.
/// A CAS against `current` can only succeed when the stored value equals `current` exactly, so a value that is
/// within epsilon but not equal makes it fail forever (review finding ARR-7). Each copy of this loop used to be
/// written out by hand per type; the batch copies had been fixed and the element copies had not.
pub(crate) trait EpsilonCompareExchange: Sized + Copy + PartialOrd {
    type Atomic;
    /// Unsigned distance between two values; `u8::abs_diff` and friends.
    fn distance(self, other: Self) -> Self;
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
    // Fast path: the stored value is exactly `current`.
    let mut observed = match V::compare_exchange(a, current, new) {
        Ok(stored) => return Ok(stored),
        Err(stored) => stored,
    };
    // Slow path: retry against each newly observed value while it stays within epsilon of `current`.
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
    ($($t:ty => $at:ty),* $(,)?) => {$(
        impl EpsilonCompareExchange for $t {
            type Atomic = $at;
            #[inline]
            fn distance(self, other: Self) -> Self {
                // `abs_diff` returns the unsigned counterpart; the cast back is the same width, so for signed
                // types a distance of 2^(bits-1) or more reads as negative and compares below any positive `eps`.
                // That matches the per-type copies this replaces (`cur.abs_diff(old) as $t < eps`).
                self.abs_diff(other) as $t
            }
            #[inline]
            fn compare_exchange(a: &$at, current: Self, new: Self) -> Result<Self, Self> {
                a.compare_exchange(current, new, Ordering::SeqCst, Ordering::SeqCst)
            }
        }
    )*};
}

impl_epsilon_compare_exchange!(
    u8 => AtomicU8, u16 => AtomicU16, u32 => AtomicU32, u64 => AtomicU64, usize => AtomicUsize,
    i8 => AtomicI8, i16 => AtomicI16, i32 => AtomicI32, i64 => AtomicI64, isize => AtomicIsize,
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
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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

    /// The value changes (but stays within epsilon) between the first failed attempt and the retry. The retry must
    /// compare against the value it just observed; comparing against the first observed value spins until the value
    /// happens to return to it, which here is never.
    #[test]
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
