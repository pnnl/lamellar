use crate::array::*;

use super::handle::{
    ArrayBatchOpHandle, ArrayFetchBatchOpHandle, ArrayFetchOpHandle, ArrayOpHandle,
};
/// Supertrait specifying elements of the array support remote `min` / `max` operations
/// - Min ```val < stored```
/// - Max ```val > stored```
///
/// Users should not implement this directly, rather they should use the [trait@ArrayOps] derive macro
/// (with the `MinMax` or `All` option) for custom types.
///
/// # Floating point semantics
/// For `f32` / `f64` the stored value is replaced if and only if `val < stored` (`min`) or
/// `val > stored` (`max`). Consequently a stored `NaN` is never replaced, and a `NaN` argument never replaces anything.
pub trait ElementMinMaxOps: PartialOrd + Dist + Sized {}

#[doc(alias("One-sided", "onesided"))]
/// The interface for performing remote `min` / `max` operations on array elements
///
/// These operations can be performed using any safe [LamellarWriteArray] type
/// for UnsafeArrays please see [UnsafeMinMaxOps]
///
/// Both single element operations and batched element operations are provided
///
/// - `min` stores `val` into the element if `val < stored`
/// - `max` stores `val` into the element if `val > stored`
/// - the `fetch_` variants additionally return the value that was stored *before* the operation
///
/// Generally if you are performing a large number of operations it will be better to
/// use a batched version instead of multiple single element opertations. While the
/// Runtime internally performs message aggregation for both single element and batched
/// operations, single element operates have to be treated as individual requests, resulting
/// in allocation and bookkeeping overheads. A single batched call on the other hand is treated
/// as a single request by the runtime.
///
/// The results of a batched operation are returned to the user in the same order as the input indices.
///
/// # Floating point semantics
/// For `f32` / `f64` the stored value is replaced if and only if `val < stored` (`min`) or
/// `val > stored` (`max`). A stored `NaN` is therefore never replaced and a `NaN` argument never replaces anything.
/// (Note: non-negative IEEE-754 `f64` bit patterns are order preserving when interpreted as `u64`,
/// so an `AtomicArray<u64>` holding `f64::to_bits` values can use integer `min`/`max` for non-negative floats.)
///
/// # Name collision with the reduction methods
/// `min` and `max` share their names with the array reductions (`array.min()` / `array.max()`, which take no arguments).
/// Method call syntax resolves to the inherent reduction on array types that provide it, so to call the single element
/// operation with method syntax use the fully qualified form `MinMaxOps::min(&array, idx, val)` (or use
/// `blocking_min` / `min_unmanaged` / `batch_min`, which have no such conflict).
///
/// # Implementation note
/// Where the network hardware offers atomic min/max (e.g. shared memory, some libfabric providers) it is used directly.
/// On the UCX backends the NIC has no min/max atomics, so these operations execute as an active message on the owning PE
/// using a CPU atomic. Such operations must therefore not share a phase (i.e. not be in flight concurrently) with NIC-backed
/// operations (add, bit_or, bit_xor, ...) on the same elements.
///
/// # One-sided Operation
/// performing either single or batched operations are both one-sided, with the calling PE performing any necessary work to
/// initate and execute active messages that are sent to remote PEs.
/// For Ops that return results, the result will only be available on the calling PE.
///
/// # Note
/// For both single index and batched operations there are no guarantees to the order in which individual operations occur (an individal operation is guaranteed to be atomic though).
///
/// # Batched Types
/// Three types of batched operations can be performed: one value - many indices, many values - one index,
/// and many values - many indices (values and indices have a one-to-one correspondance; the longer list is truncated).
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// let vals = vec![12,2,1,10,12,13];
/// array.batch_fetch_min(indices,vals).block();
///```
pub trait MinMaxOps<T: ElementMinMaxOps>: private::LamellarArrayPrivate<T> {
    /// This call performs a `min` with the element specified by `index` and the supplied `val`:
    /// the element is replaced by `val` iff `val < stored` (see the trait documentation for floating point semantics).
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
    /// let val = 10;
    /// let req = MinMaxOps::min(&array,idx,val);
    /// req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn min<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        self.inner_array()
            .initiate_op(val, index, ArrayOpCmd::Min, self.as_lamellar_byte_array())
    }

    /// Equivalent to calling [`Self::min`] and immediately blocking the calling thread until the operation completes.
    ///
    /// See [`Self::min`] for full documentation.
    fn blocking_min(&self, index: usize, val: T) {
        self.min(index, val).block();
    }

    /// Equivalent to calling [`Self::min`] and immediately spawning the returned handle on the work queue.
    ///
    /// The operation is launched immediately but the caller has no means to directly observe completion;
    /// use [`wait_all`][crate::ActiveMessaging::wait_all] or a subsequent barrier to synchronize.
    fn min_unmanaged(&self, index: usize, val: T) {
        let _ = self.min(index, val).spawn();
    }

    /// This call performs a batched version of the [min][MinMaxOps::min] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [MinMaxOps] documentation for more information on batch operation input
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
    /// let req = array.batch_min(indices,10);
    /// req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn batch_min<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayBatchOpHandle {
        self.inner_array().initiate_batch_op(
            val,
            index,
            ArrayOpCmd::Min,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs a `min` with the element specified by `index` and the supplied `val`, returning the old value
    /// (the value stored before the operation, regardless of whether it was replaced).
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
    /// let val = 10;
    /// let req = array.fetch_min(idx,val);
    /// let old = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn fetch_min<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        self.inner_array()
            .initiate_batch_fetch_op_2(
                val,
                index,
                ArrayOpCmd::FetchMin,
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// Equivalent to calling [`Self::fetch_min`] and immediately blocking the calling thread until the operation completes, returning the old value.
    ///
    /// See [`Self::fetch_min`] for full documentation.
    fn blocking_fetch_min(&self, index: usize, val: T) -> T {
        self.fetch_min(index, val).block()
    }

    /// This call performs a batched version of the [fetch_min][MinMaxOps::fetch_min] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [MinMaxOps] documentation for more information on batch operation input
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
    /// let req = array.batch_fetch_min(indices,10);
    /// let old_vals = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn batch_fetch_min<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayFetchBatchOpHandle<T> {
        self.inner_array().initiate_batch_fetch_op_2(
            val,
            index,
            ArrayOpCmd::FetchMin,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs a `max` with the element specified by `index` and the supplied `val`:
    /// the element is replaced by `val` iff `val > stored` (see the trait documentation for floating point semantics).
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
    /// let val = 10;
    /// let req = MinMaxOps::max(&array,idx,val);
    /// req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn max<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        self.inner_array()
            .initiate_op(val, index, ArrayOpCmd::Max, self.as_lamellar_byte_array())
    }

    /// Equivalent to calling [`Self::max`] and immediately blocking the calling thread until the operation completes.
    ///
    /// See [`Self::max`] for full documentation.
    fn blocking_max(&self, index: usize, val: T) {
        self.max(index, val).block();
    }

    /// Equivalent to calling [`Self::max`] and immediately spawning the returned handle on the work queue.
    ///
    /// The operation is launched immediately but the caller has no means to directly observe completion;
    /// use [`wait_all`][crate::ActiveMessaging::wait_all] or a subsequent barrier to synchronize.
    fn max_unmanaged(&self, index: usize, val: T) {
        let _ = self.max(index, val).spawn();
    }

    /// This call performs a batched version of the [max][MinMaxOps::max] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [MinMaxOps] documentation for more information on batch operation input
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
    /// let req = array.batch_max(indices,10);
    /// req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn batch_max<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayBatchOpHandle {
        self.inner_array().initiate_batch_op(
            val,
            index,
            ArrayOpCmd::Max,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs a `max` with the element specified by `index` and the supplied `val`, returning the old value
    /// (the value stored before the operation, regardless of whether it was replaced).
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
    /// let val = 10;
    /// let req = array.fetch_max(idx,val);
    /// let old = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn fetch_max<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        self.inner_array()
            .initiate_batch_fetch_op_2(
                val,
                index,
                ArrayOpCmd::FetchMax,
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// Equivalent to calling [`Self::fetch_max`] and immediately blocking the calling thread until the operation completes, returning the old value.
    ///
    /// See [`Self::fetch_max`] for full documentation.
    fn blocking_fetch_max(&self, index: usize, val: T) -> T {
        self.fetch_max(index, val).block()
    }

    /// This call performs a batched version of the [fetch_max][MinMaxOps::fetch_max] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [MinMaxOps] documentation for more information on batch operation input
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
    /// let req = array.batch_fetch_max(indices,10);
    /// let old_vals = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn batch_fetch_max<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayFetchBatchOpHandle<T> {
        self.inner_array().initiate_batch_fetch_op_2(
            val,
            index,
            ArrayOpCmd::FetchMax,
            self.as_lamellar_byte_array(),
        )
    }
}

#[doc(alias("One-sided", "onesided"))]
/// The interface for performing remote `min` / `max` operations on [UnsafeArray] elements
///
/// All operations are unsafe: concurrent access to the same elements is not protected.
///
/// Both single element operations and batched element operations are provided
///
/// - `min` stores `val` into the element if `val < stored`
/// - `max` stores `val` into the element if `val > stored`
/// - the `fetch_` variants additionally return the value that was stored *before* the operation
///
/// Generally if you are performing a large number of operations it will be better to
/// use a batched version instead of multiple single element opertations. While the
/// Runtime internally performs message aggregation for both single element and batched
/// operations, single element operates have to be treated as individual requests, resulting
/// in allocation and bookkeeping overheads. A single batched call on the other hand is treated
/// as a single request by the runtime.
///
/// The results of a batched operation are returned to the user in the same order as the input indices.
///
/// # Floating point semantics
/// For `f32` / `f64` the stored value is replaced if and only if `val < stored` (`min`) or
/// `val > stored` (`max`). A stored `NaN` is therefore never replaced and a `NaN` argument never replaces anything.
/// (Note: non-negative IEEE-754 `f64` bit patterns are order preserving when interpreted as `u64`,
/// so an `AtomicArray<u64>` holding `f64::to_bits` values can use integer `min`/`max` for non-negative floats.)
///
/// # Name collision with the reduction methods
/// `min` and `max` share their names with the array reductions (`array.min()` / `array.max()`, which take no arguments).
/// Method call syntax resolves to the inherent reduction on array types that provide it, so to call the single element
/// operation with method syntax use the fully qualified form `UnsafeMinMaxOps::min(&array, idx, val)` (or use
/// `blocking_min` / `min_unmanaged` / `batch_min`, which have no such conflict).
///
/// # Implementation note
/// Where the network hardware offers atomic min/max (e.g. shared memory, some libfabric providers) it is used directly.
/// On the UCX backends the NIC has no min/max atomics, so these operations execute as an active message on the owning PE
/// using a CPU atomic. Such operations must therefore not share a phase (i.e. not be in flight concurrently) with NIC-backed
/// operations (add, bit_or, bit_xor, ...) on the same elements.
///
/// # One-sided Operation
/// performing either single or batched operations are both one-sided, with the calling PE performing any necessary work to
/// initate and execute active messages that are sent to remote PEs.
/// For Ops that return results, the result will only be available on the calling PE.
///
/// # Note
/// For both single index and batched operations there are no guarantees to the order in which individual operations occur (an individal operation is guaranteed to be atomic though).
///
/// # Batched Types
/// Three types of batched operations can be performed: one value - many indices, many values - one index,
/// and many values - many indices (values and indices have a one-to-one correspondance; the longer list is truncated).
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// let vals = vec![12,2,1,10,12,13];
/// unsafe{array.batch_fetch_min(indices,vals).block()};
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
pub trait UnsafeMinMaxOps<T: ElementMinMaxOps>: private::LamellarArrayPrivate<T> {
    /// This call performs a `min` with the element specified by `index` and the supplied `val`:
    /// the element is replaced by `val` iff `val < stored` (see the trait documentation for floating point semantics).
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
    /// let val = 10;
    /// let req = unsafe{ UnsafeMinMaxOps::min(&array,idx,val) };
    /// req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeMinMaxOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn min<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        self.inner_array()
            .initiate_op(val, index, ArrayOpCmd::Min, self.as_lamellar_byte_array())
    }

    /// Equivalent to calling [`Self::min`] and immediately blocking the calling thread until the operation completes.
    ///
    /// See [`Self::min`] for full documentation.
    ///
    /// # Safety
    /// See [`Self::min`] for safety requirements.
    unsafe fn blocking_min(&self, index: usize, val: T) {
        // SAFETY: forwards this fn's arguments unchanged, so the caller's upholding of the `# Safety` contract of `Self::min` carries over.
        unsafe { self.min(index, val) }.block()
    }

    /// Equivalent to calling [`Self::min`] and immediately spawning the returned handle on the work queue.
    ///
    /// The operation is launched immediately but the caller has no means to directly observe completion;
    /// use [`wait_all`][crate::ActiveMessaging::wait_all] or a subsequent barrier to synchronize.
    ///
    /// # Safety
    /// See [`Self::min`] for safety requirements.
    unsafe fn min_unmanaged(&self, index: usize, val: T) {
        // SAFETY: forwards this fn's arguments unchanged, so the caller's upholding of the `# Safety` contract of `Self::min` carries over.
        let _ = unsafe { self.min(index, val) }.spawn();
    }

    /// This call performs a batched version of the [min][UnsafeMinMaxOps::min] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [UnsafeMinMaxOps] documentation for more information on batch operation input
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
    /// let req = unsafe{ array.batch_min(indices,10) };
    /// req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeMinMaxOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn batch_min<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayBatchOpHandle {
        self.inner_array().initiate_batch_op(
            val,
            index,
            ArrayOpCmd::Min,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs a `min` with the element specified by `index` and the supplied `val`, returning the old value
    /// (the value stored before the operation, regardless of whether it was replaced).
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
    /// let val = 10;
    /// let req = unsafe{ array.fetch_min(idx,val) };
    /// let old = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeMinMaxOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn fetch_min<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        self.inner_array()
            .initiate_batch_fetch_op_2(
                val,
                index,
                ArrayOpCmd::FetchMin,
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// Equivalent to calling [`Self::fetch_min`] and immediately blocking the calling thread until the operation completes, returning the old value.
    ///
    /// See [`Self::fetch_min`] for full documentation.
    ///
    /// # Safety
    /// See [`Self::fetch_min`] for safety requirements.
    unsafe fn blocking_fetch_min(&self, index: usize, val: T) -> T {
        // SAFETY: forwards this fn's arguments unchanged, so the caller's upholding of the `# Safety` contract of `Self::fetch_min` carries over.
        unsafe { self.fetch_min(index, val) }.block()
    }

    /// This call performs a batched version of the [fetch_min][UnsafeMinMaxOps::fetch_min] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [UnsafeMinMaxOps] documentation for more information on batch operation input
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
    /// let req = unsafe{ array.batch_fetch_min(indices,10) };
    /// let old_vals = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeMinMaxOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn batch_fetch_min<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayFetchBatchOpHandle<T> {
        self.inner_array().initiate_batch_fetch_op_2(
            val,
            index,
            ArrayOpCmd::FetchMin,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs a `max` with the element specified by `index` and the supplied `val`:
    /// the element is replaced by `val` iff `val > stored` (see the trait documentation for floating point semantics).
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
    /// let val = 10;
    /// let req = unsafe{ UnsafeMinMaxOps::max(&array,idx,val) };
    /// req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeMinMaxOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn max<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        self.inner_array()
            .initiate_op(val, index, ArrayOpCmd::Max, self.as_lamellar_byte_array())
    }

    /// Equivalent to calling [`Self::max`] and immediately blocking the calling thread until the operation completes.
    ///
    /// See [`Self::max`] for full documentation.
    ///
    /// # Safety
    /// See [`Self::max`] for safety requirements.
    unsafe fn blocking_max(&self, index: usize, val: T) {
        // SAFETY: forwards this fn's arguments unchanged, so the caller's upholding of the `# Safety` contract of `Self::max` carries over.
        unsafe { self.max(index, val) }.block()
    }

    /// Equivalent to calling [`Self::max`] and immediately spawning the returned handle on the work queue.
    ///
    /// The operation is launched immediately but the caller has no means to directly observe completion;
    /// use [`wait_all`][crate::ActiveMessaging::wait_all] or a subsequent barrier to synchronize.
    ///
    /// # Safety
    /// See [`Self::max`] for safety requirements.
    unsafe fn max_unmanaged(&self, index: usize, val: T) {
        // SAFETY: forwards this fn's arguments unchanged, so the caller's upholding of the `# Safety` contract of `Self::max` carries over.
        let _ = unsafe { self.max(index, val) }.spawn();
    }

    /// This call performs a batched version of the [max][UnsafeMinMaxOps::max] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [UnsafeMinMaxOps] documentation for more information on batch operation input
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
    /// let req = unsafe{ array.batch_max(indices,10) };
    /// req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeMinMaxOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn batch_max<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayBatchOpHandle {
        self.inner_array().initiate_batch_op(
            val,
            index,
            ArrayOpCmd::Max,
            self.as_lamellar_byte_array(),
        )
    }

    /// This call performs a `max` with the element specified by `index` and the supplied `val`, returning the old value
    /// (the value stored before the operation, regardless of whether it was replaced).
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
    /// let val = 10;
    /// let req = unsafe{ array.fetch_max(idx,val) };
    /// let old = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeMinMaxOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn fetch_max<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        self.inner_array()
            .initiate_batch_fetch_op_2(
                val,
                index,
                ArrayOpCmd::FetchMax,
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// Equivalent to calling [`Self::fetch_max`] and immediately blocking the calling thread until the operation completes, returning the old value.
    ///
    /// See [`Self::fetch_max`] for full documentation.
    ///
    /// # Safety
    /// See [`Self::fetch_max`] for safety requirements.
    unsafe fn blocking_fetch_max(&self, index: usize, val: T) -> T {
        // SAFETY: forwards this fn's arguments unchanged, so the caller's upholding of the `# Safety` contract of `Self::fetch_max` carries over.
        unsafe { self.fetch_max(index, val) }.block()
    }

    /// This call performs a batched version of the [fetch_max][UnsafeMinMaxOps::fetch_max] function,
    ///
    /// Instead of a single value and index this function expects a list of `vals`, or a list of `indices` or both.
    /// Please see the general [UnsafeMinMaxOps] documentation for more information on batch operation input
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
    /// let req = unsafe{ array.batch_fetch_max(indices,10) };
    /// let old_vals = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeMinMaxOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn batch_fetch_max<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        val: impl OpInput<'a, T>,
    ) -> ArrayFetchBatchOpHandle<T> {
        self.inner_array().initiate_batch_fetch_op_2(
            val,
            index,
            ArrayOpCmd::FetchMax,
            self.as_lamellar_byte_array(),
        )
    }
}

pub(crate) trait LocalMinMaxOps<T: Dist + ElementMinMaxOps> {
    fn local_min(&mut self, idx_vals: impl Iterator<Item = (usize, T)>) {
        self.local_fetch_min(idx_vals, false);
    }
    fn local_fetch_min(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>>;
    fn local_max(&mut self, idx_vals: impl Iterator<Item = (usize, T)>) {
        self.local_fetch_max(idx_vals, false);
    }
    fn local_fetch_max(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        fetch: bool,
    ) -> Option<Vec<T>>;
}

impl<T: Dist + ElementMinMaxOps> LocalMinMaxOps<T> for __LamellarMutLocalData<'_, T> {
    local_ops_fn!(local_fetch_min, Option<Vec<T>>,idx_vals: impl Iterator<Item = (usize, T)>,fetch: bool);
    local_ops_fn!(local_fetch_max, Option<Vec<T>>,idx_vals: impl Iterator<Item = (usize, T)>,fetch: bool);
}

// The same implementation for a locked `&mut [T]` and for the element-wise view of an UnsafeArray.
macro_rules! __impl_LocalMinMaxOps_on_elements {
    ($elems:ty) => {
        impl<T: Dist + ElementMinMaxOps> LocalMinMaxOps<T> for $elems {
            fn local_fetch_min(
                &mut self,
                idx_vals: impl Iterator<Item = (usize, T)>,
                fetch: bool,
            ) -> Option<Vec<T>> {
                if fetch {
                    Some(
                        idx_vals
                            .map(|(i, val)| {
                                let old = self[i];
                                if val < self[i] {
                                    self[i] = val;
                                }
                                old
                            })
                            .collect(),
                    )
                } else {
                    idx_vals.for_each(|(i, val)| {
                        if val < self[i] {
                            self[i] = val;
                        }
                    });
                    None
                }
            }

            fn local_fetch_max(
                &mut self,
                idx_vals: impl Iterator<Item = (usize, T)>,
                fetch: bool,
            ) -> Option<Vec<T>> {
                if fetch {
                    Some(
                        idx_vals
                            .map(|(i, val)| {
                                let old = self[i];
                                if val > self[i] {
                                    self[i] = val;
                                }
                                old
                            })
                            .collect(),
                    )
                } else {
                    idx_vals.for_each(|(i, val)| {
                        if val > self[i] {
                            self[i] = val;
                        }
                    });
                    None
                }
            }
        }
    };
}
__impl_LocalMinMaxOps_on_elements!(&mut [T]);
__impl_LocalMinMaxOps_on_elements!(crate::array::__LocalElems<'_, T>);
