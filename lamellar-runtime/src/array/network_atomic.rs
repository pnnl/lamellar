#![deny(unsafe_op_in_unsafe_fn)]
mod handle;
pub use handle::NetworkAtomicArrayHandle;

pub(crate) mod collective;
pub(crate) mod iteration;
pub(crate) mod operations;
mod rdma;
use crate::array::native_atomic::NativeAtomicType;
use crate::array::network_atomic::operations::{
    LocalOpKind, nic_element_compare_exchange, nic_element_compare_exchange_epsilon, nic_element_op,
};
use crate::array::private::ArrayExecAm;
use crate::array::r#unsafe::__UnsafeByteArray;
use crate::array::r#unsafe::UnsafeAtomicOpSupport;
use crate::array::r#unsafe::UnsafeCollectiveSupport;
use crate::array::*;
use crate::barrier::BarrierHandle;
use crate::darc::DarcMode;
use crate::lamellae::{AtomicOpType, CommInfo};
use crate::lamellar_team::{IntoLamellarTeam, LamellarTeamRT};
use crate::memregion::Dist;
use crate::scheduler::LamellarTask;
use crate::{Darc, Remote};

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

// macro_rules! impl_atomic_ops{
//     { $A:ty, $B:ty , $C:ident} => {
//         // #[allow(dead_code)]
//         pub(crate) struct $C<'a>(pub(crate) &'a $B);
//         impl AddAssign<$A> for $C<'_>{
//             fn add_assign(&mut self, val: $A) {
//                self.0.fetch_add(val,Ordering::SeqCst);
//             }
//         }
//         impl SubAssign<$A> for $C<'_>{
//             fn sub_assign(&mut self, val: $A) {
//                self.0.fetch_sub(val,Ordering::SeqCst);
//             }
//         }
//         impl MulAssign<$A> for $C<'_>{
//             fn mul_assign(&mut self, val: $A) {
//                 let mut cur = self.0.load(Ordering::SeqCst);
//                 let mut new = cur*val;
//                 while self.0.compare_exchange(cur,new,Ordering::SeqCst,Ordering::SeqCst).is_err(){
//                     std::thread::yield_now();
//                     cur = self.0.load(Ordering::SeqCst);
//                     new = cur*val;
//                 }
//             }
//         }
//         impl DivAssign<$A> for $C<'_>{
//             fn div_assign(&mut self, val: $A) {
//                 let mut cur = self.0.load(Ordering::SeqCst);
//                 let mut new = cur/val;
//                 while self.0.compare_exchange(cur,new,Ordering::SeqCst,Ordering::SeqCst).is_err(){
//                     std::thread::yield_now();
//                     cur = self.0.load(Ordering::SeqCst);
//                     new = cur/val;
//                 }
//             }
//         }
//         impl RemAssign<$A> for $C<'_>{
//             fn rem_assign(&mut self, val: $A) {
//                 let mut cur = self.0.load(Ordering::SeqCst);
//                 let mut new = cur%val;
//                 while self.0.compare_exchange(cur,new,Ordering::SeqCst,Ordering::SeqCst).is_err(){
//                     std::thread::yield_now();
//                     cur = self.0.load(Ordering::SeqCst);
//                     new = cur%val;
//                 }
//             }
//         }
//         impl BitAndAssign<$A> for $C<'_>{
//             fn bitand_assign(&mut self, val: $A) {
//                 self.0.fetch_and(val,Ordering::SeqCst);
//             }
//         }
//         impl BitOrAssign<$A> for $C<'_>{
//             fn bitor_assign(&mut self, val: $A) {
//                 self.0.fetch_or(val,Ordering::SeqCst);
//             }
//         }
//         impl BitXorAssign<$A> for $C<'_>{
//             fn bitxor_assign(&mut self, val: $A) {
//                 self.0.fetch_xor(val,Ordering::SeqCst);
//             }
//         }
//         impl ShlAssign<$A> for $C<'_> {
//             fn shl_assign(&mut self, val: $A ) {
//                 let mut cur = self.0.load(Ordering::SeqCst);
//                 let mut new = cur<<val;
//                 while self.0.compare_exchange(cur,new,Ordering::SeqCst,Ordering::SeqCst).is_err(){
//                     std::thread::yield_now();
//                     cur = self.0.load(Ordering::SeqCst);
//                     new = cur>>val;
//                 }
//             }
//         }
//         impl ShrAssign<$A> for $C<'_> {
//             fn shr_assign(&mut self, val: $A )  {
//                 let mut cur = self.0.load(Ordering::SeqCst);
//                 let mut new = cur<<val;
//                 while self.0.compare_exchange(cur,new,Ordering::SeqCst,Ordering::SeqCst).is_err(){
//                     std::thread::yield_now();
//                     cur = self.0.load(Ordering::SeqCst);
//                     new = cur>>val;
//                 }
//             }
//         }
//     }
// }

// use std::sync::atomic::AtomicI8;
// impl_atomic_ops! {i8,AtomicI8,MyAtomicI8}
// use std::sync::atomic::AtomicI16;
// impl_atomic_ops! {i16,AtomicI16,MyAtomicI16}
// use std::sync::atomic::AtomicI32;
// impl_atomic_ops! {i32,AtomicI32,MyAtomicI32}
// use std::sync::atomic::AtomicI64;
// impl_atomic_ops! {i64,AtomicI64,MyAtomicI64}
// use std::sync::atomic::AtomicIsize;
// impl_atomic_ops! {isize,AtomicIsize,MyAtomicIsize}
// use std::sync::atomic::AtomicU8;
// impl_atomic_ops! {u8,AtomicU8,MyAtomicU8}
// use std::sync::atomic::AtomicU16;
// impl_atomic_ops! {u16,AtomicU16,MyAtomicU16}
// use std::sync::atomic::AtomicU32;
// impl_atomic_ops! {u32,AtomicU32,MyAtomicU32}
// use std::sync::atomic::AtomicU64;
// impl_atomic_ops! {u64,AtomicU64,MyAtomicU64}
// use std::sync::atomic::AtomicUsize;
// impl_atomic_ops! {usize,AtomicUsize,MyAtomicUsize}
// use std::sync::atomic::AtomicBool;
// impl_atomic_ops! {bool,AtomicBool,MyAtomicBool}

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
    //         let slice = $self.array.__local_as_mut_slice();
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
                NetworkAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(&compare_exchange_op!(i8, AtomicI8, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(&compare_exchange_op!(i16, AtomicI16, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(&compare_exchange_op!(i32, AtomicI32, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(&compare_exchange_op!(i64, AtomicI64, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(&compare_exchange_op!(isize, AtomicIsize, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(&compare_exchange_op!(u8, AtomicU8, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(&compare_exchange_op!(u16, AtomicU16, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(&compare_exchange_op!(u32, AtomicU32, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(&compare_exchange_op!(u64, AtomicU64, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::Usize => {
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
                NetworkAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(&compare_exchange_op!(i8, AtomicI8, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(&compare_exchange_op!(i16, AtomicI16, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(&compare_exchange_op!(i32, AtomicI32, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(&compare_exchange_op!(i64, AtomicI64, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(&compare_exchange_op!(isize, AtomicIsize, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(&compare_exchange_op!(u8, AtomicU8, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(&compare_exchange_op!(u16, AtomicU16, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(&compare_exchange_op!(u32, AtomicU32, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(&compare_exchange_op!(u64, AtomicU64, $self, $val, $op)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::Usize => {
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
                NetworkAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(&slice_as_atomic!(i8, AtomicI8, slice)[$self.local_index]
                        .$op(as_type!($val, i8), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(&slice_as_atomic!(i16, AtomicI16, slice)[$self.local_index]
                        .$op(as_type!($val, i16), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(&slice_as_atomic!(i32, AtomicI32, slice)[$self.local_index]
                        .$op(as_type!($val, i32), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(&slice_as_atomic!(i64, AtomicI64, slice)[$self.local_index]
                        .$op(as_type!($val, i64), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(&slice_as_atomic!(isize, AtomicIsize, slice)[$self.local_index]
                        .$op(as_type!($val, isize), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(&slice_as_atomic!(u8, AtomicU8, slice)[$self.local_index]
                        .$op(as_type!($val, u8), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(&slice_as_atomic!(u16, AtomicU16, slice)[$self.local_index]
                        .$op(as_type!($val, u16), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(&slice_as_atomic!(u32, AtomicU32, slice)[$self.local_index]
                        .$op(as_type!($val, u32), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(&slice_as_atomic!(u64, AtomicU64, slice)[$self.local_index]
                        .$op(as_type!($val, u64), Ordering::SeqCst)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::Usize => {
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
                NetworkAtomicType::I8 => {
                    slice_as_atomic!(i8, AtomicI8, slice)[$self.local_index]
                        .store(as_type!($val, i8), Ordering::SeqCst);
                }
                NetworkAtomicType::I16 => {
                    slice_as_atomic!(i16, AtomicI16, slice)[$self.local_index]
                        .store(as_type!($val, i16), Ordering::SeqCst);
                }
                NetworkAtomicType::I32 => {
                    slice_as_atomic!(i32, AtomicI32, slice)[$self.local_index]
                        .store(as_type!($val, i32), Ordering::SeqCst);
                }
                NetworkAtomicType::I64 => {
                    slice_as_atomic!(i64, AtomicI64, slice)[$self.local_index]
                        .store(as_type!($val, i64), Ordering::SeqCst);
                }
                NetworkAtomicType::Isize => {
                    slice_as_atomic!(isize, AtomicIsize, slice)[$self.local_index]
                        .store(as_type!($val, isize), Ordering::SeqCst);
                }
                NetworkAtomicType::U8 => {
                    slice_as_atomic!(u8, AtomicU8, slice)[$self.local_index]
                        .store(as_type!($val, u8), Ordering::SeqCst);
                }
                NetworkAtomicType::U16 => {
                    slice_as_atomic!(u16, AtomicU16, slice)[$self.local_index]
                        .store(as_type!($val, u16), Ordering::SeqCst);
                }
                NetworkAtomicType::U32 => {
                    slice_as_atomic!(u32, AtomicU32, slice)[$self.local_index]
                        .store(as_type!($val, u32), Ordering::SeqCst);
                }
                NetworkAtomicType::U64 => {
                    slice_as_atomic!(u64, AtomicU64, slice)[$self.local_index]
                        .store(as_type!($val, u64), Ordering::SeqCst);
                }
                NetworkAtomicType::Usize => {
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
                NetworkAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(&(slice_as_atomic!(i8, AtomicI8, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NetworkAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(&(slice_as_atomic!(i16, AtomicI16, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NetworkAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(&(slice_as_atomic!(i32, AtomicI32, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NetworkAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(&(slice_as_atomic!(i64, AtomicI64, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NetworkAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(&(slice_as_atomic!(isize, AtomicIsize, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NetworkAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(&(slice_as_atomic!(u8, AtomicU8, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NetworkAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(&(slice_as_atomic!(u16, AtomicU16, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NetworkAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(&(slice_as_atomic!(u32, AtomicU32, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NetworkAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(&(slice_as_atomic!(u64, AtomicU64, slice)[$self.local_index]
                        .load(Ordering::SeqCst))).cast::<T>())
                }
                NetworkAtomicType::Usize => {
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
                NetworkAtomicType::I8 => {
                    *(std::ptr::from_ref::<i8>(&compare_exchange_op!(i8, AtomicI8, $self, $val)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I16 => {
                    *(std::ptr::from_ref::<i16>(&compare_exchange_op!(i16, AtomicI16, $self, $val)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I32 => {
                    *(std::ptr::from_ref::<i32>(&compare_exchange_op!(i32, AtomicI32, $self, $val)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::I64 => {
                    *(std::ptr::from_ref::<i64>(&compare_exchange_op!(i64, AtomicI64, $self, $val)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::Isize => {
                    *(std::ptr::from_ref::<isize>(&compare_exchange_op!(isize, AtomicIsize, $self, $val)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U8 => {
                    *(std::ptr::from_ref::<u8>(&compare_exchange_op!(u8, AtomicU8, $self, $val)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U16 => {
                    *(std::ptr::from_ref::<u16>(&compare_exchange_op!(u16, AtomicU16, $self, $val)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U32 => {
                    *(std::ptr::from_ref::<u32>(&compare_exchange_op!(u32, AtomicU32, $self, $val)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::U64 => {
                    *(std::ptr::from_ref::<u64>(&compare_exchange_op!(u64, AtomicU64, $self, $val)).cast_mut().cast::<T>())
                }
                NetworkAtomicType::Usize => {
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
                NetworkAtomicType::I8 => {
                    *(std::ptr::from_ref::<Result<i8, i8>>(&compare_exchange_op!(i8, AtomicI8, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::I16 => {
                    *(std::ptr::from_ref::<Result<i16, i16>>(&compare_exchange_op!(i16, AtomicI16, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::I32 => {
                    *(std::ptr::from_ref::<Result<i32, i32>>(&compare_exchange_op!(i32, AtomicI32, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::I64 => {
                    *(std::ptr::from_ref::<Result<i64, i64>>(&compare_exchange_op!(i64, AtomicI64, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::Isize => {
                    *(std::ptr::from_ref::<Result<isize, isize>>(&compare_exchange_op!(isize, AtomicIsize, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::U8 => {
                    *(std::ptr::from_ref::<Result<u8, u8>>(&compare_exchange_op!(u8, AtomicU8, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::U16 => {
                    *(std::ptr::from_ref::<Result<u16, u16>>(&compare_exchange_op!(u16, AtomicU16, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::U32 => {
                    *(std::ptr::from_ref::<Result<u32, u32>>(&compare_exchange_op!(u32, AtomicU32, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::U64 => {
                    *(std::ptr::from_ref::<Result<u64, u64>>(&compare_exchange_op!(u64, AtomicU64, $self, $old, $val)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::Usize => {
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
                NetworkAtomicType::I8 => {
                    *(std::ptr::from_ref::<Result<i8, i8>>(&compare_exchange_op!(i8, AtomicI8, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::I16 => {
                    *(std::ptr::from_ref::<Result<i16, i16>>(&compare_exchange_op!(i16, AtomicI16, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::I32 => {
                    *(std::ptr::from_ref::<Result<i32, i32>>(&compare_exchange_op!(i32, AtomicI32, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::I64 => {
                    *(std::ptr::from_ref::<Result<i64, i64>>(&compare_exchange_op!(i64, AtomicI64, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::Isize => {
                    *(std::ptr::from_ref::<Result<isize, isize>>(&compare_exchange_op!(isize, AtomicIsize, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::U8 => {
                    *(std::ptr::from_ref::<Result<u8, u8>>(&compare_exchange_op!(u8, AtomicU8, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::U16 => {
                    *(std::ptr::from_ref::<Result<u16, u16>>(&compare_exchange_op!(u16, AtomicU16, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::U32 => {
                    *(std::ptr::from_ref::<Result<u32, u32>>(&compare_exchange_op!(u32, AtomicU32, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::U64 => {
                    *(std::ptr::from_ref::<Result<u64, u64>>(&compare_exchange_op!(u64, AtomicU64, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
                NetworkAtomicType::Usize => {
                    *(std::ptr::from_ref::<Result<usize, usize>>(&compare_exchange_op!(usize, AtomicUsize, $self, $old, $val, $eps)).cast_mut().cast::<Result<T, T>>())
                }
            }
        }
    };
}

#[doc(hidden)]
pub struct NetworkAtomicElementRef<'a, T: Remote> {
    pub(crate) array: &'a NetworkAtomicArray<T>,
    pub(crate) local_index: usize,
    /// pointer and length of this PE's local slice of `array`, when the creator already has them (an `AtomicLocalData`
    /// computes them once); otherwise each operation recomputes the slice from the array.
    pub(crate) cache: Option<(*mut T, usize)>,
}

// SAFETY: `cache` points into the local memory of `array` (borrowed for 'a) and is only used for atomic accesses.
unsafe impl<'a, T: Remote> Send for NetworkAtomicElementRef<'a, T> {}
// SAFETY: as for `Send`: shared use from several threads only performs atomic operations through `cache`.
unsafe impl<'a, T: Remote> Sync for NetworkAtomicElementRef<'a, T> {}

impl<'a, T: Dist> NetworkAtomicElementRef<'a, T> {
    #[inline]
    fn __slice(&self) -> *mut [T] {
        match self.cache {
            // The pointer and length were taken from `array`'s local elements, which live as long as `array`.
            Some((ptr, len)) => std::ptr::slice_from_raw_parts_mut(ptr, len),
            None => self.array.array.local_raw_slice(),
        }
    }
}

impl<'a, T: Dist> NetworkAtomicElementRef<'a, T> {
    pub fn load(&self) -> T {
        if self.array.uses_nic() {
            // SAFETY: `T: Dist` is plain data for which the all-zero bit pattern is valid.
            return nic_element_op(self.array, self.local_index, LocalOpKind::Load, unsafe {
                std::mem::zeroed()
            });
        }
        impl_load!(self)
    }
    pub fn store(&self, val: T) {
        if self.array.uses_nic() {
            nic_element_op(self.array, self.local_index, LocalOpKind::Store, val);
            return;
        }
        impl_store!(self, val);
    }
    pub fn swap(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::Swap, val);
        }
        impl_swap!(self, val)
    }
    pub fn compare_exchange(&self, old: T, new: T) -> Result<T, T> {
        if self.array.uses_nic() {
            return nic_element_compare_exchange(self.array, self.local_index, old, new);
        }
        impl_compare_exchange!(self, old, new)
    }
    pub fn compare_exchange_epsilon(&self, old: T, new: T, eps: T) -> Result<T, T> {
        if self.array.uses_nic() {
            return nic_element_compare_exchange_epsilon(
                self.array,
                self.local_index,
                old,
                new,
                eps,
            );
        }
        impl_compare_exchange_eps!(self, old, new, eps)
    }
    pub fn fetch_add(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchAdd, val);
        }
        impl_add_sub_and_or_xor!(self, fetch_add, val)
    }
    pub fn fetch_sub(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchSub, val);
        }
        impl_add_sub_and_or_xor!(self, fetch_sub, val)
    }
    pub fn fetch_mul(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchMul, val);
        }
        impl_mul_div!(self, *, val)
    }
    pub fn fetch_div(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchDiv, val);
        }
        impl_mul_div!(self, /, val)
    }
    pub fn fetch_rem(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchRem, val);
        }
        impl_mul_div!(self, %, val)
    }
    pub fn fetch_shl(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchShl, val);
        }
        impl_shift!(self, <<, val)
    }
    pub fn fetch_shr(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchShr, val);
        }
        impl_shift!(self, >>, val)
    }
}

impl<'a, T: std::cmp::PartialOrd + Dist + 'static> NetworkAtomicElementRef<'a, T> {
    pub fn fetch_max(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchMax, val);
        }
        impl_add_sub_and_or_xor!(self, fetch_max, val)
    }
    pub fn fetch_min(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchMin, val);
        }
        impl_add_sub_and_or_xor!(self, fetch_min, val)
    }
}

impl<'a, T: ElementBitWiseOps + 'static> NetworkAtomicElementRef<'a, T> {
    pub fn fetch_and(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchBitAnd, val);
        }
        impl_add_sub_and_or_xor!(self, fetch_and, val)
    }
    pub fn fetch_or(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchBitOr, val);
        }
        impl_add_sub_and_or_xor!(self, fetch_or, val)
    }
    pub fn fetch_xor(&self, val: T) -> T {
        if self.array.uses_nic() {
            return nic_element_op(self.array, self.local_index, LocalOpKind::FetchBitXor, val);
        }
        impl_add_sub_and_or_xor!(self, fetch_xor, val)
    }
}

impl<'a, T: Dist + ElementArithmeticOps> AddAssign<T> for NetworkAtomicElementRef<'a, T> {
    fn add_assign(&mut self, val: T) {
        self.fetch_add(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> SubAssign<T> for NetworkAtomicElementRef<'a, T> {
    fn sub_assign(&mut self, val: T) {
        self.fetch_sub(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> MulAssign<T> for NetworkAtomicElementRef<'a, T> {
    fn mul_assign(&mut self, val: T) {
        self.fetch_mul(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> DivAssign<T> for NetworkAtomicElementRef<'a, T> {
    fn div_assign(&mut self, val: T) {
        self.fetch_div(val);
    }
}
impl<'a, T: Dist + ElementArithmeticOps> RemAssign<T> for NetworkAtomicElementRef<'a, T> {
    fn rem_assign(&mut self, val: T) {
        self.fetch_rem(val);
    }
}
impl<'a, T: Dist + ElementBitWiseOps> BitAndAssign<T> for NetworkAtomicElementRef<'a, T> {
    fn bitand_assign(&mut self, val: T) {
        self.fetch_and(val);
    }
}
impl<'a, T: Dist + ElementBitWiseOps> BitOrAssign<T> for NetworkAtomicElementRef<'a, T> {
    fn bitor_assign(&mut self, val: T) {
        self.fetch_or(val);
    }
}
impl<'a, T: Dist + ElementBitWiseOps> BitXorAssign<T> for NetworkAtomicElementRef<'a, T> {
    fn bitxor_assign(&mut self, val: T) {
        self.fetch_xor(val);
    }
}
impl<'a, T: Dist + ElementShiftOps> ShlAssign<T> for NetworkAtomicElementRef<'a, T> {
    fn shl_assign(&mut self, val: T) {
        self.fetch_shl(val);
    }
}
impl<'a, T: Dist + ElementShiftOps> ShrAssign<T> for NetworkAtomicElementRef<'a, T> {
    fn shr_assign(&mut self, val: T) {
        self.fetch_shr(val);
    }
}

impl<'a, T: Dist + std::fmt::Debug> std::fmt::Debug for NetworkAtomicElementRef<'a, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{:?}", self.load())
    }
}

/// A distributed array of integers whose every update is an atomic of one domain, chosen to match the backend.
///
/// On a backend whose network device executes atomics that are not coherent with CPU atomics (see
/// [atomic coherence](crate::array#atomic-coherence)), a plain [AtomicArray](crate::array::AtomicArray) must run its
/// operations on the owner PE as CPU atomics, which cannot be mixed with the device atomics that other code may use on the
/// same words. A `NetworkAtomicArray` instead sends all of its element updates through the device, so that device
/// atomics issued by other PEs (or by the direct memory-region atomic API) stay correct. On backends whose atomics are
/// CPU-coherent, local and batched operations are CPU atomics as on an `AtomicArray`, and single-element operations on
/// remote elements still use the backend's atomics where it has them.
///
/// # When to use it
/// A single-element operation on a remote element (`fetch_add`, `add`, `compare_exchange`, `load`, `store`, `swap`, ...)
/// is a network atomic, with no active message: we measured a blocking `fetch_add` on a remote `u64` at about 5 µs with
/// `ucx` on InfiniBand, against about 36 µs on an [AtomicArray](crate::array::AtomicArray) element of a PE on another
/// node, which runs it on the owner's CPU (2 nodes, 16 PEs per node; 50-85 µs before the 0.9.x point release). Use it
/// for counters, flags, slot reservations and locks that many PEs update
/// one element at a time, waiting for each operation. Keep an `AtomicArray` for data that is mostly updated by its owner,
/// through `local_data()` or in batches: on a backend whose device atomics are not coherent with the CPU (`ucx` over
/// InfiniBand by default), those updates also go through the device here, one element at a time (30 to 200 times slower
/// for a random million-index batch per PE in our 2-node tests). With many single-element operations in flight at once,
/// an `AtomicArray`'s aggregated active messages were also faster (about 2.3 against 4 µs per operation).
///
/// # Restrictions
/// - Element types: the built-in integers only (`i8` to `i64`, `isize`, `u8` to `u64`, `usize`); any other type panics
///   when the array is created.
/// - Operations: what the device performs natively depends on the backend and the type (see
///   `print_network_atomic_avail` and `supports_ops`, which report it for one array). On `ucx`
///   the 32- and 64-bit types have native `load`, `store`, `swap`, `compare_exchange`, `add`/`sub` and bitwise
///   operations, the others are emulated with a compare-and-swap loop, and the 8- and 16-bit types have none, so their
///   operations panic when issued while the device is the atomic domain.
/// - Never mix plain writes (`put`, `put_buffer`, raw local slices) with atomic updates of the same elements.
///
/// See [choosing between AtomicArray and NetworkAtomicArray](crate::array#choosing-between-atomicarray-and-networkatomicarray)
/// for the per-backend behaviour.
///
/// Create one with [`NetworkAtomicArray::new`], or convert with `into_network_atomic()`; convert back with `into_atomic()`.
// #[derive(Debug)]
#[derive(crate::Deserialize, crate::Serialize, Clone, Debug)]
#[serde(bound = "T: Dist")]
pub struct NetworkAtomicArray<T: Remote> {
    pub(crate) array: UnsafeArray<T>,
    pub(crate) orig_t: NetworkAtomicType,
    pub(crate) op_support: UnsafeAtomicOpSupport,
    pub(crate) collective_support: UnsafeCollectiveSupport,
}

impl<T: Remote> crate::active_messaging::DarcSerde for NetworkAtomicArray<T> {
    fn ser(&self, num_pes: usize, darcs: &mut Vec<RemotePtr>) {
        self.array.ser(num_pes, darcs);
    }
}

/// Internal runtime data struct used by the Lamellar runtime.
/// Not intended for direct use by library users.
#[lamellar_impl::AmDataRT(Clone, Debug)]
pub struct __NetworkAtomicByteArray {
    pub(crate) array: __UnsafeByteArray,
    pub(crate) orig_t: NetworkAtomicType,
}
impl __NetworkAtomicByteArray {}

/// Internal runtime local-data wrapper for NetworkAtomic arrays.
/// Not intended for direct use by library users.
/// Users should interact with the public `AtomicLocalData` API instead;
/// see [AtomicLocalData][crate::array::atomic::AtomicLocalData].
#[derive(Clone, Debug)]
pub struct __NetworkAtomicLocalData<T: Remote> {
    // + NetworkAtomicOps> {
    pub(crate) array: NetworkAtomicArray<T>,
    start_index: usize,
    end_index: usize,
}

/// Internal iterator for `__NetworkAtomicLocalData`.
/// Holds a reference to the array — no Darc operations occur per element.
#[derive(Debug)]
pub struct __NetworkAtomicLocalDataIter<'a, T: Dist> {
    array: &'a NetworkAtomicArray<T>,
    index: usize,
    end_index: usize,
}

impl<T: Dist> __NetworkAtomicLocalData<T> {
    /// The element at the PE-local `index`. Operations on the returned reference are performed by the NIC when the
    /// backend's atomic domain requires it (the same reference type `at_ref` returns).
    ///
    /// # Panics
    /// Panics if `index` is out of bounds.
    pub fn at(&self, index: usize) -> NetworkAtomicElementRef<'_, T> {
        let Some(val) = self.get_ref(index) else {
            panic!("__NetworkAtomicLocalData index {index} out of bounds");
        };
        val
    }

    /// Same as [`at`](Self::at); the name `AtomicArray`'s local data uses for a reference to an element.
    pub fn at_ref(&self, index: usize) -> NetworkAtomicElementRef<'_, T> {
        self.at(index)
    }

    /// Like [`at_ref`](Self::at_ref), but returns `None` if `index` is out of bounds. There is no cached CPU fast path:
    /// every operation on the reference goes through the array's atomic-domain dispatch.
    pub fn get_ref(&self, index: usize) -> Option<NetworkAtomicElementRef<'_, T>> {
        (index < self.array.num_elems_local()).then_some(NetworkAtomicElementRef {
            array: &self.array,
            local_index: index,
            cache: None,
        })
    }

    /// Like [`at`](Self::at), for code written against a slice-like interface; the handle is the same.
    pub fn get_mut(&self, index: usize) -> Option<NetworkAtomicElementRef<'_, T>> {
        self.get_ref(index)
    }

    /// The number of elements in this local data.
    pub fn len(&self) -> usize {
        self.end_index - self.start_index
    }

    /// An iterator over handles to the atomic elements of this local data.
    pub fn iter(&self) -> __NetworkAtomicLocalDataIter<'_, T> {
        __NetworkAtomicLocalDataIter {
            array: &self.array,
            index: self.start_index,
            end_index: self.end_index,
        }
    }

    /// A view of the local elements from `start_index` up to (not including) `end_index`; `end_index` is clamped to the number of local elements.
    pub fn sub_data(&self, start_index: usize, end_index: usize) -> __NetworkAtomicLocalData<T> {
        // `end_index` is clamped to the local length, as before. `start_index` must not exceed the clamped end:
        // `len()` is `end_index - start_index`, which otherwise wraps (the same class of bug as review finding
        // ARR-5). `start_index == end_index` is an empty window and allowed.
        let end_index = std::cmp::min(end_index, self.array.num_elems_local());
        assert!(
            start_index <= end_index,
            "sub_data range {start_index}..{end_index} is inverted (start > end) for a local length of {}",
            self.array.num_elems_local()
        );
        __NetworkAtomicLocalData {
            array: self.array.clone(),
            start_index,
            end_index,
        }
    }

    /// This PE's local memory reinterpreted as a slice of `A`, when `A` has exactly the size and alignment of the array's element type (for example the plain integer type); `None` otherwise. Another PE may update the array while the slice is read.
    pub fn as_slice<A>(&self) -> Option<&[A]> {
        let layout_ok = match self.array.orig_t {
            NetworkAtomicType::U8 => super::native_atomic::layout_matches::<A, u8>(),
            NetworkAtomicType::U16 => super::native_atomic::layout_matches::<A, u16>(),
            NetworkAtomicType::U32 => super::native_atomic::layout_matches::<A, u32>(),
            NetworkAtomicType::U64 => super::native_atomic::layout_matches::<A, u64>(),
            NetworkAtomicType::Usize => super::native_atomic::layout_matches::<A, usize>(),
            NetworkAtomicType::I8 => super::native_atomic::layout_matches::<A, i8>(),
            NetworkAtomicType::I16 => super::native_atomic::layout_matches::<A, i16>(),
            NetworkAtomicType::I32 => super::native_atomic::layout_matches::<A, i32>(),
            NetworkAtomicType::I64 => super::native_atomic::layout_matches::<A, i64>(),
            NetworkAtomicType::Isize => super::native_atomic::layout_matches::<A, isize>(),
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

    // pub fn load_iter(&self) -> NetworkAtomicLocalDataIter<T> {
    //     NetworkAtomicLocalDataIter {
    //         array: self.array.clone(),
    //         index: 0,
    //     }
    // }

    /// Folds `op` over this local data from the first element to the last, loading each element as
    /// `NetworkAtomicElementRef::load` does. Gives the result of `self.iter().map(|e| e.load()).reduce(op)`. When the
    /// backend's atomic domain is CPU coherent the loads are `Ordering::SeqCst` CPU atomics on a local slice resolved
    /// once; otherwise every load still goes through the NIC, element by element.
    pub(crate) fn reduce_loads<Op>(&self, op: Op) -> Option<T>
    where
        Op: Fn(T, T) -> T,
    {
        if self.array.uses_nic() {
            return self.iter().map(|e| e.load()).reduce(op);
        }
        let local = self.array.array.local_raw_slice();
        let range = self.start_index..self.end_index;
        macro_rules! fold_as {
            ($A:ty, $B:ty) => {{
                // SAFETY: as in `impl_load`: `local` is this PE's live local segment, kept alive by `self.array`
                // (borrowed for the whole fold); `orig_t` names the element's atomic type; every access is atomic,
                // through `$B`, and the atomic domain is CPU coherent (checked above).
                let atomics: &[$B] = unsafe { slice_as_atomic!($A, $B, local) };
                atomics[range]
                    .iter()
                    // SAFETY: `orig_t` records that `T` is `$A`, so the loaded bits are a valid `T`.
                    .map(|a| unsafe { *std::ptr::from_ref::<$A>(&a.load(Ordering::SeqCst)).cast::<T>() })
                    .reduce(op)
            }};
        }
        match self.array.orig_t {
            NetworkAtomicType::I8 => fold_as!(i8, AtomicI8),
            NetworkAtomicType::I16 => fold_as!(i16, AtomicI16),
            NetworkAtomicType::I32 => fold_as!(i32, AtomicI32),
            NetworkAtomicType::I64 => fold_as!(i64, AtomicI64),
            NetworkAtomicType::Isize => fold_as!(isize, AtomicIsize),
            NetworkAtomicType::U8 => fold_as!(u8, AtomicU8),
            NetworkAtomicType::U16 => fold_as!(u16, AtomicU16),
            NetworkAtomicType::U32 => fold_as!(u32, AtomicU32),
            NetworkAtomicType::U64 => fold_as!(u64, AtomicU64),
            NetworkAtomicType::Usize => fold_as!(usize, AtomicUsize),
        }
    }
}

impl<T: Dist + serde::Serialize> serde::Serialize for __NetworkAtomicLocalData<T> {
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

impl<'a, T: Dist> IntoIterator for &'a __NetworkAtomicLocalData<T> {
    type Item = NetworkAtomicElementRef<'a, T>;
    type IntoIter = __NetworkAtomicLocalDataIter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        __NetworkAtomicLocalDataIter {
            array: &self.array,
            index: self.start_index,
            end_index: self.end_index,
        }
    }
}

impl<'a, T: Dist> Iterator for __NetworkAtomicLocalDataIter<'a, T> {
    type Item = NetworkAtomicElementRef<'a, T>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.index < self.end_index {
            let index = self.index;
            self.index += 1;
            Some(NetworkAtomicElementRef {
                array: self.array,
                local_index: index,
                cache: None,
            })
        } else {
            None
        }
    }
}

impl<T: Dist + ArrayOps + std::default::Default> NetworkAtomicArray<T> {
    #[doc(alias = "Collective")]
    /// Construct a new strict NetworkAtomicArray of `array_size` elements laid out with `distribution` on the PEs of `team`.
    ///
    /// Unlike [AtomicArray], every element update is performed by the NIC (including updates to elements owned by
    /// the calling PE), so it stays coherent with remote NIC atomics. On backends whose atomics are executed by the
    /// target CPU this behaves like any other atomic array. Operations the NIC has no atomic for are emulated with a
    /// compare-and-swap loop (with a one-time warning), or panic if the NIC has no compare-and-swap for `T`.
    pub fn new<U: Clone + Into<IntoLamellarTeam>>(
        team: U,
        array_size: usize,
        distribution: Distribution,
    ) -> NetworkAtomicArrayHandle<T> {
        Self::new_internal(team, array_size, distribution)
    }

    // Send + Copy  == Dist
    pub(crate) fn new_internal<U: Clone + Into<IntoLamellarTeam>>(
        team: U,
        array_size: usize,
        distribution: Distribution,
    ) -> NetworkAtomicArrayHandle<T> {
        // println!("new Network atomic array 1");
        // let array = UnsafeArray::new(team.clone(), array_size, distribution);
        // array.block_on_outstanding(DarcMode::NetworkAtomicArray);

        // NetworkAtomicArray {
        //     array: array,
        //     orig_t: NetworkAtomicType::of::<T>(),
        // }
        let team = team.into().team.clone();
        NetworkAtomicArrayHandle {
            team: team.clone(),
            launched: false,
            creation_future: Box::pin(UnsafeArray::async_new(
                team,
                array_size,
                distribution,
                DarcMode::NetworkAtomicArray,
            )),
        }
    }
}

#[doc(hidden)]
impl<T: Dist> NetworkAtomicArray<T> {
    /// Print, per operation, how this array performs it on the current backend.
    pub fn print_network_atomic_avail(&self) {
        use crate::array::network_atomic::operations::{LocalOpKind, OpSupport};
        use crate::lamellae::CommInfo;
        let comm = self.array.inner.data.team.lamellae.comm();
        let domain = comm.atomic_domain();
        println!(
            "[LAMELLAR ATOMIC] NetworkAtomicArray<{}> (atomic domain: {:?}, {:?} lamellae):",
            std::any::type_name::<T>(),
            domain,
            comm.backend()
        );
        let ops = [
            ("load", LocalOpKind::Load),
            ("store", LocalOpKind::Store),
            ("swap", LocalOpKind::Swap),
            ("add / fetch_add", LocalOpKind::FetchAdd),
            ("sub / fetch_sub", LocalOpKind::FetchSub),
            ("mul / fetch_mul", LocalOpKind::FetchMul),
            ("div / fetch_div", LocalOpKind::FetchDiv),
            ("rem / fetch_rem", LocalOpKind::FetchRem),
            ("bit_and / fetch_bit_and", LocalOpKind::FetchBitAnd),
            ("bit_or / fetch_bit_or", LocalOpKind::FetchBitOr),
            ("bit_xor / fetch_bit_xor", LocalOpKind::FetchBitXor),
            ("shl / fetch_shl", LocalOpKind::FetchShl),
            ("shr / fetch_shr", LocalOpKind::FetchShr),
            ("min / fetch_min", LocalOpKind::FetchMin),
            ("max / fetch_max", LocalOpKind::FetchMax),
        ];
        for (name, kind) in ops {
            let how = match (kind.support(&self.op_support), domain.is_cpu_coherent()) {
                (OpSupport::Native, _) => "[NIC atomic]",
                (_, true) => "[Comm: AM, Op: CPU atomic]",
                (OpSupport::EmulatedViaCas, false) => "[emulated: NIC compare-and-swap loop]",
                (OpSupport::Unsupported, false) => {
                    "[unsupported: panics when the operation is issued]"
                }
            };
            println!(" {name}={how}");
        }
        let cas = match (self.op_support.cas, domain.is_cpu_coherent()) {
            (true, _) => "[NIC atomic]",
            (false, true) => "[Comm: AM, Op: CPU atomic]",
            (false, false) => "[unsupported: panics when the operation is issued]",
        };
        println!(" compare_exchange / compare_exchange_epsilon={cas}");
    }

    /// Whether this array can perform every operation in `ops` on this backend. On a backend whose atomics are CPU-coherent
    /// the answer is always `true` (an operation without a NIC atomic runs as an owner-side CPU atomic). On a backend whose
    /// atomics live in the device domain, an operation with neither a NIC atomic nor a NIC compare-and-swap panics when it is
    /// issued, so a caller that would rather skip an element type than panic asks first.
    ///
    /// The names are `load`, `store`, `swap`, `add`, `sub`, `mul`, `div`, `rem`, `bit_and`, `bit_or`, `bit_xor` and
    /// `compare_exchange`; any other name panics.
    pub fn supports_ops(&self, ops: &[&str]) -> bool {
        use crate::array::network_atomic::operations::{LocalOpKind, OpSupport};
        use crate::lamellae::CommInfo;
        if self
            .array
            .inner
            .data
            .team
            .lamellae
            .comm()
            .atomic_domain()
            .is_cpu_coherent()
        {
            return true;
        }
        ops.iter().all(|name| {
            let kind = match *name {
                "compare_exchange" => return self.op_support.cas,
                "load" => LocalOpKind::Load,
                "store" => LocalOpKind::Store,
                "swap" => LocalOpKind::Swap,
                "add" => LocalOpKind::FetchAdd,
                "sub" => LocalOpKind::FetchSub,
                "mul" => LocalOpKind::FetchMul,
                "div" => LocalOpKind::FetchDiv,
                "rem" => LocalOpKind::FetchRem,
                "bit_and" => LocalOpKind::FetchBitAnd,
                "bit_or" => LocalOpKind::FetchBitOr,
                "bit_xor" => LocalOpKind::FetchBitXor,
                other => panic!("supports_ops: unknown operation name `{other}`"),
            };
            kind.support(&self.op_support) != OpSupport::Unsupported
        })
    }

    /// Warns, once per process, when this array was created on a backend that has no atomics at all for its element type
    /// (a transport without atomic support; the shared-memory and local backends do have them, as direct CPU atomics on
    /// the mapped memory): every operation then runs as an owner-side CPU atomic, exactly as on an `AtomicArray`, so a
    /// `NetworkAtomicArray` brings nothing there.
    pub(crate) fn warn_if_no_nic_atomics(
        array: &UnsafeArray<T>,
        op_support: &UnsafeAtomicOpSupport,
    ) {
        if op_support.fetch_add || op_support.cas || op_support.load {
            return;
        }
        let lamellae = format!("{:?}", array.inner.data.team.lamellae.comm().backend());
        // On a CPU-coherent backend the operations fall back to owner-side CPU atomics; in the device domain there is no
        // such fallback (it would mix CPU and device atomics on one word), so they panic when issued.
        let coherent = array
            .inner
            .data
            .team
            .lamellae
            .comm()
            .atomic_domain()
            .is_cpu_coherent();
        crate::array::network_atomic::operations::warn_once(
            format!("network-atomic-none-{lamellae}"),
            move || {
                if coherent {
                    format!(
                        "A `NetworkAtomicArray` was created with the `{lamellae}` lamellae, which has no NIC atomics. Its \
                 operations run as owner-side CPU atomics, the same as an `AtomicArray`; use `AtomicArray` here."
                    )
                } else {
                    format!(
                        "A `NetworkAtomicArray` was created with the `{lamellae}` lamellae, which has no device atomics for \
                 this element type, and its atomics are not coherent with CPU atomics. Its operations panic when issued; \
                 use `AtomicArray` here."
                    )
                }
            },
        );
    }

    pub(crate) fn detect_op_support(array: &UnsafeArray<T>) -> UnsafeAtomicOpSupport {
        let comm = array.inner.data.team.lamellae.comm();
        UnsafeAtomicOpSupport {
            load: comm.atomic_op_avail::<T>(AtomicOpType::Read),
            store: comm.atomic_op_avail::<T>(AtomicOpType::Write),
            swap: comm.atomic_op_avail::<T>(AtomicOpType::Write),
            cas: comm.atomic_op_avail::<T>(AtomicOpType::Cas),
            add: comm.atomic_op_avail::<T>(AtomicOpType::Sum),
            fetch_add: comm.atomic_op_avail::<T>(AtomicOpType::Sum),
            prod: comm.atomic_op_avail::<T>(AtomicOpType::Prod),
            fetch_prod: comm.atomic_op_avail::<T>(AtomicOpType::Prod),
            bit_or: comm.atomic_op_avail::<T>(AtomicOpType::BitOr),
            fetch_bit_or: comm.atomic_op_avail::<T>(AtomicOpType::BitOr),
            bit_xor: comm.atomic_op_avail::<T>(AtomicOpType::BitXor),
            fetch_bit_xor: comm.atomic_op_avail::<T>(AtomicOpType::BitXor),
            bit_and: comm.atomic_op_avail::<T>(AtomicOpType::BitAnd),
            fetch_bit_and: comm.atomic_op_avail::<T>(AtomicOpType::BitAnd),
            min: crate::array::r#unsafe::minmax_hw_type_ok::<T>()
                && comm.atomic_op_avail::<T>(AtomicOpType::Min),
            fetch_min: crate::array::r#unsafe::minmax_hw_type_ok::<T>()
                && comm.atomic_op_avail::<T>(AtomicOpType::FetchMin),
            max: crate::array::r#unsafe::minmax_hw_type_ok::<T>()
                && comm.atomic_op_avail::<T>(AtomicOpType::Max),
            fetch_max: crate::array::r#unsafe::minmax_hw_type_ok::<T>()
                && comm.atomic_op_avail::<T>(AtomicOpType::FetchMax),
        }
    }

    pub(crate) fn detect_collective_support(array: &UnsafeArray<T>) -> UnsafeCollectiveSupport {
        let comm = array.inner.data.team.lamellae.comm();
        UnsafeArray::<T>::detect_collective_support(comm)
    }
}

#[doc(hidden)]
impl<T: Dist> NetworkAtomicArray<T> {
    pub fn use_distribution(self, distribution: Distribution) -> Self {
        NetworkAtomicArray {
            array: self.array.use_distribution(distribution),
            orig_t: self.orig_t,
            op_support: self.op_support,
            collective_support: self.collective_support,
        }
    }

    pub fn local_data(&self) -> __NetworkAtomicLocalData<T> {
        __NetworkAtomicLocalData {
            array: self.clone(),
            start_index: 0,
            end_index: self.array.num_elems_local(),
        }
    }

    pub fn mut_local_data(&self) -> __NetworkAtomicLocalData<T> {
        __NetworkAtomicLocalData {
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
        // println!("Network into_unsafe");
        // self.array.into()

        IntoUnsafeArrayHandle {
            team: self.array.inner.data.team.clone(),
            launched: false,
            outstanding_future: Box::pin(self.async_into()),
        }
    }

    /// Convert this array into an [AtomicArray] (Native or Generic, whose updates are executed by the owning PE's CPU).
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the array to await/block the handle, otherwise deadlock will occur.
    pub fn into_atomic(self) -> IntoAtomicArrayHandle<T> {
        self.array.into_atomic()
    }

    pub fn into_read_only(self) -> IntoReadOnlyArrayHandle<T> {
        // println!("Network into_read_only");
        self.array.into_read_only()
    }

    /// Convert this array into a [LocalLockArray], like every other array type can.
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the array to await/block the handle, otherwise deadlock will occur.
    pub fn into_local_lock(self) -> IntoLocalLockArrayHandle<T> {
        self.array.into_local_lock()
    }

    /// Convert this array into a [GlobalLockArray], like every other array type can.
    ///
    /// # Collective Operation
    /// Requires all PEs associated with the array to await/block the handle, otherwise deadlock will occur.
    pub fn into_global_lock(self) -> IntoGlobalLockArrayHandle<T> {
        self.array.into_global_lock()
    }
}

impl<T: Dist + ArrayOps + Default> AsyncTeamFrom<(Vec<T>, Distribution)> for NetworkAtomicArray<T> {
    async fn team_from(input: (Vec<T>, Distribution), team: &Arc<LamellarTeam>) -> Self {
        let array: UnsafeArray<T> = AsyncTeamInto::team_into(input, team).await;
        array.async_into().await
    }
}

impl<T: Dist> AsyncFrom<UnsafeArray<T>> for NetworkAtomicArray<T> {
    async fn async_from(array: UnsafeArray<T>) -> Self {
        // println!("Network from unsafe");
        array
            .await_on_outstanding(DarcMode::NetworkAtomicArray)
            .await;
        let op_support = Self::detect_op_support(&array);
        Self::warn_if_no_nic_atomics(&array, &op_support);
        let collective_support = Self::detect_collective_support(&array);
        NetworkAtomicArray {
            array,
            orig_t: NetworkAtomicType::of::<T>(),
            op_support,
            collective_support,
        }
    }
}

impl<T: Dist> From<NetworkAtomicArray<T>> for __NetworkAtomicByteArray {
    fn from(array: NetworkAtomicArray<T>) -> Self {
        __NetworkAtomicByteArray {
            array: array.array.into(),
            orig_t: array.orig_t,
        }
    }
}

impl<T: Dist> From<NetworkAtomicArray<T>> for LamellarByteArray {
    fn from(array: NetworkAtomicArray<T>) -> Self {
        LamellarByteArray::NetworkAtomicArray(__NetworkAtomicByteArray {
            array: array.array.into(),
            orig_t: array.orig_t,
        })
    }
}

impl<T: Dist> From<LamellarByteArray> for NetworkAtomicArray<T> {
    fn from(array: LamellarByteArray) -> Self {
        if let LamellarByteArray::NetworkAtomicArray(array) = array {
            array.into()
        } else {
            panic!("Expected LamellarByteArray::NetworkAtomicArray")
        }
    }
}

impl From<__NetworkAtomicByteArray> for __NativeAtomicByteArray {
    fn from(array: __NetworkAtomicByteArray) -> Self {
        __NativeAtomicByteArray {
            array: array.array,
            orig_t: array.orig_t.into(),
        }
    }
}

impl<T: Dist> From<__NetworkAtomicByteArray> for NetworkAtomicArray<T> {
    fn from(array: __NetworkAtomicByteArray) -> Self {
        let array: UnsafeArray<T> = array.array.into();
        NetworkAtomicArray {
            orig_t: NetworkAtomicType::of::<T>(),
            op_support: Self::detect_op_support(&array),
            collective_support: Self::detect_collective_support(&array),
            array,
        }
    }
}

impl<T: Dist> From<&__NetworkAtomicByteArray> for NetworkAtomicArray<T> {
    fn from(array: &__NetworkAtomicByteArray) -> Self {
        array.clone().into()
    }
}
impl<T: Dist> From<&mut __NetworkAtomicByteArray> for NetworkAtomicArray<T> {
    fn from(array: &mut __NetworkAtomicByteArray) -> Self {
        array.clone().into()
    }
}

impl<T: Dist> private::ArrayExecAm<T> for NetworkAtomicArray<T> {
    fn team_rt(&self) -> Darc<LamellarTeamRT> {
        self.array.team_rt()
    }
    fn team_counters(&self) -> Arc<AMCounters> {
        self.array.team_counters()
    }
}

impl<T: Dist> private::LamellarArrayPrivate<T> for NetworkAtomicArray<T> {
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

impl<T: Dist> ActiveMessaging for NetworkAtomicArray<T> {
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

impl<T: Dist> LamellarArray<T> for NetworkAtomicArray<T> {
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

impl<T: Dist> LamellarEnv for NetworkAtomicArray<T> {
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

impl<T: Dist> LamellarWrite for NetworkAtomicArray<T> {}

impl<T: Dist> LamellarRead for NetworkAtomicArray<T> {}

impl<T: Dist> SubArray<T> for NetworkAtomicArray<T> {
    type Array = NetworkAtomicArray<T>;
    fn sub_array<R: std::ops::RangeBounds<usize>>(&self, range: R) -> Self::Array {
        NetworkAtomicArray {
            array: self.array.sub_array(range),
            orig_t: self.orig_t,
            op_support: self.op_support,
            collective_support: self.collective_support,
        }
    }
    fn global_index(&self, sub_index: usize) -> usize {
        self.array.global_index(sub_index)
    }
}

impl<T: Dist + std::fmt::Debug> NetworkAtomicArray<T> {
    #[doc(hidden)]
    pub fn print(&self) {
        self.array.print();
    }
}

impl<T: Dist + std::fmt::Debug> ArrayPrint<T> for NetworkAtomicArray<T> {
    fn print(&self) {
        self.array.print()
    }
}

impl<T: Dist + AmDist + 'static> NetworkAtomicArray<T> {
    #[doc(hidden)]
    pub fn registered_reduce(&self, op: &str) -> crate::array::ArrayReduceHandle<T> {
        self.array.reduce_data_user(op, self.clone().into())
    }
}
impl<T: Dist + AmDist + ElementArithmeticOps + 'static> NetworkAtomicArray<T> {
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
impl<T: Dist + AmDist + ElementComparePartialEqOps + 'static> NetworkAtomicArray<T> {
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
impl<T: Dist + AmDist + ElementBitWiseOps + 'static> NetworkAtomicArray<T> {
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

//for use within RDMA active messages to atomically read/write values
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug)]
pub enum NetworkAtomicType {
    I8,
    I16,
    I32,
    I64,
    Isize,
    U8,
    U16,
    U32,
    U64,
    Usize,
}

impl NetworkAtomicType {
    pub(crate) fn of<T: 'static>() -> NetworkAtomicType {
        let t = TypeId::of::<T>();
        if t == TypeId::of::<i8>() {
            NetworkAtomicType::I8
        } else if t == TypeId::of::<i16>() {
            NetworkAtomicType::I16
        } else if t == TypeId::of::<i32>() {
            NetworkAtomicType::I32
        } else if t == TypeId::of::<i64>() {
            NetworkAtomicType::I64
        } else if t == TypeId::of::<isize>() {
            NetworkAtomicType::Isize
        } else if t == TypeId::of::<u8>() {
            NetworkAtomicType::U8
        } else if t == TypeId::of::<u16>() {
            NetworkAtomicType::U16
        } else if t == TypeId::of::<u32>() {
            NetworkAtomicType::U32
        } else if t == TypeId::of::<u64>() {
            NetworkAtomicType::U64
        } else if t == TypeId::of::<usize>() {
            NetworkAtomicType::Usize
        } else {
            panic!("invalid Network atomic type!")
        }
    }
    fn size(&self) -> usize {
        match self {
            NetworkAtomicType::I8 => std::mem::size_of::<i8>(),
            NetworkAtomicType::I16 => std::mem::size_of::<i16>(),
            NetworkAtomicType::I32 => std::mem::size_of::<i32>(),
            NetworkAtomicType::I64 => std::mem::size_of::<i64>(),
            NetworkAtomicType::Isize => std::mem::size_of::<isize>(),
            NetworkAtomicType::U8 => std::mem::size_of::<u8>(),
            NetworkAtomicType::U16 => std::mem::size_of::<u16>(),
            NetworkAtomicType::U32 => std::mem::size_of::<u32>(),
            NetworkAtomicType::U64 => std::mem::size_of::<u64>(),
            NetworkAtomicType::Usize => std::mem::size_of::<usize>(),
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
            NetworkAtomicType::I8 => {
                // SAFETY: `src_addr` is a live, aligned `i8` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicI8::from_ptr(src_addr.cast::<i8>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `i8` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<i8>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
            NetworkAtomicType::I16 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see native_atomic::ALIGN_CHECK)"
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
            NetworkAtomicType::I32 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see native_atomic::ALIGN_CHECK)"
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
            NetworkAtomicType::I64 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see native_atomic::ALIGN_CHECK)"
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
            NetworkAtomicType::Isize => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see native_atomic::ALIGN_CHECK)"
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
            NetworkAtomicType::U8 => {
                // SAFETY: `src_addr` is a live, aligned `u8` accessed only atomically (this fn's contract).
                let src = unsafe { AtomicU8::from_ptr(src_addr.cast::<u8>()) };
                // SAFETY: `dst_addr` is valid for an unaligned write of one `u8` (this fn's contract).
                unsafe {
                    dst_addr
                        .cast::<u8>()
                        .write_unaligned(src.load(Ordering::SeqCst))
                };
            }
            NetworkAtomicType::U16 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see native_atomic::ALIGN_CHECK)"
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
            NetworkAtomicType::U32 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see native_atomic::ALIGN_CHECK)"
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
            NetworkAtomicType::U64 => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see native_atomic::ALIGN_CHECK)"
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
            NetworkAtomicType::Usize => {
                #[expect(
                    clippy::cast_ptr_alignment,
                    reason = "array element: allocated with align_of::<T>(), at a multiple of size_of::<T>() (see native_atomic::ALIGN_CHECK)"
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

    // fn store(&self, src_addr: *const u8, dst_addr: *mut u8) {
    //     unsafe {
    //         match self {
    //             NetworkAtomicType::I8 => {
    //                 let dst = &*(dst_addr as *mut i8 as *mut AtomicI8);
    //                 let src = *src_addr.cast::<i8>();
    //                 dst.store(src, Ordering::SeqCst);
    //             }
    //             NetworkAtomicType::I16 => {
    //                 let dst = &*(dst_addr as *mut i16 as *mut AtomicI16);
    //                 let src = *src_addr.cast::<i16>();
    //                 dst.store(src, Ordering::SeqCst);
    //             }
    //             NetworkAtomicType::I32 => {
    //                 let dst = &*(dst_addr as *mut i32 as *mut AtomicI32);
    //                 let src = *src_addr.cast::<i32>();
    //                 dst.store(src, Ordering::SeqCst);
    //             }
    //             NetworkAtomicType::I64 => {
    //                 let dst = &*(dst_addr as *mut i64 as *mut AtomicI64);
    //                 let src = *src_addr.cast::<i64>();
    //                 dst.store(src, Ordering::SeqCst);
    //             }
    //             NetworkAtomicType::Isize => {
    //                 let dst = &*(dst_addr as *mut isize as *mut AtomicIsize);
    //                 let src = *src_addr.cast::<isize>();
    //                 dst.store(src, Ordering::SeqCst);
    //             }
    //             NetworkAtomicType::U8 => {
    //                 let dst = &*(dst_addr as *mut u8 as *mut AtomicU8);
    //                 let src = *src_addr.cast::<u8>();
    //                 dst.store(src, Ordering::SeqCst);
    //             }
    //             NetworkAtomicType::U16 => {
    //                 let dst = &*(dst_addr as *mut u16 as *mut AtomicU16);
    //                 let src = *src_addr.cast::<u16>();
    //                 dst.store(src, Ordering::SeqCst);
    //             }
    //             NetworkAtomicType::U32 => {
    //                 let dst = &*(dst_addr as *mut u32 as *mut AtomicU32);
    //                 let src = *src_addr.cast::<u32>();
    //                 dst.store(src, Ordering::SeqCst);
    //             }
    //             NetworkAtomicType::U64 => {
    //                 let dst = &*(dst_addr as *mut u64 as *mut AtomicU64);
    //                 let src = *src_addr.cast::<u64>();
    //                 dst.store(src, Ordering::SeqCst);
    //             }
    //             NetworkAtomicType::Usize => {
    //                 let dst = &*(dst_addr as *mut usize as *mut AtomicUsize);
    //                 let src = *src_addr.cast::<usize>();
    //                 dst.store(src, Ordering::SeqCst);
    //             }
    //         }
    //     }
    // }
}

impl From<NetworkAtomicType> for NativeAtomicType {
    fn from(t: NetworkAtomicType) -> Self {
        match t {
            NetworkAtomicType::I8 => NativeAtomicType::I8,
            NetworkAtomicType::I16 => NativeAtomicType::I16,
            NetworkAtomicType::I32 => NativeAtomicType::I32,
            NetworkAtomicType::I64 => NativeAtomicType::I64,
            NetworkAtomicType::Isize => NativeAtomicType::Isize,
            NetworkAtomicType::U8 => NativeAtomicType::U8,
            NetworkAtomicType::U16 => NativeAtomicType::U16,
            NetworkAtomicType::U32 => NativeAtomicType::U32,
            NetworkAtomicType::U64 => NativeAtomicType::U64,
            NetworkAtomicType::Usize => NativeAtomicType::Usize,
        }
    }
}
