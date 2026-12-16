//! This module contains the implementation of the `NativeAtomicArray` type, which provides a distributed array of atomic types which are natively supported by the language and hardware
#![deny(unsafe_op_in_unsafe_fn)]

mod handle;
pub(crate) use handle::NativeAtomicArrayHandle;

pub(crate) mod collective;
pub(crate) mod iteration;
pub(crate) mod operations;
pub(crate) mod rdma;
use crate::array::atomic::AtomicElement;

// use crate::array::private::LamellarArrayPrivate;
use crate::array::r#unsafe::__UnsafeByteArray;
use crate::{Darc, array::*};
// use crate::darc::Darc;
use crate::Remote;
use crate::array::private::ArrayExecAm;
use crate::barrier::BarrierHandle;
use crate::darc::DarcMode;
use crate::lamellar_team::{IntoLamellarTeam, LamellarTeamRT};
use crate::memregion::Dist;
use crate::scheduler::LamellarTask;

use serde::ser::SerializeSeq;
use std::any::TypeId;
use std::ops::{
    AddAssign, BitAndAssign, BitOrAssign, BitXorAssign, DivAssign, MulAssign, RemAssign, ShlAssign,
    ShrAssign, SubAssign,
};
use std::sync::atomic::{
    AtomicI8, AtomicI16, AtomicI32, AtomicI64, AtomicIsize, AtomicU8, AtomicU16, AtomicU32,
    AtomicU64, AtomicUsize, Ordering,
};

macro_rules! slice_as_atomic{
    { $A:ty, $B:ty, $slice:ident } => {
        {
            use std::mem::align_of;
            let [] = [(); align_of::<$B>() - align_of::<$A>()];
            // SAFETY:
            //  - `$slice` is a raw slice pointer to this PE's live local elements; no reference to them is formed.
            //  - the elements are only accessed through `$B`, an atomic type, which permits shared concurrent access,
            //    so a shared `&[$B]` is valid while other threads and the network access the same memory atomically.
            //  - `$B` has the size of `$A` and its alignment is checked above.
            let slice_ptr = $slice.cast::<$B>();
            std::slice::from_raw_parts(slice_ptr, $slice.len())
        }
    }
}

macro_rules! as_type{
    {  $val:ident,$A:ty  } => {
        {
            *(std::ptr::from_ref::<T>(&$val).cast::<$A>())
        }
    }
}

// `cur $op val` for the read-modify-write loops. Multiplication and shifts wrap, like the atomic `fetch_add` and
// `fetch_sub` do, so the result does not depend on whether overflow checks are enabled (a shift amount at or above
// the bit width is masked, as in a release build). Division and remainder are unchanged.
macro_rules! wrapping_op {
    ($cur:expr, *, $val:expr) => {
        $cur.wrapping_mul($val)
    };
    ($cur:expr, <<, $val:expr) => {
        $cur.wrapping_shl($val as u32)
    };
    ($cur:expr, >>, $val:expr) => {
        $cur.wrapping_shr($val as u32)
    };
    ($cur:expr, $op:tt, $val:expr) => {
        $cur $op $val
    };
}

macro_rules! compare_exchange_op{
    ($A:ty, $B:ty, $self:ident, $val:ident) => { //used for swap -- can't fail
        {
            let slice = $self.__slice();
            let slice = slice_as_atomic!($A,$B,slice);
            let val = as_type!($val,$A);
            let mut cur = slice[$self.local_index].load(Ordering::SeqCst);
            while slice[$self.local_index].compare_exchange(cur,val,Ordering::SeqCst,Ordering::SeqCst).is_err(){
                std::thread::yield_now();
                cur = slice[$self.local_index].load(Ordering::SeqCst);
            }
            cur
        }
    };
    ($A:ty, $B:ty, $self:ident, $old:ident, $val:ident) => { //used for compare_exchange -- can fail
        {
            let slice = $self.__slice();
            let slice = slice_as_atomic!($A,$B,slice);
            let val = as_type!($val,$A);
            let old = as_type!($old,$A);
            // match slice[$self.local_index].compare_exchange(old,val,Ordering::SeqCst,Ordering::SeqCst){
            //     Ok(old) => old,
            //     Err(old) => old,
            // }
            slice[$self.local_index].compare_exchange(old,val,Ordering::SeqCst,Ordering::SeqCst)
        }
    };
    ($A:ty, $B:ty, $self:ident, $old:ident, $val:ident, $eps:ident ) => { //used for compare_exchange epsilon
        {
            let slice = $self.__slice();
            let slice = slice_as_atomic!($A,$B,slice);
            let val = as_type!($val,$A);
            let old = as_type!($old,$A);
            let eps = as_type!($eps,$A);
            crate::array::native_atomic::operations::compare_exchange_epsilon::<$A>(&slice[$self.local_index], old, val, eps)
        }
    };
    // ($A:ty, $B:ty, $C:ty, $self:ident, $val:ident, $op:tt ) => { //used for shift --can't fail
    //     {
    //         let slice = $self.__slice();
    //         let slice = slice_as_atomic!($A,$B,slice);
    //         let val = $val;
    //         let mut cur = slice[$self.local_index].load(Ordering::SeqCst);
    //         let mut new = cur $op val;
    //         while slice[$self.local_index].compare_exchange(cur,new,Ordering::SeqCst,Ordering::SeqCst).is_err(){
    //             std::thread::yield_now();
    //             cur = slice[$self.local_index].load(Ordering::SeqCst);
    //             new = cur $op val;
    //         }
    //         (cur,new)
    //     }
    // };
    ($A:ty, $B:ty, $self:ident, $val:ident, $op:tt ) => { //used for everything else --can't fail
        {
            let slice = $self.__slice();
            let slice = slice_as_atomic!($A,$B,slice);
            let val = as_type!($val,$A);
            let mut cur = slice[$self.local_index].load(Ordering::SeqCst);
            let mut new = wrapping_op!(cur, $op, val);
            while slice[$self.local_index].compare_exchange(cur,new,Ordering::SeqCst,Ordering::SeqCst).is_err(){
                std::thread::yield_now();
                cur = slice[$self.local_index].load(Ordering::SeqCst);
                new = wrapping_op!(cur, $op, val);
            }
            cur
        }
    };
}

macro_rules! impl_shift {
    ($self:ident,$op:tt,$val:ident) => {
        // mul, div
        // SAFETY: `orig_t` names the element's atomic integer type, so the pointer casts match its layout and access is atomic.
        unsafe {
            match $self.array.orig_t {
                //deref to the original type
                NativeAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(&compare_exchange_op!(i8, AtomicI8, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(&compare_exchange_op!(i16, AtomicI16, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(&compare_exchange_op!(i32, AtomicI32, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(&compare_exchange_op!(i64, AtomicI64, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(&compare_exchange_op!(isize, AtomicIsize, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(&compare_exchange_op!(u8, AtomicU8, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(&compare_exchange_op!(u16, AtomicU16, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(&compare_exchange_op!(u32, AtomicU32, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(&compare_exchange_op!(u64, AtomicU64, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::Usize => {
                    *(std::ptr::from_ref::<usize>(&compare_exchange_op!(usize, AtomicUsize, $self, $val, $op)).cast_mut().cast::<T>())
                }
            }
        }
    };
}
macro_rules! impl_mul_div {
    ($self:ident,$op:tt,$val:ident) => {
        // mul, div
        // SAFETY: `orig_t` names the element's atomic integer type, so the pointer casts match its layout and access is atomic.
        unsafe {
            match $self.array.orig_t {
                //deref to the original type
                NativeAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(&compare_exchange_op!(i8, AtomicI8, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(&compare_exchange_op!(i16, AtomicI16, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(&compare_exchange_op!(i32, AtomicI32, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(&compare_exchange_op!(i64, AtomicI64, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(&compare_exchange_op!(isize, AtomicIsize, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(&compare_exchange_op!(u8, AtomicU8, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(&compare_exchange_op!(u16, AtomicU16, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(&compare_exchange_op!(u32, AtomicU32, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(&compare_exchange_op!(u64, AtomicU64, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NativeAtomicType::Usize => {
                    *(std::ptr::from_ref::<usize>(&compare_exchange_op!(usize, AtomicUsize, $self, $val, $op)).cast_mut().cast::<T>())
                }
            }
        }
    };
}
macro_rules! impl_add_sub_and_or_xor {
    ($self:ident,$op:ident,$val:ident) => {
        //add,sub,and,or (returns value)
        // SAFETY: `orig_t` names the element's atomic integer type, so the pointer casts match its layout and access is atomic.
        unsafe {
            let slice = $self.__slice();
            match $self.array.orig_t {
                //deref to the original type
                NativeAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(&slice_as_atomic!(i8, AtomicI8, slice)[$self.local_index]
                        .$op(as_type!($val, i8), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(&slice_as_atomic!(i16, AtomicI16, slice)[$self.local_index]
                        .$op(as_type!($val, i16), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(&slice_as_atomic!(i32, AtomicI32, slice)[$self.local_index]
                        .$op(as_type!($val, i32), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(&slice_as_atomic!(i64, AtomicI64, slice)[$self.local_index]
                        .$op(as_type!($val, i64), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NativeAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(&slice_as_atomic!(isize, AtomicIsize, slice)[$self.local_index]
                        .$op(as_type!($val, isize), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(&slice_as_atomic!(u8, AtomicU8, slice)[$self.local_index]
                        .$op(as_type!($val, u8), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(&slice_as_atomic!(u16, AtomicU16, slice)[$self.local_index]
                        .$op(as_type!($val, u16), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(&slice_as_atomic!(u32, AtomicU32, slice)[$self.local_index]
                        .$op(as_type!($val, u32), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(&slice_as_atomic!(u64, AtomicU64, slice)[$self.local_index]
                        .$op(as_type!($val, u64), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NativeAtomicType::Usize => {
                    *(std::ptr::from_ref::<usize>(&slice_as_atomic!(usize, AtomicUsize, slice)[$self.local_index]
                        .$op(as_type!($val, usize), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
            }
        }
    };
}
macro_rules! impl_store {
    ($self:ident,$val:ident) => {
        //store
        // SAFETY: `orig_t` names the element's atomic integer type, so the pointer casts match its layout and access is atomic.
        unsafe {
            let slice = $self.__slice();
            match $self.array.orig_t {
                NativeAtomicType::I8 => {
                    slice_as_atomic!(i8, AtomicI8, slice)[$self.local_index]
                        .store(as_type!($val, i8), Ordering::SeqCst);
                }
                NativeAtomicType::I16 => {
                    slice_as_atomic!(i16, AtomicI16, slice)[$self.local_index]
                        .store(as_type!($val, i16), Ordering::SeqCst);
                }
                NativeAtomicType::I32 => {
                    slice_as_atomic!(i32, AtomicI32, slice)[$self.local_index]
                        .store(as_type!($val, i32), Ordering::SeqCst);
                }
                NativeAtomicType::I64 => {
                    slice_as_atomic!(i64, AtomicI64, slice)[$self.local_index]
                        .store(as_type!($val, i64), Ordering::SeqCst);
                }
                NativeAtomicType::Isize => {
                    slice_as_atomic!(isize, AtomicIsize, slice)[$self.local_index]
                        .store(as_type!($val, isize), Ordering::SeqCst);
                }
                NativeAtomicType::U8 => {
                    slice_as_atomic!(u8, AtomicU8, slice)[$self.local_index]
                        .store(as_type!($val, u8), Ordering::SeqCst);
                }
                NativeAtomicType::U16 => {
                    slice_as_atomic!(u16, AtomicU16, slice)[$self.local_index]
                        .store(as_type!($val, u16), Ordering::SeqCst);
                }
                NativeAtomicType::U32 => {
                    slice_as_atomic!(u32, AtomicU32, slice)[$self.local_index]
                        .store(as_type!($val, u32), Ordering::SeqCst);
                }
                NativeAtomicType::U64 => {
                    slice_as_atomic!(u64, AtomicU64, slice)[$self.local_index]
                        .store(as_type!($val, u64), Ordering::SeqCst);
                }
                NativeAtomicType::Usize => {
                    slice_as_atomic!(usize, AtomicUsize, slice)[$self.local_index]
                        .store(as_type!($val, usize), Ordering::SeqCst);
                }
            }
        }
    };
}

macro_rules! impl_load {
    ($self:ident) => {
        //load
        // SAFETY: `orig_t` names the element's atomic integer type, so the pointer casts match its layout and access is atomic.
        unsafe {
            let slice = $self.__slice();
            match $self.array.orig_t {
                NativeAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(&(slice_as_atomic!(i8, AtomicI8, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NativeAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(&(slice_as_atomic!(i16, AtomicI16, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NativeAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(&(slice_as_atomic!(i32, AtomicI32, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NativeAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(&(slice_as_atomic!(i64, AtomicI64, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NativeAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(&(slice_as_atomic!(isize, AtomicIsize, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NativeAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(&(slice_as_atomic!(u8, AtomicU8, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NativeAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(&(slice_as_atomic!(u16, AtomicU16, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NativeAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(&(slice_as_atomic!(u32, AtomicU32, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NativeAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(&(slice_as_atomic!(u64, AtomicU64, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NativeAtomicType::Usize => {
                    *(std::ptr::from_ref::<usize>(&(slice_as_atomic!(usize, AtomicUsize, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
            }
        }
    };
}

macro_rules! impl_swap {
    ($self:ident,$val:ident) => {
        //swap

        // SAFETY: `orig_t` names the element's atomic integer type, so the pointer casts match its layout and access is atomic.
        unsafe {
            match $self.array.orig_t {
                //deref to the original type
                NativeAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(&compare_exchange_op!(i8, AtomicI8, $self, $val)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(&compare_exchange_op!(i16, AtomicI16, $self, $val)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(&compare_exchange_op!(i32, AtomicI32, $self, $val)).cast_mut().cast::<T>())
                }
                NativeAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(&compare_exchange_op!(i64, AtomicI64, $self, $val)).cast_mut().cast::<T>())
                }
                NativeAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(&compare_exchange_op!(isize, AtomicIsize, $self, $val)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(&compare_exchange_op!(u8, AtomicU8, $self, $val)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(&compare_exchange_op!(u16, AtomicU16, $self, $val)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(&compare_exchange_op!(u32, AtomicU32, $self, $val)).cast_mut().cast::<T>())
                }
                NativeAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(&compare_exchange_op!(u64, AtomicU64, $self, $val)).cast_mut().cast::<T>())
                }
                NativeAtomicType::Usize => {
                    *(std::ptr::from_ref::<usize>(&compare_exchange_op!(usize, AtomicUsize, $self, $val)).cast_mut().cast::<T>())
                }
            }
        }
    };
}

macro_rules! impl_compare_exchange {
    ($self:ident,$old:ident,$val:ident) => {
        // SAFETY: `orig_t` names the element's atomic integer type, so the pointer casts match its layout and access is atomic.
        unsafe {
            match $self.array.orig_t {
                //deref to the original type
                NativeAtomicType::I8 => {
                    *(std::ptr::from_ref::<Result<i8, i8>>(&compare_exchange_op!(i8, AtomicI8, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::I16 => {
                    *(std::ptr::from_ref::<Result<i16, i16>>(&compare_exchange_op!(i16, AtomicI16, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::I32 => {
                    *(std::ptr::from_ref::<Result<i32, i32>>(&compare_exchange_op!(i32, AtomicI32, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::I64 => {
                    *(std::ptr::from_ref::<Result<i64, i64>>(&compare_exchange_op!(i64, AtomicI64, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::Isize => {
                    *(std::ptr::from_ref::<Result<isize, isize>>(&compare_exchange_op!(isize, AtomicIsize, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::U8 => {
                    *(std::ptr::from_ref::<Result<u8, u8>>(&compare_exchange_op!(u8, AtomicU8, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::U16 => {
                    *(std::ptr::from_ref::<Result<u16, u16>>(&compare_exchange_op!(u16, AtomicU16, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::U32 => {
                    *(std::ptr::from_ref::<Result<u32, u32>>(&compare_exchange_op!(u32, AtomicU32, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::U64 => {
                    *(std::ptr::from_ref::<Result<u64, u64>>(&compare_exchange_op!(u64, AtomicU64, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::Usize => {
                    *(std::ptr::from_ref::<Result<usize, usize>>(&compare_exchange_op!(usize, AtomicUsize, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
            }
        }
    };
}

macro_rules! impl_compare_exchange_eps {
    ($self:ident,$old:ident,$val:ident,$eps:ident) => {
        // SAFETY: `orig_t` names the element's atomic integer type, so the pointer casts match its layout and access is atomic.
        unsafe {
            match $self.array.orig_t {
                //deref to the original type
                NativeAtomicType::I8 => {
                    *(std::ptr::from_ref::<Result<i8, i8>>(&compare_exchange_op!(i8, AtomicI8, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::I16 => {
                    *(std::ptr::from_ref::<Result<i16, i16>>(&compare_exchange_op!(i16, AtomicI16, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::I32 => {
                    *(std::ptr::from_ref::<Result<i32, i32>>(&compare_exchange_op!(i32, AtomicI32, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::I64 => {
                    *(std::ptr::from_ref::<Result<i64, i64>>(&compare_exchange_op!(i64, AtomicI64, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::Isize => {
                    *(std::ptr::from_ref::<Result<isize, isize>>(&compare_exchange_op!(isize, AtomicIsize, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::U8 => {
                    *(std::ptr::from_ref::<Result<u8, u8>>(&compare_exchange_op!(u8, AtomicU8, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::U16 => {
                    *(std::ptr::from_ref::<Result<u16, u16>>(&compare_exchange_op!(u16, AtomicU16, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::U32 => {
                    *(std::ptr::from_ref::<Result<u32, u32>>(&compare_exchange_op!(u32, AtomicU32, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::U64 => {
                    *(std::ptr::from_ref::<Result<u64, u64>>(&compare_exchange_op!(u64, AtomicU64, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NativeAtomicType::Usize => {
                    *(std::ptr::from_ref::<Result<usize, usize>>(&compare_exchange_op!(usize, AtomicUsize, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
            }
        }
    };
}
#[doc(hidden)]
pub struct NativeAtomicElement<T: Remote> {
    array: NativeAtomicArray<T>,
    local_index: usize,
}

impl<T: Dist> NativeAtomicElement<T> {
    /// This PE's local elements, as the shared element macros need them (a raw slice pointer; see
    /// `UnsafeArray::local_raw_slice`).
    #[inline]
    fn __slice(&self) -> *mut [T] {
        self.array.array.local_raw_slice()
    }
}

impl<T: Dist> From<NativeAtomicElement<T>> for AtomicElement<T> {
    fn from(element: NativeAtomicElement<T>) -> AtomicElement<T> {
        AtomicElement::NativeAtomicElement(element)
    }
}

impl<T: Dist> NativeAtomicElement<T> {
    /// returns the value of the atomic element
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let val = elem.load();
    /// }
    ///```
    pub fn load(&self) -> T {
        impl_load!(self)
    }

    /// stores a value into the atomic element
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     elem.store(42);
    /// }
    ///```
    pub fn store(&self, val: T) {
        impl_store!(self, val);
    }

    /// Atomically replaces the current value with `val` and returns the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.swap(42);
    /// }
    ///```
    pub fn swap(&self, val: T) -> T {
        impl_swap!(self, val)
    }

    /// Performs an atomic compare and exchange operation on the atomic element.
    /// The operation succeeds if the current value is equal to `old`. If successful, it replaces the current value with `new` and returns the old value.
    /// If the current value is not equal to `old`, it returns the current value without making any changes.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let result = elem.compare_exchange(0, 42);
    /// }
    ///```
    pub fn compare_exchange(&self, old: T, new: T) -> Result<T, T> {
        impl_compare_exchange!(self, old, new)
    }

    /// Performs an atomic compare and exchange operation with an epsilon value.
    /// This operation succeeds if the absolute difference between the current value and `old` is strictly less than `eps`. If successful, it replaces the current value with `new` and returns the old value.
    /// If the absolute difference is greater than or equal to `eps`, it returns the current value without making any changes.
    /// The difference is taken as an unsigned magnitude, so it cannot wrap for signed types. An `eps` of zero (or a negative
    /// `eps`) therefore never succeeds, not even on an exact match; use [`compare_exchange`](Self::compare_exchange) for that.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<f64> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let result = elem.compare_exchange_epsilon(0.0, 1.0, 1e-9);
    /// }
    ///```
    pub fn compare_exchange_epsilon(&self, old: T, new: T, eps: T) -> Result<T, T> {
        impl_compare_exchange_eps!(self, old, new, eps)
    }

    /// Atomically adds `val` to the current value and returns the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_add(5);
    /// }
    ///```
    pub fn fetch_add(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_add, val)
    }

    /// Atomically subtracts `val` from the current value and returns the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_sub(1);
    /// }
    ///```
    pub fn fetch_sub(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_sub, val)
    }

    /// Atomically multiplies the current value by `val` and returns the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_mul(2);
    /// }
    ///```
    pub fn fetch_mul(&self, val: T) -> T {
        impl_mul_div!(self, * , val)
    }

    /// Atomically divides the current value by `val` and returns the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_div(2);
    /// }
    ///```
    pub fn fetch_div(&self, val: T) -> T {
        impl_mul_div!(self, /, val)
    }

    /// Atomically computes the remainder of the current value divided by `val` and returns the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_rem(3);
    /// }
    ///```
    pub fn fetch_rem(&self, val: T) -> T {
        impl_mul_div!(self, %, val)
    }

    /// Atomically shifts the current value left by `val` and returns the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_shl(1);
    /// }
    ///```
    pub fn fetch_shl(&self, val: T) -> T {
        //result.0 is old value, result.1 is new value
        impl_shift!(self, <<, val)
    }

    /// Atomically shifts the current value right by `val` and returns the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_shr(1);
    /// }
    ///```
    pub fn fetch_shr(&self, val: T) -> T {
        //result.0 is old value, result.1 is new value
        impl_shift!(self, >>, val)
    }
}

impl<T: ElementBitWiseOps + 'static> NativeAtomicElement<T> {
    /// Atomically performs a bitwise AND operation with `val` and returns the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_and(0xFF);
    /// }
    ///```
    pub fn fetch_and(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_and, val)
    }

    /// Atomically performs a bitwise OR operation with `val` and returns the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_or(0x01);
    /// }
    ///```
    pub fn fetch_or(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_or, val)
    }

    /// Atomically performs a bitwise XOR operation with `val` and returns the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_xor(0xFF);
    /// }
    ///```
    pub fn fetch_xor(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_xor, val)
    }
}

impl<T: std::cmp::PartialOrd + Dist + 'static> NativeAtomicElement<T> {
    /// Atomically sets the current value to the max of the current value and `val`, returning the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_max(10);
    /// }
    ///```
    pub fn fetch_max(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_max, val)
    }

    /// Atomically sets the current value to the min of the current value and `val`, returning the old value.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: AtomicArray<usize> = AtomicArray::new(&world, 100, Distribution::Block).block();
    /// if let AtomicArray::NativeAtomicArray(ref array) = array {
    ///     let local_data = array.local_data();
    ///     let elem = local_data.at(0);
    ///     let old = elem.fetch_min(10);
    /// }
    ///```
    pub fn fetch_min(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_min, val)
    }
}

impl<T: Dist + ElementArithmeticOps> AddAssign<T> for NativeAtomicElement<T> {
    fn add_assign(&mut self, val: T) {
        self.fetch_add(val);
    }
}

impl<T: Dist + ElementArithmeticOps> SubAssign<T> for NativeAtomicElement<T> {
    fn sub_assign(&mut self, val: T) {
        self.fetch_sub(val);
    }
}

impl<T: Dist + ElementArithmeticOps> MulAssign<T> for NativeAtomicElement<T> {
    fn mul_assign(&mut self, val: T) {
        self.fetch_mul(val);
    }
}

impl<T: Dist + ElementArithmeticOps> DivAssign<T> for NativeAtomicElement<T> {
    fn div_assign(&mut self, val: T) {
        self.fetch_div(val);
    }
}

impl<T: Dist + ElementArithmeticOps> RemAssign<T> for NativeAtomicElement<T> {
    fn rem_assign(&mut self, val: T) {
        self.fetch_rem(val);
    }
}

impl<T: Dist + ElementBitWiseOps> BitAndAssign<T> for NativeAtomicElement<T> {
    fn bitand_assign(&mut self, val: T) {
        self.fetch_and(val);
    }
}

impl<T: Dist + ElementBitWiseOps> BitOrAssign<T> for NativeAtomicElement<T> {
    fn bitor_assign(&mut self, val: T) {
        self.fetch_or(val);
    }
}

impl<T: Dist + ElementBitWiseOps> BitXorAssign<T> for NativeAtomicElement<T> {
    fn bitxor_assign(&mut self, val: T) {
        self.fetch_xor(val);
    }
}

impl<T: Dist + ElementShiftOps> ShlAssign<T> for NativeAtomicElement<T> {
    fn shl_assign(&mut self, val: T) {
        self.fetch_shl(val);
    }
}

impl<T: Dist + ElementShiftOps> ShrAssign<T> for NativeAtomicElement<T> {
    fn shr_assign(&mut self, val: T) {
        self.fetch_shr(val);
    }
}

impl<T: Dist + std::fmt::Debug> std::fmt::Debug for NativeAtomicElement<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{:?}", self.load())
    }
}

/// Borrowed reference to a single element of a [NativeAtomicArray].
/// Zero Darc clone/drop cost — holds a plain `&'a NativeAtomicArray<T>`.
#[doc(hidden)]
pub struct NativeAtomicElementRef<'a, T: Remote> {
    pub(crate) array: &'a NativeAtomicArray<T>,
    pub(crate) local_index: usize,
    /// pointer and length of this PE's local slice of `array`, when the creator already has them (an `AtomicLocalData`
    /// computes them once); otherwise each operation recomputes the slice from the array (a distribution-dependent
    /// index computation with divisions).
    ///
    /// This cannot go stale: the slice is a function of the memory region (allocated once for the life of the array and
    /// kept alive by the handle the cache was taken from), my_pe/num_pes, and the offset/size/distribution of the array
    /// handle itself.  `use_distribution` and `sub_array` return new handles and never change an existing one, and a
    /// conversion (`into_*`) waits for every outstanding handle to drop before it touches the memory.  Debug builds check
    /// the cached value against a recomputation on every access.
    pub(crate) cache: Option<(*mut T, usize)>,
}

// SAFETY: `cache` points into the local memory of `array` (borrowed for 'a) and is only used for atomic accesses.
unsafe impl<'a, T: Remote> Send for NativeAtomicElementRef<'a, T> {}
// SAFETY: as for `Send`: shared use from several threads only performs atomic operations through `cache`.
unsafe impl<'a, T: Remote> Sync for NativeAtomicElementRef<'a, T> {}

impl<'a, T: Dist> NativeAtomicElementRef<'a, T> {
    #[inline]
    fn __slice(&self) -> *mut [T] {
        match self.cache {
            Some((ptr, len)) => {
                #[cfg(debug_assertions)]
                {
                    let fresh = self.array.array.local_raw_slice();
                    debug_assert!(
                        fresh.cast::<T>() == ptr && fresh.len() == len,
                        "stale cached local slice in NativeAtomicElementRef"
                    );
                }
                std::ptr::slice_from_raw_parts_mut(ptr, len)
            }
            None => self.array.array.local_raw_slice(),
        }
    }
}

impl<'a, T: Dist> NativeAtomicElementRef<'a, T> {
    pub fn load(&self) -> T {
        impl_load!(self)
    }
    pub fn store(&self, val: T) {
        impl_store!(self, val);
    }
    pub fn swap(&self, val: T) -> T {
        impl_swap!(self, val)
    }
    pub fn compare_exchange(&self, old: T, new: T) -> Result<T, T> {
        impl_compare_exchange!(self, old, new)
    }
    pub fn compare_exchange_epsilon(&self, old: T, new: T, eps: T) -> Result<T, T> {
        impl_compare_exchange_eps!(self, old, new, eps)
    }
    pub fn fetch_add(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_add, val)
    }
    pub fn fetch_sub(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_sub, val)
    }
    pub fn fetch_mul(&self, val: T) -> T {
        impl_mul_div!(self, *, val)
    }
    pub fn fetch_div(&self, val: T) -> T {
        impl_mul_div!(self, /, val)
    }
    pub fn fetch_rem(&self, val: T) -> T {
        impl_mul_div!(self, %, val)
    }
    pub fn fetch_shl(&self, val: T) -> T {
        impl_shift!(self, <<, val)
    }
    pub fn fetch_shr(&self, val: T) -> T {
        impl_shift!(self, >>, val)
    }
}

impl<'a, T: ElementBitWiseOps + 'static> NativeAtomicElementRef<'a, T> {
    pub fn fetch_and(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_and, val)
    }
    pub fn fetch_or(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_or, val)
    }
    pub fn fetch_xor(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_xor, val)
    }
}

impl<'a, T: std::cmp::PartialOrd + Dist + 'static> NativeAtomicElementRef<'a, T> {
    pub fn fetch_max(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_max, val)
    }
    pub fn fetch_min(&self, val: T) -> T {
        impl_add_sub_and_or_xor!(self, fetch_min, val)
    }
}

impl<'a, T: Dist + ElementArithmeticOps> AddAssign<T> for NativeAtomicElementRef<'a, T> {
    fn add_assign(&mut self, val: T) {
        self.fetch_add(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> SubAssign<T> for NativeAtomicElementRef<'a, T> {
    fn sub_assign(&mut self, val: T) {
        self.fetch_sub(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> MulAssign<T> for NativeAtomicElementRef<'a, T> {
    fn mul_assign(&mut self, val: T) {
        self.fetch_mul(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> DivAssign<T> for NativeAtomicElementRef<'a, T> {
    fn div_assign(&mut self, val: T) {
        self.fetch_div(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> RemAssign<T> for NativeAtomicElementRef<'a, T> {
    fn rem_assign(&mut self, val: T) {
        self.fetch_rem(val);
    }
}
impl<'a, T: Dist + ElementBitWiseOps> BitAndAssign<T> for NativeAtomicElementRef<'a, T> {
    fn bitand_assign(&mut self, val: T) {
        self.fetch_and(val);
    }
}
impl<'a, T: Dist + ElementBitWiseOps> BitOrAssign<T> for NativeAtomicElementRef<'a, T> {
    fn bitor_assign(&mut self, val: T) {
        self.fetch_or(val);
    }
}
impl<'a, T: Dist + ElementBitWiseOps> BitXorAssign<T> for NativeAtomicElementRef<'a, T> {
    fn bitxor_assign(&mut self, val: T) {
        self.fetch_xor(val);
    }
}
impl<'a, T: Dist + ElementShiftOps> ShlAssign<T> for NativeAtomicElementRef<'a, T> {
    fn shl_assign(&mut self, val: T) {
        self.fetch_shl(val);
    }
}
impl<'a, T: Dist + ElementShiftOps> ShrAssign<T> for NativeAtomicElementRef<'a, T> {
    fn shr_assign(&mut self, val: T) {
        self.fetch_shr(val);
    }
}

impl<'a, T: Dist + std::fmt::Debug> std::fmt::Debug for NativeAtomicElementRef<'a, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{:?}", self.load())
    }
}
/// A variant of an [AtomicArray] providing atomic access for any integer type that has a corresponding Rust supported Atomic type (e.g. usize -> AtomicUsize)
///
/// Generally any operation on this array type will be performed via an internal runtime Active Message, i.e. direct RDMA operations are not allowed
///
/// You should not be directly interacting with this type, rather you should be operating on an [AtomicArray].

// #[lamellar_impl::AmDataRT(Clone, Debug)]
#[derive(crate::Deserialize, crate::Serialize, Clone, Debug)]
#[serde(bound = "T: Dist")]
pub struct NativeAtomicArray<T: Remote> {
    pub(crate) array: UnsafeArray<T>,
    pub(crate) orig_t: NativeAtomicType,
}

impl<T: Remote> crate::active_messaging::DarcSerde for NativeAtomicArray<T> {
    fn ser(&self, num_pes: usize, darcs: &mut Vec<RemotePtr>) {
        self.array.ser(num_pes, darcs);
    }
}

/// Internal runtime data struct used by the Lamellar runtime.
/// Not intended for direct use by library users.
#[lamellar_impl::AmDataRT(Clone, Debug)]
pub struct __NativeAtomicByteArray {
    pub(crate) array: __UnsafeByteArray,
    pub(crate) orig_t: NativeAtomicType,
}
impl __NativeAtomicByteArray {}

/// Internal runtime local-data wrapper for NativeAtomic arrays.
/// Not intended for direct use by library users.
/// Users should interact with the public `AtomicLocalData` API instead;
/// see [AtomicLocalData][crate::array::atomic::AtomicLocalData].
#[derive(Clone, Debug)]
pub struct __NativeAtomicLocalData<T: Remote> {
    // + NativeAtomicOps> {
    pub(crate) array: NativeAtomicArray<T>,
    start_index: usize,
    end_index: usize,
}

/// Internal iterator for `__NativeAtomicLocalData`.
/// Holds a reference to the array — no Darc operations occur per element.
#[derive(Debug)]
pub struct __NativeAtomicLocalDataIter<'a, T: Dist> {
    array: &'a NativeAtomicArray<T>,
    index: usize,
    end_index: usize,
}

impl<T: Dist> __NativeAtomicLocalData<T> {
    /// A handle to the atomic element at `index`, counted from the first element of this local data. The element's operations are atomic.
    pub fn at(&self, index: usize) -> NativeAtomicElementRef<'_, T> {
        NativeAtomicElementRef {
            array: &self.array,
            local_index: index,
            cache: None,
        }
    }

    /// Like [`at`](Self::at), for code written against a slice-like interface; the handle is the same.
    pub fn get_mut(&self, index: usize) -> Option<NativeAtomicElementRef<'_, T>> {
        Some(NativeAtomicElementRef {
            array: &self.array,
            local_index: index,
            cache: None,
        })
    }

    /// The number of elements in this local data.
    pub fn len(&self) -> usize {
        self.end_index - self.start_index
    }

    /// An iterator over handles to the atomic elements of this local data.
    pub fn iter(&self) -> __NativeAtomicLocalDataIter<'_, T> {
        __NativeAtomicLocalDataIter {
            array: &self.array,
            index: self.start_index,
            end_index: self.end_index,
        }
    }

    /// A view of the local elements from `start_index` up to (not including) `end_index`; `end_index` is clamped to the number of local elements.
    pub fn sub_data(&self, start_index: usize, end_index: usize) -> __NativeAtomicLocalData<T> {
        // `end_index` is clamped to the local length, as before. `start_index` must not exceed the clamped end:
        // `len()` is `end_index - start_index`, which otherwise wraps (the same class of bug as review finding
        // ARR-5). `start_index == end_index` is an empty window and allowed.
        let end_index = std::cmp::min(end_index, self.array.num_elems_local());
        assert!(
            start_index <= end_index,
            "sub_data range {start_index}..{end_index} is inverted (start > end) for a local length of {}",
            self.array.num_elems_local()
        );
        __NativeAtomicLocalData {
            array: self.array.clone(),
            start_index,
            end_index,
        }
    }

    /// This PE's local memory reinterpreted as a slice of `A`, when `A` has exactly the size and alignment of the array's element type (for example the plain integer type); `None` otherwise. Another PE may update the array while the slice is read.
    pub fn as_slice<A>(&self) -> Option<&[A]> {
        let layout_ok = match self.array.orig_t {
            NativeAtomicType::U8 => layout_matches::<A, u8>(),
            NativeAtomicType::U16 => layout_matches::<A, u16>(),
            NativeAtomicType::U32 => layout_matches::<A, u32>(),
            NativeAtomicType::U64 => layout_matches::<A, u64>(),
            NativeAtomicType::Usize => layout_matches::<A, usize>(),
            NativeAtomicType::I8 => layout_matches::<A, i8>(),
            NativeAtomicType::I16 => layout_matches::<A, i16>(),
            NativeAtomicType::I32 => layout_matches::<A, i32>(),
            NativeAtomicType::I64 => layout_matches::<A, i64>(),
            NativeAtomicType::Isize => layout_matches::<A, isize>(),
        };
        if !layout_ok {
            return None;
        }
        // A raw view of the local segment: no `&mut [T]` (as `local_as_mut_slice` would make) over memory that other
        // threads and PEs update atomically.
        let local = self.array.array.local_raw_slice();
        // SAFETY: `local` is this PE's live local segment, valid for reads of `local.len()` elements of `T` while
        // `self.array` (borrowed through `&self`) lives, and `A` has `T`'s size and alignment (checked above), so the
        // cast covers exactly those bytes. NOT fully justified: with `A` a plain integer the shared slice races with
        // atomic updates from other threads and PEs; with `A` the matching atomic type it is sound (ARR-AS1, public API).
        Some(unsafe { std::slice::from_raw_parts(local.cast::<A>().cast_const(), local.len()) })
    }

    // pub fn load_iter(&self) -> NativeAtomicLocalDataIter<T> {
    //     NativeAtomicLocalDataIter {
    //         array: self.array.clone(),
    //         index: 0,
    //     }
    // }

    /// Folds `op` over this local data from the first element to the last, loading each element atomically with
    /// `Ordering::SeqCst`, as `NativeAtomicElementRef::load` does. Gives the result of
    /// `self.iter().map(|e| e.load()).reduce(op)`, but resolves the local slice once rather than once per element.
    pub(crate) fn reduce_loads<Op>(&self, op: Op) -> Option<T>
    where
        Op: Fn(T, T) -> T,
    {
        let local = self.array.array.local_raw_slice();
        let range = self.start_index..self.end_index;
        macro_rules! fold_as {
            ($A:ty, $B:ty) => {{
                // SAFETY: as in `impl_load`: `local` is this PE's live local segment, kept alive by `self.array`
                // (borrowed for the whole fold); `orig_t` names the element's atomic type; every access is atomic,
                // through `$B`.
                let atomics: &[$B] = unsafe { slice_as_atomic!($A, $B, local) };
                atomics[range]
                    .iter()
                    // SAFETY: `orig_t` records that `T` is `$A`, so the loaded bits are a valid `T`.
                    .map(|a| unsafe { *std::ptr::from_ref::<$A>(&a.load(Ordering::SeqCst)).cast::<T>() })
                    .reduce(op)
            }};
        }
        match self.array.orig_t {
            NativeAtomicType::I8 => fold_as!(i8, AtomicI8),
            NativeAtomicType::I16 => fold_as!(i16, AtomicI16),
            NativeAtomicType::I32 => fold_as!(i32, AtomicI32),
            NativeAtomicType::I64 => fold_as!(i64, AtomicI64),
            NativeAtomicType::Isize => fold_as!(isize, AtomicIsize),
            NativeAtomicType::U8 => fold_as!(u8, AtomicU8),
            NativeAtomicType::U16 => fold_as!(u16, AtomicU16),
            NativeAtomicType::U32 => fold_as!(u32, AtomicU32),
            NativeAtomicType::U64 => fold_as!(u64, AtomicU64),
            NativeAtomicType::Usize => fold_as!(usize, AtomicUsize),
        }
    }
}

impl<T: Dist + serde::Serialize> serde::Serialize for __NativeAtomicLocalData<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.len()))?;
        for i in 0..self.len() {
            seq.serialize_element(&self.at(i).load())?;
        }
        seq.end()
    }
}

impl<'a, T: Dist> IntoIterator for &'a __NativeAtomicLocalData<T> {
    type Item = NativeAtomicElementRef<'a, T>;
    type IntoIter = __NativeAtomicLocalDataIter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        __NativeAtomicLocalDataIter {
            array: &self.array,
            index: self.start_index,
            end_index: self.end_index,
        }
    }
}

impl<'a, T: Dist> Iterator for __NativeAtomicLocalDataIter<'a, T> {
    type Item = NativeAtomicElementRef<'a, T>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.index < self.end_index {
            let index = self.index;
            self.index += 1;
            Some(NativeAtomicElementRef {
                array: self.array,
                local_index: index,
                cache: None,
            })
        } else {
            None
        }
    }
}

impl<T: Dist + ArrayOps + std::default::Default> NativeAtomicArray<T> {
    // Send + Copy  == Dist
    pub(crate) fn new_internal<U: Clone + Into<IntoLamellarTeam>>(
        team: U,
        array_size: usize,
        distribution: Distribution,
    ) -> NativeAtomicArrayHandle<T> {
        // println!("new native atomic array 1");
        // let array = UnsafeArray::new(team.clone(), array_size, distribution);
        // array.block_on_outstanding(DarcMode::NativeAtomicArray);

        // NativeAtomicArray {
        //     array: array,
        //     orig_t: NativeAtomicType::of::<T>(),
        // }
        let team = team.into().team.clone();
        NativeAtomicArrayHandle {
            team: team.clone(),
            launched: false,
            creation_future: Box::pin(UnsafeArray::async_new(
                team,
                array_size,
                distribution,
                DarcMode::NativeAtomicArray,
            )),
        }
    }
}

#[doc(hidden)]
impl<T: Dist> NativeAtomicArray<T> {
    pub fn native_type(&self) -> NativeAtomicType {
        self.orig_t
    }
    pub(crate) fn get_element(&self, index: usize) -> Option<NativeAtomicElement<T>> {
        // SAFETY: only the slice length is read; no element data is accessed.
        if index < unsafe { self.__local_as_slice().len() } {
            //We are only directly accessing the local slice for its len
            Some(NativeAtomicElement {
                array: self.clone(),
                local_index: index,
            })
        } else {
            None
        }
    }

    /// An element reference that uses the caller's already computed local slice (`ptr`, `len`) instead of recomputing
    /// it on every operation.  `index` must be below `len`.
    pub(crate) fn get_element_ref_cached(
        &self,
        index: usize,
        ptr: *mut T,
        len: usize,
    ) -> NativeAtomicElementRef<'_, T> {
        debug_assert!(index < len);
        NativeAtomicElementRef {
            array: self,
            local_index: index,
            cache: Some((ptr, len)),
        }
    }

    pub(crate) fn get_element_ref(&self, index: usize) -> Option<NativeAtomicElementRef<'_, T>> {
        // SAFETY: only the slice length is read; no element data is accessed.
        if index < unsafe { self.__local_as_slice().len() } {
            Some(NativeAtomicElementRef {
                array: self,
                local_index: index,
                cache: None,
            })
        } else {
            None
        }
    }
}

#[doc(hidden)]
impl<T: Dist> NativeAtomicArray<T> {
    pub fn use_distribution(self, distribution: Distribution) -> Self {
        NativeAtomicArray {
            array: self.array.use_distribution(distribution),
            orig_t: self.orig_t,
        }
    }

    pub fn local_data(&self) -> __NativeAtomicLocalData<T> {
        __NativeAtomicLocalData {
            array: self.clone(),
            start_index: 0,
            end_index: self.array.num_elems_local(),
        }
    }

    pub fn mut_local_data(&self) -> __NativeAtomicLocalData<T> {
        __NativeAtomicLocalData {
            array: self.clone(),
            start_index: 0,
            end_index: self.array.num_elems_local(),
        }
    }

    /// # Safety
    ///
    /// The returned slice aliases the PE-local array memory; the caller must ensure no other
    /// access (local or remote) to this PE's data conflicts with it for as long as it is used.
    pub(crate) unsafe fn __local_as_slice(&self) -> &[T] {
        // SAFETY: `local_raw_slice` is this PE's live local segment (in bounds and aligned for `T` while the array
        // lives); this fn's caller guarantees no conflicting access while the shared slice is used. Built from the raw
        // pointer, not through `local_as_mut_slice`, so no `&mut [T]` is formed over memory others may be reading.
        unsafe { &*self.array.local_raw_slice() }
    }

    /// # Safety
    ///
    /// The returned slice aliases the PE-local array memory; the caller must ensure no other
    /// access (local or remote) to this PE's data conflicts with it for as long as it is used.
    #[expect(
        clippy::mut_from_ref,
        reason = "unsafe fn: the # Safety contract makes the caller guarantee the returned &mut is the only live reference to that memory"
    )]
    pub(crate) unsafe fn __local_as_mut_slice(&self) -> &mut [T] {
        // SAFETY: forwarded from this function's contract; the caller upholds the no-conflicting-access requirement.
        unsafe { self.array.local_as_mut_slice() }
    }

    pub fn into_unsafe(self) -> IntoUnsafeArrayHandle<T> {
        // println!("native into_unsafe");
        // self.array.into()

        IntoUnsafeArrayHandle {
            team: self.array.inner.data.team.clone(),
            launched: false,
            outstanding_future: Box::pin(self.async_into()),
        }
    }

    /// Convert this array into a strict [NetworkAtomicArray], where every element update is performed by the NIC.
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the array to await/block the handle, otherwise deadlock will occur.
    pub fn into_network_atomic(self) -> IntoNetworkAtomicArrayHandle<T> {
        self.array.into_network_atomic()
    }

    pub fn into_read_only(self) -> IntoReadOnlyArrayHandle<T> {
        // println!("native into_read_only");
        self.array.into_read_only()
    }
}

impl<T: Dist + ArrayOps + Default> AsyncTeamFrom<(Vec<T>, Distribution)> for NativeAtomicArray<T> {
    async fn team_from(input: (Vec<T>, Distribution), team: &Arc<LamellarTeam>) -> Self {
        let array: UnsafeArray<T> = AsyncTeamInto::team_into(input, team).await;
        array.async_into().await
    }
}

impl<T: Dist> AsyncFrom<UnsafeArray<T>> for NativeAtomicArray<T> {
    async fn async_from(array: UnsafeArray<T>) -> Self {
        // println!("native from unsafe");
        array
            .await_on_outstanding(DarcMode::NativeAtomicArray)
            .await;

        NativeAtomicArray {
            array,
            orig_t: NativeAtomicType::of::<T>(),
        }
    }
}

impl<T: Dist> From<NativeAtomicArray<T>> for __NativeAtomicByteArray {
    fn from(array: NativeAtomicArray<T>) -> Self {
        __NativeAtomicByteArray {
            array: array.array.into(),
            orig_t: array.orig_t,
        }
    }
}

impl<T: Dist> From<NativeAtomicArray<T>> for LamellarByteArray {
    fn from(array: NativeAtomicArray<T>) -> Self {
        LamellarByteArray::NativeAtomicArray(__NativeAtomicByteArray {
            array: array.array.into(),
            orig_t: array.orig_t,
        })
    }
}

impl<T: Dist> From<LamellarByteArray> for NativeAtomicArray<T> {
    fn from(array: LamellarByteArray) -> Self {
        if let LamellarByteArray::NativeAtomicArray(array) = array {
            array.into()
        } else {
            panic!("Expected LamellarByteArray::NativeAtomicArray")
        }
    }
}

impl<T: Dist> From<NativeAtomicArray<T>> for __AtomicByteArray {
    fn from(array: NativeAtomicArray<T>) -> Self {
        __AtomicByteArray::NativeAtomicByteArray(__NativeAtomicByteArray {
            array: array.array.into(),
            orig_t: array.orig_t,
        })
    }
}

impl<T: Dist> From<__NativeAtomicByteArray> for NativeAtomicArray<T> {
    fn from(array: __NativeAtomicByteArray) -> Self {
        NativeAtomicArray {
            array: array.array.into(),
            orig_t: array.orig_t,
        }
    }
}

impl<T: Dist> From<&__NativeAtomicByteArray> for NativeAtomicArray<T> {
    fn from(array: &__NativeAtomicByteArray) -> Self {
        array.clone().into()
    }
}
impl<T: Dist> From<&mut __NativeAtomicByteArray> for NativeAtomicArray<T> {
    fn from(array: &mut __NativeAtomicByteArray) -> Self {
        array.clone().into()
    }
}

impl<T: Dist> From<__NativeAtomicByteArray> for AtomicArray<T> {
    fn from(array: __NativeAtomicByteArray) -> Self {
        NativeAtomicArray {
            array: array.array.into(),
            orig_t: array.orig_t,
        }
        .into()
    }
}
impl<T: Dist> From<&__NativeAtomicByteArray> for AtomicArray<T> {
    fn from(array: &__NativeAtomicByteArray) -> Self {
        array.clone().into()
    }
}
impl<T: Dist> From<&mut __NativeAtomicByteArray> for AtomicArray<T> {
    fn from(array: &mut __NativeAtomicByteArray) -> Self {
        array.clone().into()
    }
}

impl<T: Dist> private::ArrayExecAm<T> for NativeAtomicArray<T> {
    fn team_rt(&self) -> Darc<LamellarTeamRT> {
        self.array.team_rt()
    }
    fn team_counters(&self) -> Arc<AMCounters> {
        self.array.team_counters()
    }
}

impl<T: Dist> private::LamellarArrayPrivate<T> for NativeAtomicArray<T> {
    fn inner_array(&self) -> &UnsafeArray<T> {
        &self.array
    }
    fn local_as_ptr(&self) -> *const T {
        self.array.local_as_mut_ptr()
    }
    fn local_as_mut_ptr(&self) -> *mut T {
        self.array.local_as_mut_ptr()
    }
    fn pe_for_dist_index(&self, index: usize) -> Option<usize> {
        self.array.pe_for_dist_index(index)
    }
    fn pe_offset_for_dist_index(&self, pe: usize, index: usize) -> Option<usize> {
        self.array.pe_offset_for_dist_index(pe, index)
    }
    unsafe fn into_inner(self) -> UnsafeArray<T> {
        self.array
    }
    fn as_lamellar_byte_array(&self) -> LamellarByteArray {
        self.clone().into()
    }
}

impl<T: Dist> ActiveMessaging for NativeAtomicArray<T> {
    type SinglePeAmHandle<R: AmDist> = AmHandle<R>;
    type MultiAmHandle<R: AmDist> = MultiAmHandle<R>;
    type LocalAmHandle<L> = LocalAmHandle<L>;
    fn exec_am_all<F>(&self, am: F) -> Self::MultiAmHandle<F::Output>
    where
        F: RemoteActiveMessage + LamellarAM + Serde + AmDist,
    {
        self.array.exec_am_all_tg(am)
    }
    fn exec_am_pe<F>(&self, pe: usize, am: F) -> Self::SinglePeAmHandle<F::Output>
    where
        F: RemoteActiveMessage + LamellarAM + Serde + AmDist,
    {
        self.array.exec_am_pe_tg(pe, am)
    }
    fn exec_am_local<F>(&self, am: F) -> Self::LocalAmHandle<F::Output>
    where
        F: LamellarActiveMessage + LocalAM + 'static,
    {
        self.array.exec_am_local_tg(am)
    }
    fn wait_all(&self) {
        self.array.wait_all()
    }
    fn await_all(&self) -> impl Future<Output = ()> + Send {
        self.array.await_all()
    }
    fn barrier(&self) {
        self.array.barrier()
    }
    fn async_barrier(&self) -> BarrierHandle {
        self.array.async_barrier()
    }
    fn spawn<F>(&self, f: F) -> LamellarTask<F::Output>
    where
        F: Future<Output: Send> + Send + 'static,
    {
        self.array.spawn(f)
    }
    fn block_on<F: Future>(&self, f: F) -> F::Output {
        self.array.block_on(f)
    }
    fn block_on_all<I>(&self, iter: I) -> Vec<<<I as IntoIterator>::Item as Future>::Output>
    where
        I: IntoIterator,
        <I as IntoIterator>::Item: Future + Send + 'static,
        <<I as IntoIterator>::Item as Future>::Output: Send,
    {
        self.array.block_on_all(iter)
    }
}

impl<T: Dist> LamellarArray<T> for NativeAtomicArray<T> {
    fn len(&self) -> usize {
        self.array.len()
    }
    fn num_elems_local(&self) -> usize {
        self.array.num_elems_local()
    }
    fn pe_and_offset_for_global_index(&self, index: usize) -> Option<(usize, usize)> {
        self.array.pe_and_offset_for_global_index(index)
    }
    fn first_global_index_for_pe(&self, pe: usize) -> Option<usize> {
        self.array.first_global_index_for_pe(pe)
    }

    fn last_global_index_for_pe(&self, pe: usize) -> Option<usize> {
        self.array.last_global_index_for_pe(pe)
    }
}

impl<T: Dist> LamellarEnv for NativeAtomicArray<T> {
    fn my_pe(&self) -> usize {
        LamellarEnv::my_pe(&self.array)
    }

    fn num_pes(&self) -> usize {
        LamellarEnv::num_pes(&self.array)
    }

    fn num_threads_per_pe(&self) -> usize {
        self.array.team_rt().num_threads()
    }
    fn world(&self) -> Arc<LamellarTeam> {
        self.array.team_rt().world()
    }
    fn team(&self) -> Arc<LamellarTeam> {
        self.array.team_rt().team()
    }
}

impl<T: Dist> LamellarWrite for NativeAtomicArray<T> {}

impl<T: Dist> LamellarRead for NativeAtomicArray<T> {}

impl<T: Dist> SubArray<T> for NativeAtomicArray<T> {
    type Array = NativeAtomicArray<T>;
    fn sub_array<R: std::ops::RangeBounds<usize>>(&self, range: R) -> Self::Array {
        NativeAtomicArray {
            array: self.array.sub_array(range),
            orig_t: self.orig_t,
        }
    }
    fn global_index(&self, sub_index: usize) -> usize {
        self.array.global_index(sub_index)
    }
}

impl<T: Dist + std::fmt::Debug> NativeAtomicArray<T> {
    #[doc(hidden)]
    pub fn print(&self) {
        self.array.print();
    }
}

impl<T: Dist + std::fmt::Debug> ArrayPrint<T> for NativeAtomicArray<T> {
    fn print(&self) {
        self.array.print()
    }
}

impl<T: Dist + AmDist + 'static> NativeAtomicArray<T> {
    #[doc(hidden)]
    pub fn registered_reduce(&self, op: &str) -> crate::array::ArrayReduceHandle<T> {
        self.array.reduce_data_user(op, self.clone().into())
    }
}
impl<T: Dist + AmDist + ElementArithmeticOps + 'static> NativeAtomicArray<T> {
    #[doc(hidden)]
    pub fn sum(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => {
                self.array
                    .reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                        self.clone().into(),
                        scalar_type,
                        BuiltinOp::Sum,
                    )))
            }
            None => self.array.reduce_data_user("sum", self.clone().into()),
        }
    }
    #[doc(hidden)]
    pub fn prod(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => {
                self.array
                    .reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                        self.clone().into(),
                        scalar_type,
                        BuiltinOp::Prod,
                    )))
            }
            None => self.array.reduce_data_user("prod", self.clone().into()),
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Like [`sum`](Self::sum), but each PE may add its local elements in a different order from a left-to-right fold (eight independent
    /// accumulators), which lets the loop vectorise. The result is identical for integers; for floating point it can differ from
    /// `sum` in the last bits, so use it where that is acceptable. The values from the different PEs are still combined in a fixed order.
    #[doc(hidden)]
    pub fn sum_fast(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => {
                self.array
                    .reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                        self.clone().into(),
                        scalar_type,
                        BuiltinOp::SumFast,
                    )))
            }
            None => self.array.reduce_data_user("sum", self.clone().into()),
        }
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Like [`prod`](Self::prod), but each PE may multiply its local elements in a different order from a left-to-right fold (eight independent
    /// accumulators), which lets the loop vectorise. The result is identical for integers; for floating point it can differ from
    /// `prod` in the last bits, so use it where that is acceptable. The values from the different PEs are still combined in a fixed order.
    #[doc(hidden)]
    pub fn prod_fast(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => {
                self.array
                    .reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                        self.clone().into(),
                        scalar_type,
                        BuiltinOp::ProdFast,
                    )))
            }
            None => self.array.reduce_data_user("prod", self.clone().into()),
        }
    }
}
impl<T: Dist + AmDist + ElementComparePartialEqOps + 'static> NativeAtomicArray<T> {
    #[doc(hidden)]
    pub fn max(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => {
                self.array
                    .reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                        self.clone().into(),
                        scalar_type,
                        BuiltinOp::Max,
                    )))
            }
            None => self.array.reduce_data_user("max", self.clone().into()),
        }
    }
    #[doc(hidden)]
    pub fn min(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => {
                self.array
                    .reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                        self.clone().into(),
                        scalar_type,
                        BuiltinOp::Min,
                    )))
            }
            None => self.array.reduce_data_user("min", self.clone().into()),
        }
    }
}
impl<T: Dist + AmDist + ElementBitWiseOps + 'static> NativeAtomicArray<T> {
    #[doc(hidden)]
    pub fn and(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => {
                self.array
                    .reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                        self.clone().into(),
                        scalar_type,
                        BuiltinOp::And,
                    )))
            }
            None => self.array.reduce_data_user("and", self.clone().into()),
        }
    }
    #[doc(hidden)]
    pub fn or(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => {
                self.array
                    .reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                        self.clone().into(),
                        scalar_type,
                        BuiltinOp::Or,
                    )))
            }
            None => self.array.reduce_data_user("or", self.clone().into()),
        }
    }
    #[doc(hidden)]
    pub fn xor(&self) -> crate::array::ArrayReduceHandle<T> {
        match ScalarType::get_type::<T>() {
            Some((scalar_type, _)) => {
                self.array
                    .reduce_data(Arc::new(ScalarBuiltinReductionAm::new(
                        self.clone().into(),
                        scalar_type,
                        BuiltinOp::Xor,
                    )))
            }
            None => self.array.reduce_data_user("xor", self.clone().into()),
        }
    }
}

// ALIGN_CHECK: array memory is allocated with `align_of::<T>()` of the element type, but `AtomicN::from_ptr` needs
// `align_of::<AtomicN>()`, which can be larger on some targets (e.g. `AtomicU64` on 32-bit x86). The element
// accesses in `NativeAtomicType` and `NetworkAtomicType` rely on the two being equal, so check it at compile time.
const _: () = {
    use std::mem::align_of;
    assert!(align_of::<AtomicI8>() == align_of::<i8>());
    assert!(align_of::<AtomicI16>() == align_of::<i16>());
    assert!(align_of::<AtomicI32>() == align_of::<i32>());
    assert!(align_of::<AtomicI64>() == align_of::<i64>());
    assert!(align_of::<AtomicIsize>() == align_of::<isize>());
    assert!(align_of::<AtomicU8>() == align_of::<u8>());
    assert!(align_of::<AtomicU16>() == align_of::<u16>());
    assert!(align_of::<AtomicU32>() == align_of::<u32>());
    assert!(align_of::<AtomicU64>() == align_of::<u64>());
    assert!(align_of::<AtomicUsize>() == align_of::<usize>());
};

//for use within RDMA active messages to atomically read/write values
/// `NativeAtomicType` represents the various native atomic types supported in Rust (like AtomicI8, AtomicUsize, etc.)
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug)]
pub enum NativeAtomicType {
    /// Represents an `AtomicI8`
    I8,
    /// Represents an `AtomicI16`
    I16,
    /// Represents an `AtomicI32`
    I32,
    /// Represents an `AtomicI64`
    I64,
    /// Represents an `AtomicIsize`
    Isize,
    /// Represents an `AtomicU8`
    U8,
    /// Represents an `AtomicU16`
    U16,
    /// Represents an `AtomicU32`
    U32,
    /// Represents an `AtomicU64`
    U64,
    /// Represents an `AtomicUsize`
    Usize,
}

impl NativeAtomicType {
    pub(crate) fn of<T: 'static>() -> NativeAtomicType {
        let t = TypeId::of::<T>();
        if t == TypeId::of::<i8>() {
            NativeAtomicType::I8
        } else if t == TypeId::of::<i16>() {
            NativeAtomicType::I16
        } else if t == TypeId::of::<i32>() {
            NativeAtomicType::I32
        } else if t == TypeId::of::<i64>() {
            NativeAtomicType::I64
        } else if t == TypeId::of::<isize>() {
            NativeAtomicType::Isize
        } else if t == TypeId::of::<u8>() {
            NativeAtomicType::U8
        } else if t == TypeId::of::<u16>() {
            NativeAtomicType::U16
        } else if t == TypeId::of::<u32>() {
            NativeAtomicType::U32
        } else if t == TypeId::of::<u64>() {
            NativeAtomicType::U64
        } else if t == TypeId::of::<usize>() {
            NativeAtomicType::Usize
        } else {
            panic!("invalid native atomic type!")
        }
    }
    fn size(&self) -> usize {
        match self {
            NativeAtomicType::I8 => std::mem::size_of::<i8>(),
            NativeAtomicType::I16 => std::mem::size_of::<i16>(),
            NativeAtomicType::I32 => std::mem::size_of::<i32>(),
            NativeAtomicType::I64 => std::mem::size_of::<i64>(),
            NativeAtomicType::Isize => std::mem::size_of::<isize>(),
            NativeAtomicType::U8 => std::mem::size_of::<u8>(),
            NativeAtomicType::U16 => std::mem::size_of::<u16>(),
            NativeAtomicType::U32 => std::mem::size_of::<u32>(),
            NativeAtomicType::U64 => std::mem::size_of::<u64>(),
            NativeAtomicType::Usize => std::mem::size_of::<usize>(),
        }
    }
    /// Atomically loads the element at `src_addr` and writes its bytes to `dst_addr`.
    ///
    /// # Safety
    /// `src_addr` must point to a live element of the integer type named by `self`, aligned for its atomic type
    /// (array element memory is), and every concurrent access to it must be atomic. `dst_addr` must be valid for
    /// writes of that many bytes; it needs no alignment.
    unsafe fn load(&self, src_addr: *mut u8, dst_addr: *mut u8) {
        match self {
            NativeAtomicType::I8 => {
                // SAFETY: `src_addr` is a live, aligned `i8` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicI8::from_ptr(src_addr.cast::<i8>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `i8` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<i8>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
            NativeAtomicType::I16 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `src_addr` is a live, aligned `i16` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicI16::from_ptr(src_addr.cast::<i16>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `i16` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<i16>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
            NativeAtomicType::I32 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `src_addr` is a live, aligned `i32` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicI32::from_ptr(src_addr.cast::<i32>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `i32` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<i32>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
            NativeAtomicType::I64 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `src_addr` is a live, aligned `i64` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicI64::from_ptr(src_addr.cast::<i64>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `i64` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<i64>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
            NativeAtomicType::Isize => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `src_addr` is a live, aligned `isize` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicIsize::from_ptr(src_addr.cast::<isize>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `isize` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<isize>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
            NativeAtomicType::U8 => {
                // SAFETY: `src_addr` is a live, aligned `u8` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicU8::from_ptr(src_addr.cast::<u8>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `u8` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<u8>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
            NativeAtomicType::U16 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `src_addr` is a live, aligned `u16` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicU16::from_ptr(src_addr.cast::<u16>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `u16` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<u16>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
            NativeAtomicType::U32 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `src_addr` is a live, aligned `u32` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicU32::from_ptr(src_addr.cast::<u32>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `u32` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<u32>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
            NativeAtomicType::U64 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `src_addr` is a live, aligned `u64` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicU64::from_ptr(src_addr.cast::<u64>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `u64` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<u64>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
            NativeAtomicType::Usize => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `src_addr` is a live, aligned `usize` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicUsize::from_ptr(src_addr.cast::<usize>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `usize` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<usize>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
        }
    }

    /// Reads one element's bytes from `src_addr` and atomically stores them at `dst_addr`.
    ///
    /// # Safety
    /// `dst_addr` must point to a live element of the integer type named by `self`, aligned for its atomic type
    /// (array element memory is), and every concurrent access to it must be atomic. `src_addr` must be valid for
    /// reads of that many bytes; it needs no alignment.
    unsafe fn store(&self, src_addr: *const u8, dst_addr: *mut u8) {
        match self {
            NativeAtomicType::I8 => {
                // SAFETY: `src_addr` is valid for an unaligned read of one `i8` (this fn's contract).
                let src = unsafe { src_addr.cast::<i8>().read_unaligned() };
                // SAFETY: `dst_addr` is a live, aligned `i8` accessed only atomically (this fn's contract).
                let dst = unsafe { AtomicI8::from_ptr(dst_addr.cast::<i8>()) };
                dst.store(src, Ordering::SeqCst);
            }
            NativeAtomicType::I16 => {
                // SAFETY: `src_addr` is valid for an unaligned read of one `i16` (this fn's contract).
                let src = unsafe { src_addr.cast::<i16>().read_unaligned() };
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `dst_addr` is a live, aligned `i16` accessed only atomically (this fn's contract).
                let dst = unsafe { AtomicI16::from_ptr(dst_addr.cast::<i16>()) };
                dst.store(src, Ordering::SeqCst);
            }
            NativeAtomicType::I32 => {
                // SAFETY: `src_addr` is valid for an unaligned read of one `i32` (this fn's contract).
                let src = unsafe { src_addr.cast::<i32>().read_unaligned() };
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `dst_addr` is a live, aligned `i32` accessed only atomically (this fn's contract).
                let dst = unsafe { AtomicI32::from_ptr(dst_addr.cast::<i32>()) };
                dst.store(src, Ordering::SeqCst);
            }
            NativeAtomicType::I64 => {
                // SAFETY: `src_addr` is valid for an unaligned read of one `i64` (this fn's contract).
                let src = unsafe { src_addr.cast::<i64>().read_unaligned() };
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `dst_addr` is a live, aligned `i64` accessed only atomically (this fn's contract).
                let dst = unsafe { AtomicI64::from_ptr(dst_addr.cast::<i64>()) };
                dst.store(src, Ordering::SeqCst);
            }
            NativeAtomicType::Isize => {
                // SAFETY: `src_addr` is valid for an unaligned read of one `isize` (this fn's contract).
                let src = unsafe { src_addr.cast::<isize>().read_unaligned() };
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `dst_addr` is a live, aligned `isize` accessed only atomically (this fn's contract).
                let dst = unsafe { AtomicIsize::from_ptr(dst_addr.cast::<isize>()) };
                dst.store(src, Ordering::SeqCst);
            }
            NativeAtomicType::U8 => {
                // SAFETY: `src_addr` is valid for an unaligned read of one `u8` (this fn's contract).
                let src = unsafe { src_addr.cast::<u8>().read_unaligned() };
                // SAFETY: `dst_addr` is a live, aligned `u8` accessed only atomically (this fn's contract).
                let dst = unsafe { AtomicU8::from_ptr(dst_addr.cast::<u8>()) };
                dst.store(src, Ordering::SeqCst);
            }
            NativeAtomicType::U16 => {
                // SAFETY: `src_addr` is valid for an unaligned read of one `u16` (this fn's contract).
                let src = unsafe { src_addr.cast::<u16>().read_unaligned() };
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `dst_addr` is a live, aligned `u16` accessed only atomically (this fn's contract).
                let dst = unsafe { AtomicU16::from_ptr(dst_addr.cast::<u16>()) };
                dst.store(src, Ordering::SeqCst);
            }
            NativeAtomicType::U32 => {
                // SAFETY: `src_addr` is valid for an unaligned read of one `u32` (this fn's contract).
                let src = unsafe { src_addr.cast::<u32>().read_unaligned() };
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `dst_addr` is a live, aligned `u32` accessed only atomically (this fn's contract).
                let dst = unsafe { AtomicU32::from_ptr(dst_addr.cast::<u32>()) };
                dst.store(src, Ordering::SeqCst);
            }
            NativeAtomicType::U64 => {
                // SAFETY: `src_addr` is valid for an unaligned read of one `u64` (this fn's contract).
                let src = unsafe { src_addr.cast::<u64>().read_unaligned() };
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `dst_addr` is a live, aligned `u64` accessed only atomically (this fn's contract).
                let dst = unsafe { AtomicU64::from_ptr(dst_addr.cast::<u64>()) };
                dst.store(src, Ordering::SeqCst);
            }
            NativeAtomicType::Usize => {
                // SAFETY: `src_addr` is valid for an unaligned read of one `usize` (this fn's contract).
                let src = unsafe { src_addr.cast::<usize>().read_unaligned() };
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see ALIGN_CHECK)"
                )]
                // SAFETY: `dst_addr` is a live, aligned `usize` accessed only atomically (this fn's contract).
                let dst = unsafe { AtomicUsize::from_ptr(dst_addr.cast::<usize>()) };
                dst.store(src, Ordering::SeqCst);
            }
        }
    }
}

/// Whether `[A]` can be a view of a native atomic array's elements of type `E`: the layout must match exactly.
///
/// Both alignment and size are compared. Comparing only alignment would accept an `A` of the same alignment but a
/// different size, and the view would then use the wrong stride.
pub(crate) fn layout_matches<A, E>() -> bool {
    std::mem::align_of::<A>() == std::mem::align_of::<E>()
        && std::mem::size_of::<A>() == std::mem::size_of::<E>()
}

#[cfg(test)]
mod layout_tests {
    use super::layout_matches;

    #[test]
    fn identical_layout_matches() {
        assert!(layout_matches::<u64, u64>());
        assert!(layout_matches::<f32, u32>());
        assert!(layout_matches::<i8, u8>());
    }

    #[test]
    fn smaller_alignment_is_rejected_without_underflow() {
        // The old check computed `align_of::<A>() - align_of::<E>()` on `usize`, which panics under overflow checks.
        assert!(!layout_matches::<u8, u64>());
        assert!(!layout_matches::<u16, usize>());
    }

    #[test]
    fn same_alignment_different_size_is_rejected() {
        // Same alignment as `u64` but twice the size: the old alignment-only check accepted this.
        const { assert!(std::mem::align_of::<(u64, u64)>() == std::mem::align_of::<u64>()) };
        assert!(!layout_matches::<(u64, u64), u64>());
        assert!(!layout_matches::<[u32; 2], u64>());
    }
}
