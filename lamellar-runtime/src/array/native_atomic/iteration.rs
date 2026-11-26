use std::ops::{
    AddAssign, BitAndAssign, BitOrAssign, BitXorAssign, DivAssign, MulAssign, RemAssign, ShlAssign,
    ShrAssign, SubAssign,
};
use std::sync::atomic::{
    AtomicI8, AtomicI16, AtomicI32, AtomicI64, AtomicIsize, AtomicU8, AtomicU16, AtomicU32,
    AtomicU64, AtomicUsize, Ordering,
};

use crate::array::iterator::distributed_iterator::*;
use crate::array::iterator::local_iterator::*;
use crate::array::iterator::one_sided_iterator::OneSidedIter;
use crate::array::iterator::{
    LamellarArrayIterators, LamellarArrayMutIterators,
    private::{InnerIter, Sealed},
};
use crate::array::native_atomic::*;
use crate::array::private::LamellarArrayPrivate;
use crate::array::r#unsafe::private::UnsafeArrayInner;
use crate::array::*;
use crate::array::{ElementArithmeticOps, ElementBitWiseOps, ElementShiftOps};
use crate::memregion::Dist;

use self::iterator::IterLockFuture;

impl<T: Remote> InnerArray for NativeAtomicArray<T> {
    fn as_inner(&self) -> &UnsafeArrayInner {
        &self.array.inner
    }
}

//#[doc(hidden)]
#[derive(Clone)]
pub struct NativeAtomicDistIter<T: Dist> {
    data: NativeAtomicArray<T>,
    cur_i: usize,
    end_i: usize,
}

impl<T: Dist> InnerIter for NativeAtomicDistIter<T> {
    fn lock_if_needed(&self, _s: Sealed) -> Option<IterLockFuture> {
        None
    }
    fn iter_clone(&self, _s: Sealed) -> Self {
        NativeAtomicDistIter {
            data: self.data.clone(),
            cur_i: self.cur_i,
            end_i: self.end_i,
        }
    }
}

impl<T: Dist> std::fmt::Debug for NativeAtomicDistIter<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "NativeAtomicDistIter{{ data.len: {:?}, cur_i: {:?}, end_i: {:?} }}",
            self.data.len(),
            self.cur_i,
            self.end_i
        )
    }
}

//#[doc(hidden)]
#[derive(Clone)]
pub struct NativeAtomicLocalIter<T: Dist> {
    data: NativeAtomicArray<T>,
    cur_i: usize,
    end_i: usize,
}

impl<T: Dist> InnerIter for NativeAtomicLocalIter<T> {
    fn lock_if_needed(&self, _s: Sealed) -> Option<IterLockFuture> {
        None
    }
    fn iter_clone(&self, _s: Sealed) -> Self {
        NativeAtomicLocalIter {
            data: self.data.clone(),
            cur_i: self.cur_i,
            end_i: self.end_i,
        }
    }
}

impl<T: Dist> std::fmt::Debug for NativeAtomicLocalIter<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "NativeAtomicLocalIter{{ data.len: {:?}, cur_i: {:?}, end_i: {:?} }}",
            self.data.len(),
            self.cur_i,
            self.end_i
        )
    }
}

// Macros for NativeAtomicDistIterElement operations via raw pointer.
// Cast self.value (*const T) directly to *const AtomicXxx — valid because
// NativeAtomicArray only exists for types with the same layout as their AtomicXxx.

macro_rules! ptr_nat_load {
    ($self:ident) => {
        unsafe {
            match $self.orig_t {
                NativeAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(
                        &(AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(
                        &(AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(
                        &(AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(
                        &(AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(
                        &(AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(
                        &(AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(
                        &(AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(
                        &(AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(
                        &(AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::Usize => {
                    *(std::ptr::from_ref::<usize>(
                        &(AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
            }
        }
    };
}

macro_rules! ptr_nat_store {
    ($self:ident, $val:ident) => {
        unsafe {
            match $self.orig_t {
                NativeAtomicType::I8 => (AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>()))
                    .store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<i8>()),
                        Ordering::SeqCst,
                    ),
                NativeAtomicType::I16 => {
                    (AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<i16>()),
                        Ordering::SeqCst,
                    )
                }
                NativeAtomicType::I32 => {
                    (AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<i32>()),
                        Ordering::SeqCst,
                    )
                }
                NativeAtomicType::I64 => {
                    (AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<i64>()),
                        Ordering::SeqCst,
                    )
                }
                NativeAtomicType::Isize => {
                    (AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<isize>()),
                        Ordering::SeqCst,
                    )
                }
                NativeAtomicType::U8 => (AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>()))
                    .store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<u8>()),
                        Ordering::SeqCst,
                    ),
                NativeAtomicType::U16 => {
                    (AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<u16>()),
                        Ordering::SeqCst,
                    )
                }
                NativeAtomicType::U32 => {
                    (AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<u32>()),
                        Ordering::SeqCst,
                    )
                }
                NativeAtomicType::U64 => {
                    (AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<u64>()),
                        Ordering::SeqCst,
                    )
                }
                NativeAtomicType::Usize => {
                    (AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<usize>()),
                        Ordering::SeqCst,
                    )
                }
            }
        }
    };
}

// fetch_add / fetch_sub / fetch_and / fetch_or / fetch_xor
macro_rules! ptr_nat_fetch_op {
    ($self:ident, $op:ident, $val:ident) => {
        unsafe {
            match $self.orig_t {
                NativeAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(
                        &(AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<i8>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(
                        &(AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<i16>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(
                        &(AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<i32>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(
                        &(AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<i64>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(
                        &(AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<isize>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(
                        &(AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<u8>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(
                        &(AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<u16>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(
                        &(AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<u32>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(
                        &(AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<u64>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                NativeAtomicType::Usize => {
                    *(std::ptr::from_ref::<usize>(
                        &(AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<usize>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
            }
        }
    };
}

// swap / fetch_mul / fetch_div / fetch_rem / fetch_shl / fetch_shr — all CAS loops
macro_rules! ptr_nat_fetch_cas {
    ($self:ident, $op:tt, $val:ident) => {
        unsafe {
            match $self.orig_t {
                NativeAtomicType::I8 => {
                    let a = AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<i8>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<i8>(&cur).cast::<T>())
                }
                NativeAtomicType::I16 => {
                    let a = AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<i16>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<i16>(&cur).cast::<T>())
                }
                NativeAtomicType::I32 => {
                    let a = AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<i32>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<i32>(&cur).cast::<T>())
                }
                NativeAtomicType::I64 => {
                    let a = AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<i64>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<i64>(&cur).cast::<T>())
                }
                NativeAtomicType::Isize => {
                    let a = AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<isize>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<isize>(&cur).cast::<T>())
                }
                NativeAtomicType::U8 => {
                    let a = AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<u8>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<u8>(&cur).cast::<T>())
                }
                NativeAtomicType::U16 => {
                    let a = AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<u16>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<u16>(&cur).cast::<T>())
                }
                NativeAtomicType::U32 => {
                    let a = AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<u32>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<u32>(&cur).cast::<T>())
                }
                NativeAtomicType::U64 => {
                    let a = AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<u64>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<u64>(&cur).cast::<T>())
                }
                NativeAtomicType::Usize => {
                    let a = AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<usize>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<usize>(&cur).cast::<T>())
                }
            }
        }
    };
}

macro_rules! ptr_nat_swap {
    ($self:ident, $val:ident) => {
        unsafe {
            match $self.orig_t {
                NativeAtomicType::I8 => {
                    let a = AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<i8>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<i8>(&cur).cast::<T>())
                }
                NativeAtomicType::I16 => {
                    let a = AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<i16>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<i16>(&cur).cast::<T>())
                }
                NativeAtomicType::I32 => {
                    let a = AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<i32>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<i32>(&cur).cast::<T>())
                }
                NativeAtomicType::I64 => {
                    let a = AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<i64>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<i64>(&cur).cast::<T>())
                }
                NativeAtomicType::Isize => {
                    let a = AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<isize>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<isize>(&cur).cast::<T>())
                }
                NativeAtomicType::U8 => {
                    let a = AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<u8>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<u8>(&cur).cast::<T>())
                }
                NativeAtomicType::U16 => {
                    let a = AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<u16>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<u16>(&cur).cast::<T>())
                }
                NativeAtomicType::U32 => {
                    let a = AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<u32>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<u32>(&cur).cast::<T>())
                }
                NativeAtomicType::U64 => {
                    let a = AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<u64>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<u64>(&cur).cast::<T>())
                }
                NativeAtomicType::Usize => {
                    let a = AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<usize>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<usize>(&cur).cast::<T>())
                }
            }
        }
    };
}

macro_rules! ptr_nat_compare_exchange {
    ($self:ident, $old:ident, $new:ident) => {
        unsafe {
            match $self.orig_t {
                NativeAtomicType::I8 => {
                    *(std::ptr::from_ref::<Result<i8, i8>>(
                        &(AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<i8>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<i8>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::I16 => {
                    *(std::ptr::from_ref::<Result<i16, i16>>(
                        &(AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<i16>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<i16>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::I32 => {
                    *(std::ptr::from_ref::<Result<i32, i32>>(
                        &(AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<i32>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<i32>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::I64 => {
                    *(std::ptr::from_ref::<Result<i64, i64>>(
                        &(AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<i64>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<i64>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::Isize => {
                    *(std::ptr::from_ref::<Result<isize, isize>>(
                        &(AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<isize>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<isize>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::U8 => {
                    *(std::ptr::from_ref::<Result<u8, u8>>(
                        &(AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<u8>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<u8>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::U16 => {
                    *(std::ptr::from_ref::<Result<u16, u16>>(
                        &(AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<u16>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<u16>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::U32 => {
                    *(std::ptr::from_ref::<Result<u32, u32>>(
                        &(AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<u32>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<u32>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::U64 => {
                    *(std::ptr::from_ref::<Result<u64, u64>>(
                        &(AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<u64>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<u64>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::Usize => {
                    *(std::ptr::from_ref::<Result<usize, usize>>(
                        &(AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<usize>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<usize>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
            }
        }
    };
}

macro_rules! ptr_nat_compare_exchange_eps {
    ($self:ident, $old:ident, $val:ident, $eps:ident) => {
        unsafe {
            match $self.orig_t {
                NativeAtomicType::I8 => {
                    let a = AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<i8>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<i8>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<i8>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut done = false;
                    while (cur.abs_diff(old_a) as i8) < eps_a && !done {
                        cur = match a.compare_exchange(
                            old_a,
                            val_a,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(c) => {
                                done = true;
                                c
                            }
                            Err(c) => {
                                std::thread::yield_now();
                                c
                            }
                        };
                    }
                    *(std::ptr::from_ref::<Result<i8, i8>>(
                        &(if done { Ok(cur) } else { Err(cur) }),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::I16 => {
                    let a = AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<i16>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<i16>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<i16>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut done = false;
                    while (cur.abs_diff(old_a) as i16) < eps_a && !done {
                        cur = match a.compare_exchange(
                            old_a,
                            val_a,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(c) => {
                                done = true;
                                c
                            }
                            Err(c) => {
                                std::thread::yield_now();
                                c
                            }
                        };
                    }
                    *(std::ptr::from_ref::<Result<i16, i16>>(
                        &(if done { Ok(cur) } else { Err(cur) }),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::I32 => {
                    let a = AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<i32>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<i32>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<i32>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut done = false;
                    while (cur.abs_diff(old_a) as i32) < eps_a && !done {
                        cur = match a.compare_exchange(
                            old_a,
                            val_a,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(c) => {
                                done = true;
                                c
                            }
                            Err(c) => {
                                std::thread::yield_now();
                                c
                            }
                        };
                    }
                    *(std::ptr::from_ref::<Result<i32, i32>>(
                        &(if done { Ok(cur) } else { Err(cur) }),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::I64 => {
                    let a = AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<i64>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<i64>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<i64>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut done = false;
                    while (cur.abs_diff(old_a) as i64) < eps_a && !done {
                        cur = match a.compare_exchange(
                            old_a,
                            val_a,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(c) => {
                                done = true;
                                c
                            }
                            Err(c) => {
                                std::thread::yield_now();
                                c
                            }
                        };
                    }
                    *(std::ptr::from_ref::<Result<i64, i64>>(
                        &(if done { Ok(cur) } else { Err(cur) }),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::Isize => {
                    let a = AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<isize>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<isize>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<isize>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut done = false;
                    while (cur.abs_diff(old_a) as isize) < eps_a && !done {
                        cur = match a.compare_exchange(
                            old_a,
                            val_a,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(c) => {
                                done = true;
                                c
                            }
                            Err(c) => {
                                std::thread::yield_now();
                                c
                            }
                        };
                    }
                    *(std::ptr::from_ref::<Result<isize, isize>>(
                        &(if done { Ok(cur) } else { Err(cur) }),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::U8 => {
                    let a = AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<u8>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<u8>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<u8>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut done = false;
                    while (cur.abs_diff(old_a) as u8) < eps_a && !done {
                        cur = match a.compare_exchange(
                            old_a,
                            val_a,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(c) => {
                                done = true;
                                c
                            }
                            Err(c) => {
                                std::thread::yield_now();
                                c
                            }
                        };
                    }
                    *(std::ptr::from_ref::<Result<u8, u8>>(
                        &(if done { Ok(cur) } else { Err(cur) }),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::U16 => {
                    let a = AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<u16>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<u16>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<u16>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut done = false;
                    while (cur.abs_diff(old_a) as u16) < eps_a && !done {
                        cur = match a.compare_exchange(
                            old_a,
                            val_a,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(c) => {
                                done = true;
                                c
                            }
                            Err(c) => {
                                std::thread::yield_now();
                                c
                            }
                        };
                    }
                    *(std::ptr::from_ref::<Result<u16, u16>>(
                        &(if done { Ok(cur) } else { Err(cur) }),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::U32 => {
                    let a = AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<u32>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<u32>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<u32>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut done = false;
                    while (cur.abs_diff(old_a) as u32) < eps_a && !done {
                        cur = match a.compare_exchange(
                            old_a,
                            val_a,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(c) => {
                                done = true;
                                c
                            }
                            Err(c) => {
                                std::thread::yield_now();
                                c
                            }
                        };
                    }
                    *(std::ptr::from_ref::<Result<u32, u32>>(
                        &(if done { Ok(cur) } else { Err(cur) }),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::U64 => {
                    let a = AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<u64>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<u64>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<u64>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut done = false;
                    while (cur.abs_diff(old_a) as u64) < eps_a && !done {
                        cur = match a.compare_exchange(
                            old_a,
                            val_a,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(c) => {
                                done = true;
                                c
                            }
                            Err(c) => {
                                std::thread::yield_now();
                                c
                            }
                        };
                    }
                    *(std::ptr::from_ref::<Result<u64, u64>>(
                        &(if done { Ok(cur) } else { Err(cur) }),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                NativeAtomicType::Usize => {
                    let a = AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<usize>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<usize>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<usize>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut done = false;
                    while (cur.abs_diff(old_a) as usize) < eps_a && !done {
                        cur = match a.compare_exchange(
                            old_a,
                            val_a,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(c) => {
                                done = true;
                                c
                            }
                            Err(c) => {
                                std::thread::yield_now();
                                c
                            }
                        };
                    }
                    *(std::ptr::from_ref::<Result<usize, usize>>(
                        &(if done { Ok(cur) } else { Err(cur) }),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
            }
        }
    };
}

/// Zero-clone element for framework iterators over `NativeAtomicArray`.
///
/// Stores a raw pointer into the array's backing memory plus the `NativeAtomicType`
/// discriminant (Copy). The iterator keeps `data: NativeAtomicArray<T>` alive so
/// the backing memory is valid for the whole iteration.
#[doc(hidden)]
pub struct NativeAtomicDistIterElement<'a, T: Dist> {
    pub(crate) value: *const T,
    pub(crate) orig_t: NativeAtomicType,
    pub(crate) _marker: std::marker::PhantomData<&'a T>,
}

unsafe impl<T: Dist> Send for NativeAtomicDistIterElement<'_, T> {}
unsafe impl<T: Dist> Sync for NativeAtomicDistIterElement<'_, T> {}

impl<'a, T: Dist> NativeAtomicDistIterElement<'a, T> {
    pub fn load(&self) -> T {
        ptr_nat_load!(self)
    }
    pub fn store(&self, val: T) {
        ptr_nat_store!(self, val);
    }
    pub fn swap(&self, val: T) -> T {
        ptr_nat_swap!(self, val)
    }
    pub fn compare_exchange(&self, old: T, new: T) -> Result<T, T> {
        ptr_nat_compare_exchange!(self, old, new)
    }
    pub fn compare_exchange_epsilon(&self, old: T, val: T, eps: T) -> Result<T, T> {
        ptr_nat_compare_exchange_eps!(self, old, val, eps)
    }
}

impl<'a, T: Dist + ElementArithmeticOps> NativeAtomicDistIterElement<'a, T> {
    pub fn fetch_add(&self, val: T) -> T {
        ptr_nat_fetch_op!(self, fetch_add, val)
    }
    pub fn fetch_sub(&self, val: T) -> T {
        ptr_nat_fetch_op!(self, fetch_sub, val)
    }
    pub fn fetch_mul(&self, val: T) -> T {
        ptr_nat_fetch_cas!(self, *, val)
    }
    pub fn fetch_div(&self, val: T) -> T {
        ptr_nat_fetch_cas!(self, /, val)
    }
    pub fn fetch_rem(&self, val: T) -> T {
        ptr_nat_fetch_cas!(self, %, val)
    }
}

impl<'a, T: Dist + ElementBitWiseOps + 'static> NativeAtomicDistIterElement<'a, T> {
    pub fn fetch_and(&self, val: T) -> T {
        ptr_nat_fetch_op!(self, fetch_and, val)
    }
    pub fn fetch_or(&self, val: T) -> T {
        ptr_nat_fetch_op!(self, fetch_or, val)
    }
    pub fn fetch_xor(&self, val: T) -> T {
        ptr_nat_fetch_op!(self, fetch_xor, val)
    }
}

impl<'a, T: Dist + ElementShiftOps + 'static> NativeAtomicDistIterElement<'a, T> {
    pub fn fetch_shl(&self, val: T) -> T {
        ptr_nat_fetch_cas!(self, <<, val)
    }
    pub fn fetch_shr(&self, val: T) -> T {
        ptr_nat_fetch_cas!(self, >>, val)
    }
}

impl<'a, T: Dist + ElementArithmeticOps> AddAssign<T> for NativeAtomicDistIterElement<'a, T> {
    fn add_assign(&mut self, val: T) {
        self.fetch_add(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> SubAssign<T> for NativeAtomicDistIterElement<'a, T> {
    fn sub_assign(&mut self, val: T) {
        self.fetch_sub(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> MulAssign<T> for NativeAtomicDistIterElement<'a, T> {
    fn mul_assign(&mut self, val: T) {
        self.fetch_mul(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> DivAssign<T> for NativeAtomicDistIterElement<'a, T> {
    fn div_assign(&mut self, val: T) {
        self.fetch_div(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> RemAssign<T> for NativeAtomicDistIterElement<'a, T> {
    fn rem_assign(&mut self, val: T) {
        self.fetch_rem(val);
    }
}
impl<'a, T: Dist + ElementBitWiseOps> BitAndAssign<T> for NativeAtomicDistIterElement<'a, T> {
    fn bitand_assign(&mut self, val: T) {
        self.fetch_and(val);
    }
}
impl<'a, T: Dist + ElementBitWiseOps> BitOrAssign<T> for NativeAtomicDistIterElement<'a, T> {
    fn bitor_assign(&mut self, val: T) {
        self.fetch_or(val);
    }
}
impl<'a, T: Dist + ElementBitWiseOps> BitXorAssign<T> for NativeAtomicDistIterElement<'a, T> {
    fn bitxor_assign(&mut self, val: T) {
        self.fetch_xor(val);
    }
}
impl<'a, T: Dist + ElementShiftOps> ShlAssign<T> for NativeAtomicDistIterElement<'a, T> {
    fn shl_assign(&mut self, val: T) {
        self.fetch_shl(val);
    }
}
impl<'a, T: Dist + ElementShiftOps> ShrAssign<T> for NativeAtomicDistIterElement<'a, T> {
    fn shr_assign(&mut self, val: T) {
        self.fetch_shr(val);
    }
}

impl<'a, T: Dist + std::fmt::Debug> std::fmt::Debug for NativeAtomicDistIterElement<'a, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.load())
    }
}

impl<T: Dist + 'static> DistributedIterator for NativeAtomicDistIter<T> {
    type Item = NativeAtomicDistIterElement<'static, T>;
    type Array = NativeAtomicArray<T>;
    fn init(&self, start_i: usize, cnt: usize, _s: Sealed) -> Self {
        let max_i = self.data.num_elems_local();
        NativeAtomicDistIter {
            data: self.data.clone(),
            cur_i: std::cmp::min(start_i, max_i),
            end_i: std::cmp::min(start_i + cnt, max_i),
        }
    }
    fn array(&self) -> Self::Array {
        self.data.clone()
    }
    fn next(&mut self) -> Option<Self::Item> {
        if self.cur_i < self.end_i {
            let local_i = self.cur_i;
            self.cur_i += 1;
            let value = unsafe { self.data.local_as_ptr().add(local_i) };
            Some(NativeAtomicDistIterElement {
                value,
                orig_t: self.data.orig_t,
                _marker: std::marker::PhantomData,
            })
        } else {
            None
        }
    }
    fn elems(&self, in_elems: usize) -> usize {
        in_elems
    }
    fn advance_index(&mut self, count: usize) {
        self.cur_i = std::cmp::min(self.cur_i + count, self.end_i);
    }
}

impl<T: Dist + 'static> IndexedDistributedIterator for NativeAtomicDistIter<T> {
    fn iterator_index(&self, index: usize) -> Option<usize> {
        let g_index = self.data.subarray_index_from_local(index, 1);
        g_index
    }
}

impl<T: Dist + 'static> LocalIterator for NativeAtomicLocalIter<T> {
    type Item = NativeAtomicDistIterElement<'static, T>;
    type Array = NativeAtomicArray<T>;
    fn init(&self, start_i: usize, cnt: usize, _s: Sealed) -> Self {
        let max_i = self.data.num_elems_local();
        NativeAtomicLocalIter {
            data: self.data.clone(),
            cur_i: std::cmp::min(start_i, max_i),
            end_i: std::cmp::min(start_i + cnt, max_i),
        }
    }
    fn array(&self) -> Self::Array {
        self.data.clone()
    }
    fn next(&mut self) -> Option<Self::Item> {
        if self.cur_i < self.end_i {
            let local_i = self.cur_i;
            self.cur_i += 1;
            let value = unsafe { self.data.local_as_ptr().add(local_i) };
            Some(NativeAtomicDistIterElement {
                value,
                orig_t: self.data.orig_t,
                _marker: std::marker::PhantomData,
            })
        } else {
            None
        }
    }
    fn elems(&self, in_elems: usize) -> usize {
        in_elems
    }

    fn advance_index(&mut self, count: usize) {
        self.cur_i = std::cmp::min(self.cur_i + count, self.end_i);
    }
}

impl<T: Dist> LamellarArrayIterators<T> for NativeAtomicArray<T> {
    type DistIter = NativeAtomicDistIter<T>;
    type LocalIter = NativeAtomicLocalIter<T>;
    type OnesidedIter = OneSidedIter<T, Self>;
    fn dist_iter(&self) -> Self::DistIter {
        NativeAtomicDistIter {
            data: self.clone(),
            cur_i: 0,
            end_i: 0,
        }
    }

    fn local_iter(&self) -> Self::LocalIter {
        NativeAtomicLocalIter {
            data: self.clone(),
            cur_i: 0,
            end_i: 0,
        }
    }

    fn onesided_iter(&self) -> Self::OnesidedIter {
        OneSidedIter::new(self, 1)
    }

    fn buffered_onesided_iter(&self, buf_size: usize) -> Self::OnesidedIter {
        OneSidedIter::new(self, std::cmp::min(buf_size, self.len()))
    }
}

impl<T: Dist> LamellarArrayMutIterators<T> for NativeAtomicArray<T> {
    type DistIter = NativeAtomicDistIter<T>;
    type LocalIter = NativeAtomicLocalIter<T>;

    fn dist_iter_mut(&self) -> Self::DistIter {
        NativeAtomicDistIter {
            data: self.clone(),
            cur_i: 0,
            end_i: 0,
        }
    }

    fn local_iter_mut(&self) -> Self::LocalIter {
        NativeAtomicLocalIter {
            data: self.clone(),
            cur_i: 0,
            end_i: 0,
        }
    }
}

impl<T: Dist> DistIteratorLauncher for NativeAtomicArray<T> {}

impl<T: Dist> LocalIteratorLauncher for NativeAtomicArray<T> {}
