#![deny(unsafe_op_in_unsafe_fn)]
use crate::array::*;

use super::handle::{
    ArrayBatchOpHandle, ArrayFetchBatchOpHandle, ArrayFetchOpHandle, ArrayOpHandle,
};
/// Supertrait specifying elements of the array support remote Shift operations
/// - Left ```<<```
/// - Right ```>>```
#[diagnostic::on_unimplemented(
    message = "`{Self}` does not support remote shift operations",
    label = "`{Self}` does not implement `ElementShiftOps`",
    note = "the element type needs `ShlAssign` and `ShrAssign`, as well as `Dist`"
)]
pub trait ElementShiftOps: std::ops::ShlAssign + std::ops::ShrAssign + Dist + Sized {}

// impl<T> ElementShiftOps for T where T: std::ops::ShlAssign + std::ops::ShrAssign + Dist //+ AmDist,,,
// {
// }

#[doc(alias("One-sided", "onesided"))]
/// The interface for performing remote Shift operations on array elements
///
/// These operations can be performed using any safe [LamellarWriteArray] type
/// for UnsafeArrays please see [UnsafeShiftOps] instead.
///     
/// Both single element operations and batched element operations are provided
///
/// Generally if you are performing a large number of operations it will be better to
/// use a batched version instead of multiple single element opertations. While the
/// Runtime internally performs message aggregation for both single element and batched
/// operations, single element operates have to be treated as individual requests, resulting
/// in allocation and bookkeeping overheads. A single batched call on the other hand is treated
/// as a single request by the runtime. (See [ReadOnlyOps] for an example comparing single vs batched load operations of a list of indices)
///
/// The results of a batched operation are returned to the user in the same order as the input indices.
///
/// # One-sided Operation
/// performing either single or batched operations are both one-sided, with the calling PE performing any necessary work to
/// initate and execute active messages that are sent to remote PEs.
/// For Ops that return results, the result will only be available on the calling PE.
///
/// # Note
/// For both single index and batched operations there are no guarantees to the order in which individual operations occur (an individal operation is guaranteed to be atomic though).
///
/// # Integer overflow
/// See the [array documentation](crate::array#integer-overflow) for the full rules. A shift on a [NativeAtomicArray] or
/// [NetworkAtomicArray] is emulated with a compare-exchange loop that wraps, and masks the shift amount to the element's bit width
/// (a left shift by 9 of a `u8` shifts by 1). On the other array types the element type's `<<=` and `>>=` are used, which panic
/// when overflow checks are enabled and the shift amount is at least the bit width.
///
/// # Batched Types
/// One type of batched operation can be performed
/// ## One Value - Many Indicies
/// In this type, the same value will be applied to the provided indices
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// array.batch_fetch_shl(indices,2).block();
///```
pub trait ShiftOps<T: ElementShiftOps>: private::LamellarArrayPrivate<T> {
    /// This call performs an in place left shift of `val` bits on the element specified by `index`.
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed.
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let idx = 53;
    /// let val = 2;
    /// let req = array.shl(idx,val);
    /// req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn shl(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        self.inner_array()
            .initiate_op(val, index, ArrayOpCmd::Shl, self.as_lamellar_byte_array())
    }

    /// This call performs a batched version of the [shl][ShiftOps::shl] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [ShiftOps] documentation for more information on batch operation input
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let indices = vec![3,54,12,88,29,68];
    /// let req = array.batch_shl(indices,3);
    /// req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn batch_shl<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayBatchOpHandle {
        // self.inner_array().initiate_batch_op(val, index, ArrayOpCmd::Shl)
        self.inner_array().initiate_batch_op(
            val,
            index,
            ArrayOpCmd::Shl,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs an in place left shift of `val` bits on the element specified by `index`, returning the old value
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the result after the (possibly remote) operation has finished.
    ///
    /// # Note
    /// This future is only lazy with respect to retrieving the result, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let idx = 53;
    /// let val = 2;
    /// let req = array.fetch_shl(idx,val);
    /// let old = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn fetch_shl(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        self.inner_array()
            .initiate_batch_fetch_op_2(
                val,
                index,
                ArrayOpCmd::FetchShl,
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// This call performs a batched version of the [fetch_shl][ShiftOps::fetch_shl] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [ShiftOps] documentation for more information on batch operation input
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the results after the (possibly remote) operations have finished.
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let indices = vec![3,54,12,88,29,68];
    /// let req = array.batch_fetch_shl(indices,10);
    /// let old_vals = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn batch_fetch_shl<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayFetchBatchOpHandle<T> {
        self.inner_array().initiate_batch_fetch_op_2(
            val,
            index,
            ArrayOpCmd::FetchShl,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs an in place right shift of `val` bits on the element specified by `index`.
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed.
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let idx = 53;
    /// let val = 2;
    /// let req = array.shl(idx,val);
    /// req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn shr<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        self.inner_array()
            .initiate_op(val, index, ArrayOpCmd::Shr, self.as_lamellar_byte_array())
    }

    /// This call performs a batched version of the [shl][ShiftOps::shl] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [ShiftOps] documentation for more information on batch operation input
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let indices = vec![3,54,12,88,29,68];
    /// let req = array.batch_shr(indices,3);
    /// req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn batch_shr<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayBatchOpHandle {
        // self.inner_array().initiate_batch_op(val, index, ArrayOpCmd::Shr)
        self.inner_array().initiate_batch_op(
            val,
            index,
            ArrayOpCmd::Shr,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs an in place right shift of `val` bits on the element specified by `index`, returning the old value
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the result after the (possibly remote) operation has finished.
    ///
    /// # Note
    /// This future is only lazy with respect to retrieving the result, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let idx = 53;
    /// let val = 2;
    /// let req = array.fetch_shl(idx,val);
    /// let old = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn fetch_shr<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        self.inner_array()
            .initiate_batch_fetch_op_2(
                val,
                index,
                ArrayOpCmd::FetchShr,
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// This call performs a batched version of the [fetch_shr][ShiftOps::fetch_shr] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [ShiftOps] documentation for more information on batch operation input
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the results after the (possibly remote) operations have finished.
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let indices = vec![3,54,12,88,29,68];
    /// let req = array.batch_fetch_shr(indices,10);
    /// let old_vals = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn batch_fetch_shr<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayFetchBatchOpHandle<T> {
        self.inner_array().initiate_batch_fetch_op_2(
            val,
            index,
            ArrayOpCmd::FetchShr,
            self.as_lamellar_byte_array(),
        )
    }
}

#[doc(alias("One-sided", "onesided"))]
/// The interface for performing remote Shift operations on [UnsafeArray] elements
///
/// Both single element operations and batched element operations are provided
///
/// Generally if you are performing a large number of operations it will be better to
/// use a batched version instead of multiple single element opertations. While the
/// Runtime internally performs message aggregation for both single element and batched
/// operations, single element operates have to be treated as individual requests, resulting
/// in allocation and bookkeeping overheads. A single batched call on the other hand is treated
/// as a single request by the runtime. (See [ReadOnlyOps] for an example comparing single vs batched load operations of a list of indices)
///
/// The results of a batched operation are returned to the user in the same order as the input indices.
///
/// # One-sided Operation
/// performing either single or batched operations are both one-sided, with the calling PE performing any necessary work to
/// initate and execute active messages that are sent to remote PEs.
/// For Ops that return results, the result will only be available on the calling PE.
///
/// # Note
/// For both single index and batched operations there are no guarantees to the order in which individual operations occur
///
/// # Integer overflow
/// See the [array documentation](crate::array#integer-overflow) for the full rules. A shift on a [NativeAtomicArray] or
/// [NetworkAtomicArray] is emulated with a compare-exchange loop that wraps, and masks the shift amount to the element's bit width
/// (a left shift by 9 of a `u8` shifts by 1). On the other array types the element type's `<<=` and `>>=` are used, which panic
/// when overflow checks are enabled and the shift amount is at least the bit width.
///
/// # Batched Types
/// One type of batched operation can be performed
/// ## One Value - Many Indicies
/// In this type, the same value will be applied to the provided indices
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// unsafe {array.batch_fetch_shl(indices,2).block()};
///```
///
/// # Safety
/// An [UnsafeArray][crate::array::UnsafeArray] does no synchronization. The PE that owns an element applies each
/// operation with an ordinary, non-atomic read-modify-write, on whichever worker thread runs the request, and
/// operations are not ordered with respect to each other. Until an operation has completed (its handle has been
/// awaited or blocked on; for the `_unmanaged` variants, until a later [wait_all][crate::ActiveMessaging::wait_all]
/// or barrier), the caller must ensure that nothing else accesses the same element, from any PE:
/// - no other operation on it, from this or any other PE. This includes another entry of the same batch that names
///   the same index: a large batch is sent as several requests, and those may run concurrently on the owning PE;
/// - no RDMA `put` or `get` that covers it;
/// - no use, on the owning PE, of a local slice of the array (such as from `local_as_mut_slice`) while it runs.
///
/// Breaking this is a data race, which is undefined behaviour.
pub trait UnsafeShiftOps<T: ElementShiftOps>: private::LamellarArrayPrivate<T> {
    /// This call performs an in place left shift of `val` bits on the element specified by `index`.
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed.
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let idx = 53;
    /// let val = 2;
    /// let req = unsafe{ array.shl(idx,val) };
    /// req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeShiftOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn shl(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        self.inner_array()
            .initiate_op(val, index, ArrayOpCmd::Shl, self.as_lamellar_byte_array())
    }

    /// This call performs a batched version of the [shl][ShiftOps::shl] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [ShiftOps] documentation for more information on batch operation input
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let indices = vec![3,54,12,88,29,68];
    /// let req = unsafe{ array.batch_shl(indices,3) };
    /// req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeShiftOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn batch_shl<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayBatchOpHandle {
        // self.inner_array().initiate_batch_op(val, index, ArrayOpCmd::Shl)
        self.inner_array().initiate_batch_op(
            val,
            index,
            ArrayOpCmd::Shl,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs an in place left shift of `val` bits on the element specified by `index`, returning the old value
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the result after the (possibly remote) operation has finished.
    ///
    /// # Note
    /// This future is only lazy with respect to retrieving the result, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let idx = 53;
    /// let val = 2;
    /// let req = unsafe{ array.fetch_shl(idx,val) };
    /// let old = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeShiftOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn fetch_shl(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        self.inner_array()
            .initiate_batch_fetch_op_2(
                val,
                index,
                ArrayOpCmd::FetchShl,
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// This call performs a batched version of the [fetch_shl][ShiftOps::fetch_shl] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [ShiftOps] documentation for more information on batch operation input
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the results after the (possibly remote) operations have finished.
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let indices = vec![3,54,12,88,29,68];
    /// let req = unsafe{ array.batch_fetch_shl(indices,10) };
    /// let old_vals = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeShiftOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn batch_fetch_shl<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayFetchBatchOpHandle<T> {
        self.inner_array().initiate_batch_fetch_op_2(
            val,
            index,
            ArrayOpCmd::FetchShl,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs an in place right shift of `val` bits on the element specified by `index`.
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed.
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let idx = 53;
    /// let val = 2;
    /// let req = unsafe{ array.shl(idx,val) };
    /// req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeShiftOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn shr<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        self.inner_array()
            .initiate_op(val, index, ArrayOpCmd::Shr, self.as_lamellar_byte_array())
    }

    /// This call performs a batched version of the [shl][ShiftOps::shl] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [ShiftOps] documentation for more information on batch operation input
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let indices = vec![3,54,12,88,29,68];
    /// let req = unsafe{ array.batch_shr(indices,3) };
    /// req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeShiftOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn batch_shr<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayBatchOpHandle {
        // self.inner_array().initiate_batch_op(val, index, ArrayOpCmd::Shr)
        self.inner_array().initiate_batch_op(
            val,
            index,
            ArrayOpCmd::Shr,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs an in place right shift of `val` bits on the element specified by `index`, returning the old value
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the result after the (possibly remote) operation has finished.
    ///
    /// # Note
    /// This future is only lazy with respect to retrieving the result, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let idx = 53;
    /// let val = 2;
    /// let req = unsafe{ array.fetch_shl(idx,val) };
    /// let old = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeShiftOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn fetch_shr<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        self.inner_array()
            .initiate_batch_fetch_op_2(
                val,
                index,
                ArrayOpCmd::FetchShr,
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// This call performs a batched version of the [fetch_shr][ShiftOps::fetch_shr] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [ShiftOps] documentation for more information on batch operation input
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the results after the (possibly remote) operations have finished.
    ///
    /// # Note
    /// This future is only lazy with respect to checking for completion, not
    /// with respect to launching the operation. That is, the operation will
    /// occur regardless of if the future is ever polled or not, Enabling
    /// a "fire and forget" programming model.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::array::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
    ///
    /// let indices = vec![3,54,12,88,29,68];
    /// let req = unsafe{ array.batch_fetch_shr(indices,10) };
    /// let old_vals = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeShiftOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn batch_fetch_shr<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayFetchBatchOpHandle<T> {
        self.inner_array().initiate_batch_fetch_op_2(
            val,
            index,
            ArrayOpCmd::FetchShr,
            self.as_lamellar_byte_array(),
        )
    }
}

pub(crate) trait LocalShiftOps<T: Dist + ElementShiftOps> {
    fn local_shl(&mut self, idx_vals: impl Iterator<Item = (usize, T)>) {
        self.local_fetch_shl(idx_vals, false);
    }
    fn local_fetch_shl(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>>;
    fn local_shr(&mut self, idx_vals: impl Iterator<Item = (usize, T)>) {
        self.local_fetch_shr(idx_vals, false);
    }
    fn local_fetch_shr(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>>;
}

// macro_rules! impl_local_shift_op {
//     ($op:ident) => {
//         fn $op(
//             &mut self,
//             idx_vals: impl Iterator<Item = (usize, T)>,
//             fetch: bool,
//         ) -> Option<Vec<T>> {
//             match self {
//                 __LamellarMutLocalData::Slice(data) => data.$op(idx_vals, fetch),
//                 __LamellarMutLocalData::LocalLock(ref mut data) => {
//                     let mut slice: &mut [T] = &mut *data;
//                     slice.$op(idx_vals, fetch)
//                 }
//                 __LamellarMutLocalData::GlobalLock(ref mut data) => {
//                     let mut slice: &mut [T] = &mut *data;
//                     slice.$op(idx_vals, fetch)
//                 }
//                 __LamellarMutLocalData::NativeAtomic(ref mut data) => data.$op(idx_vals, fetch),
//                 __LamellarMutLocalData::GenericAtomic(ref mut data) => data.$op(idx_vals, fetch),
//                 __LamellarMutLocalData::NetworkAtomic(ref mut data) => data.$op(idx_vals, fetch),
//             }
//         }
//     };
// }

impl<T: Dist + ElementShiftOps> LocalShiftOps<T> for __LamellarMutLocalData<'_, T> {
    // impl_local_shift_op!(local_fetch_shl);
    // impl_local_shift_op!(local_fetch_shr);
    local_ops_fn!(local_fetch_shl,Option<Vec<T>>,idx_vals: impl Iterator<Item = (usize, T)>,fetch: bool);
    local_ops_fn!(local_fetch_shr,Option<Vec<T>>,idx_vals: impl Iterator<Item = (usize, T)>,fetch: bool);
}

// The same implementation for a locked `&mut [T]` and for the element-wise view of an UnsafeArray.
macro_rules! __impl_LocalShiftOps_on_elements {
    ($elems:ty) => {
        impl<T: Dist + ElementShiftOps> LocalShiftOps<T> for $elems {
            fn local_fetch_shl(
                &mut self,
                idx_vals: impl Iterator<Item = (usize, T)>,
                fetch: bool,
            ) -> Option<Vec<T>> {
                if fetch {
                    Some(
                        idx_vals
                            .map(|(i, val)| {
                                let old = self[i];
                                self[i] <<= val;
                                old
                            })
                            .collect(),
                    )
                } else {
                    idx_vals.for_each(|(i, val)| {
                        self[i] <<= val;
                    });
                    None
                }
            }

            fn local_fetch_shr(
                &mut self,
                idx_vals: impl Iterator<Item = (usize, T)>,
                fetch: bool,
            ) -> Option<Vec<T>> {
                if fetch {
                    Some(
                        idx_vals
                            .map(|(i, val)| {
                                let old = self[i];
                                self[i] >>= val;
                                old
                            })
                            .collect(),
                    )
                } else {
                    idx_vals.for_each(|(i, val)| {
                        self[i] >>= val;
                    });
                    None
                }
            }
        }
    };
}
__impl_LocalShiftOps_on_elements!(&mut [T]);
__impl_LocalShiftOps_on_elements!(crate::array::__LocalElems<'_, T>);
