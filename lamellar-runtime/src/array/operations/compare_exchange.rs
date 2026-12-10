#![deny(unsafe_op_in_unsafe_fn)]
use crate::array::*;

use super::handle::{ArrayResultBatchOpHandle, ArrayResultOpHandle};

/// Supertrait specifying elements of the array support remote Equality operations
/// - ```==```
/// - ```!=```
#[diagnostic::on_unimplemented(
    message = "`{Self}` does not support remote equality comparison",
    label = "`{Self}` does not implement `ElementCompareEqOps`",
    note = "the element type needs `Eq`, as well as `Dist`"
)]
pub trait ElementCompareEqOps: std::cmp::Eq + Dist + Sized //+ AmDist
{
}
// impl<T> ElementCompareEqOps for T where T: std::cmp::Eq + Dist //+ AmDist,,,,,,,,,,,,
// {
// }

/// Supertrait specifying elements of the array support remote Partial Equality operations
#[diagnostic::on_unimplemented(
    message = "`{Self}` does not support remote partial-equality comparison",
    label = "`{Self}` does not implement `ElementComparePartialEqOps`",
    note = "the element type needs `PartialEq`, `PartialOrd` and `Sub<Output = Self>`, as well as `Dist`"
)]
pub trait ElementComparePartialEqOps:
    std::cmp::PartialEq + std::cmp::PartialOrd + std::ops::Sub<Output = Self> + Dist + Sized
//+ AmDist
{
}
// impl<T> ElementComparePartialEqOps for T where
//     T: std::cmp::PartialEq + std::cmp::PartialOrd + Dist //+ AmDist
// {
// }

#[doc(alias("One-sided", "onesided"))]
/// The interface for performing remote compare and exchange operations on array elements
///
/// These operations can be performed using any safe [LamellarWriteArray] type
/// for UnsafeArrays please see [UnsafeCompareExchangeOps] instead.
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
/// For both single index and batched operations there are no guarantees to the order in which individual operations occur (an individal operation is guaranteed to be atomic though)
///
/// # Batched Types
/// Three types of batched operations can be performed
///
/// Currently only the indicies and new values can be batched, for all the batch types below you can only pass a single `current val` which will be used in each individual operation of the batch
/// We plan to support batched `current vals` in a future release.
/// ## One Value - Many Indicies
/// In this type, the same value will be applied to the provided indices
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// let current = 0;
/// let new = 10;
/// array.batch_compare_exchange(indices,current,new).block();
///```
/// ## Many Values - One Index
/// In this type, multiple values will be applied to the given index
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let new_vals = vec![3,54,11101,88,29,68];
/// let current = 0;
/// let index = 10;
/// array.batch_compare_exchange(index,current,new_vals).block();
///```
/// ## Many Values - Many Indicies
/// In this type, values and indices have a one-to-one correspondance.
///
/// If the two lists are unequal in length, the longer of the two will be truncated so that it matches the length of the shorter
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// let new_vals = vec![12,2,1,10000,12,13];
/// let current = 0;
/// array.batch_compare_exchange(indices,current,new_vals).block();
///```
pub trait CompareExchangeOps<T: ElementCompareEqOps>: private::LamellarArrayPrivate<T> {
    /// This call stores the `new` value into the element specified by `index` if the current value is the same as `current`.
    ///
    /// the return value is a result indicating whether the new value was written into the element and contains the previous value.
    /// On success this previous value is gauranteed to be equal to `current`
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed and retrieve the returned value.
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
    /// let current = 0;
    /// let req = array.compare_exchange(idx,current,val);
    /// let result = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn compare_exchange<'a>(&self, index: usize, current: T, new: T) -> ArrayResultOpHandle<T> {
        self.inner_array()
            .initiate_batch_result_op_2(
                new,
                index,
                ArrayOpCmd::CompareExchange(current),
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// Equivalent to calling [`Self::compare_exchange`] and immediately blocking the calling thread until the operation completes.
    ///
    /// Returns `Ok(old_val)` if the exchange succeeded (current matched), or `Err(current_val)` if it failed.
    /// See [`Self::compare_exchange`] for full documentation.
    fn blocking_compare_exchange(&self, index: usize, current: T, new: T) -> Result<T, T> {
        self.compare_exchange(index, current, new).block()
    }

    /// This call performs a batched version of the [compare_exchange][CompareExchangeOps::compare_exchange] function,
    ///
    /// Instead of a single value and index this function expects a list of (new)`vals`, or a list of `indices` or both.
    /// Note that presently only a single `current` value can be provided, and will be used for all operations in the batch.
    /// Please see the general [CompareExchangeOps] documentation for more information on batch operation input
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
    /// let current = 0;
    /// let req = array.batch_compare_exchange(indices,current,10);
    /// let results = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn batch_compare_exchange<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        current: T,
        new: impl OpInput<'a, T>,
    ) -> ArrayResultBatchOpHandle<T> {
        self.inner_array().initiate_batch_result_op_2(
            new,
            index,
            ArrayOpCmd::CompareExchange(current),
            self.as_lamellar_byte_array(),
        )
    }
}

#[doc(alias("One-sided", "onesided"))]
/// The interface for performing remote compare and exchange operations within a given epsilon on array elements
///
/// Useful for element types that only impl [PartialEq][std::cmp::PartialEq] instead of [Eq][std::cmp::Eq] (e.g `f32`,`f64`).
///
/// These operations can be performed using any safe [LamellarWriteArray] type
/// for UnsafeArrays please see [UnsafeCompareExchangeOps] instead.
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
/// # Batched Types
/// Three types of batched operations can be performed
///
/// Currently only the indicies and new values can be batched, for all the batch types below you can only pass a single `current val` and a single `epsilon` which will be used in each individual operation of the batch
/// We plan to support batched `current vals` and `epsilons` in a future release.
///
/// ## One Value - Many Indicies
/// In this type, the same value will be applied to the provided indices
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<f32>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,11,88,29,68];
/// let current = 0.0;
/// let new = 10.5;
/// let epsilon = 0.1;
/// array.batch_compare_exchange_epsilon(indices,current,new,epsilon).block();
///```
/// ## Many Values - One Index
/// In this type, multiple values will be applied to the given index
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<f32>::new(&world,100,Distribution::Block).block();
///
/// let new_vals = vec![3.0,54.8,12.9,88.1,29.2,68.9];
/// let current = 0.0;
/// let index = 10;
/// let epsilon = 0.1;
/// array.batch_compare_exchange_epsilon(index,current,new_vals,epsilon).block();
///```
/// ## Many Values - Many Indicies
/// In this type, values and indices have a one-to-one correspondance.
///
/// If the two lists are unequal in length, the longer of the two will be truncated so that it matches the length of the shorter
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<f32>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// let new_vals = vec![12.1,2.321,1.7,10000.0,12.4,13.7];
/// let current = 0.0;
/// let epsilon = 0.1;
/// array.batch_compare_exchange_epsilon(indices,current,new_vals,epsilon).block();
///```
pub trait CompareExchangeEpsilonOps<T: ElementComparePartialEqOps>:
    private::LamellarArrayPrivate<T>
{
    /// This call stores the `new` value into the element specified by `index` if the current value is the same as `current` plus or minus `epslion`.
    ///
    /// e.g. ``` if current - epsilon < array[index] && array[index] < current + epsilon { array[index] = new }```
    ///
    /// The return value is a result indicating whether the new value was written into the element and contains the previous value.
    /// On success this previous value is gauranteed to be within epsilon of `current`
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed and retrieve the returned value.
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
    /// let array = AtomicArray::<f32>::new(&world,100,Distribution::Block).block();
    ///
    /// let idx = 53;
    /// let val = 10.3;
    /// let current = 0.0;
    /// let epsilon = 0.1;
    /// let req = array.compare_exchange_epsilon(idx,current,val,epsilon);
    /// let result = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn compare_exchange_epsilon<'a>(
        &self,
        index: usize,
        current: T,
        new: T,
        eps: T,
    ) -> ArrayResultOpHandle<T> {
        self.inner_array()
            .initiate_batch_result_op_2(
                new,
                index,
                ArrayOpCmd::CompareExchangeEps(current, eps),
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// Equivalent to calling [`Self::compare_exchange_epsilon`] and immediately blocking the calling thread until the operation completes.
    ///
    /// Returns `Ok(old_val)` if the exchange succeeded (current was within `eps`), or `Err(current_val)` if it failed.
    /// See [`Self::compare_exchange_epsilon`] for full documentation.
    fn blocking_compare_exchange_epsilon(
        &self,
        index: usize,
        current: T,
        new: T,
        eps: T,
    ) -> Result<T, T> {
        self.compare_exchange_epsilon(index, current, new, eps)
            .block()
    }

    /// This call performs a batched version of the [compare_exchange_epsilon][CompareExchangeEpsilonOps::compare_exchange_epsilon] function,
    ///
    /// Instead of a single value and index this function expects a list of (new)`vals`, or a list of `indices` or both.
    /// Note that presently only a single `current` value and a single `epsilon` value can be provided, and they will be used for all operations in the batch.
    /// Please see the general [CompareExchangeEpsilonOps] documentation for more information on batch operation input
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
    /// let array = AtomicArray::<f32>::new(&world,100,Distribution::Block).block();
    ///
    /// let indices = vec![3,54,12,88,29,68];
    /// let current = 0.0;
    /// let epsilon = 0.001;
    /// let req = array.batch_compare_exchange_epsilon(indices,current,10.321,epsilon);
    /// let results = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn batch_compare_exchange_epsilon<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        current: T,
        new: impl OpInput<'a, T>,
        eps: T,
    ) -> ArrayResultBatchOpHandle<T> {
        self.inner_array().initiate_batch_result_op_2(
            new,
            index,
            ArrayOpCmd::CompareExchangeEps(current, eps),
            self.as_lamellar_byte_array(),
        )
    }
}

#[doc(alias("One-sided", "onesided"))]
/// The interface for performing remote compare and exchange operations on [UnsafeArray] elements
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
/// # Batched Types
/// Three types of batched operations can be performed
///
/// Currently only the indicies and new values can be batched, for all the batch types below you can only pass a single `current val` which will be used in each individual operation of the batch
/// We plan to support batched `current vals` in a future release.
/// ## One Value - Many Indicies
/// In this type, the same value will be applied to the provided indices
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// let current = 0;
/// let new = 10;
/// unsafe{array.batch_compare_exchange(indices,current,new).block()};
///```
/// ## Many Values - One Index
/// In this type, multiple values will be applied to the given index
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let new_vals = vec![3,54,11101,88,29,68];
/// let current = 0;
/// let index = 10;
/// unsafe{array.batch_compare_exchange(index,current,new_vals).block()};
///```
/// ## Many Values - Many Indicies
/// In this type, values and indices have a one-to-one correspondance.
///
/// If the two lists are unequal in length, the longer of the two will be truncated so that it matches the length of the shorter
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// let new_vals = vec![12,2,1,10000,12,13];
/// let current = 0;
/// unsafe{array.batch_compare_exchange(indices,current,new_vals).block()};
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
pub trait UnsafeCompareExchangeOps<T: ElementCompareEqOps>:
    private::LamellarArrayPrivate<T>
{
    /// This call stores the `new` value into the element specified by `index` if the current value is the same as `current`.
    ///
    /// the return value is a result indicating whether the new value was written into the element and contains the previous value.
    /// On success this previous value is gauranteed to be equal to `current`
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed and retrieve the returned value.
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
    /// let current = 0;
    /// let req = unsafe{ array.compare_exchange(idx,current,val)};
    /// let result = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeCompareExchangeOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn compare_exchange<'a>(
        &self,
        index: usize,
        current: T,
        new: T,
    ) -> ArrayResultOpHandle<T> {
        self.inner_array()
            .initiate_batch_result_op_2(
                new,
                index,
                ArrayOpCmd::CompareExchange(current),
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// Equivalent to calling [`Self::compare_exchange`] (unsafe) and immediately blocking the calling thread until the operation completes.
    ///
    /// Returns `Ok(old_val)` if the exchange succeeded, or `Err(current_val)` if it failed.
    ///
    /// # Safety
    /// See [`Self::compare_exchange`] for safety requirements.
    unsafe fn blocking_compare_exchange(&self, index: usize, current: T, new: T) -> Result<T, T> {
        // SAFETY: forwards this fn's arguments unchanged, so the caller's upholding of the `# Safety` contract of `Self::compare_exchange` carries over.
        unsafe { self.compare_exchange(index, current, new) }.block()
    }

    /// This call performs a batched version of the [compare_exchange][CompareExchangeOps::compare_exchange] function,
    ///
    /// Instead of a single value and index this function expects a list of (new)`vals`, or a list of `indices` or both.
    /// Note that presently only a single `current` value can be provided, and will be used for all operations in the batch.
    /// Please see the general [CompareExchangeOps] documentation for more information on batch operation input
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
    /// let current = 0;
    /// let req = unsafe{ array.batch_compare_exchange(indices,current,10)};
    /// let results = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeCompareExchangeOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn batch_compare_exchange<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        current: T,
        new: impl OpInput<'a, T>,
    ) -> ArrayResultBatchOpHandle<T> {
        self.inner_array().initiate_batch_result_op_2(
            new,
            index,
            ArrayOpCmd::CompareExchange(current),
            self.as_lamellar_byte_array(),
        )
    }
}

#[doc(alias("One-sided", "onesided"))]
/// The interface for performing remote compare and exchange operations within a given epsilon on [UnsafeArray] elements
///
/// Useful for element types that only impl [PartialEq][std::cmp::PartialEq] instead of [Eq][std::cmp::Eq] (e.g `f32`,`f64`).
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
/// For both single index and batched operations there are no guarantees to the order in which individual operations occur.
///
/// # Batched Types
/// Three types of batched operations can be performed
///
/// Currently only the indicies and new values can be batched, for all the batch types below you can only pass a single `current val` and a single `epsilon` which will be used in each individual operation of the batch
/// We plan to support batched `current vals` and `epsilons` in a future release.
///
/// ## One Value - Many Indicies
/// In this type, the same value will be applied to the provided indices
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = UnsafeArray::<f32>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,11,88,29,68];
/// let current = 0.0;
/// let new = 10.5;
/// let epsilon = 0.1;
/// unsafe{array.batch_compare_exchange_epsilon(indices,current,new,epsilon).block()};
///```
/// ## Many Values - One Index
/// In this type, multiple values will be applied to the given index
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = UnsafeArray::<f32>::new(&world,100,Distribution::Block).block();
///
/// let new_vals = vec![3.0,54.8,12.9,88.1,29.2,68.9];
/// let current = 0.0;
/// let index = 10;
/// let epsilon = 0.1;
/// unsafe{array.batch_compare_exchange_epsilon(index,current,new_vals,epsilon).block()};
///```
/// ## Many Values - Many Indicies
/// In this type, values and indices have a one-to-one correspondance.
///
/// If the two lists are unequal in length, the longer of the two will be truncated so that it matches the length of the shorter
///```
/// use lamellar::array::prelude::*;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = UnsafeArray::<f32>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// let new_vals = vec![12.1,2.321,1.7,10000.0,12.4,13.7];
/// let current = 0.0;
/// let epsilon = 0.1;
/// unsafe{array.batch_compare_exchange_epsilon(indices,current,new_vals,epsilon).block()};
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
pub trait UnsafeCompareExchangeEpsilonOps<T: ElementComparePartialEqOps>:
    private::LamellarArrayPrivate<T>
{
    /// This call stores the `new` value into the element specified by `index` if the current value is the same as `current` plus or minus `epslion`.
    ///
    /// e.g. ``` if current - epsilon < array[index] && array[index] < current + epsilon { array[index] = new }```
    ///
    /// The return value is a result indicating whether the new value was written into the element and contains the previous value.
    /// On success this previous value is gauranteed to be within epsilon of `current`
    ///
    /// A future is returned as the result of this call, which is used to detect when the operation has completed and retrieve the returned value.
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
    /// let array = UnsafeArray::<f32>::new(&world,100,Distribution::Block).block();
    ///
    /// let idx = 53;
    /// let val = 10.3;
    /// let current = 0.0;
    /// let epsilon = 0.1;
    /// let req = unsafe{ array.compare_exchange_epsilon(idx,current,val,epsilon)};
    /// let result = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeCompareExchangeEpsilonOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn compare_exchange_epsilon<'a>(
        &self,
        index: usize,
        current: T,
        new: T,
        eps: T,
    ) -> ArrayResultOpHandle<T> {
        self.inner_array()
            .initiate_batch_result_op_2(
                new,
                index,
                ArrayOpCmd::CompareExchangeEps(current, eps),
                self.as_lamellar_byte_array(),
            )
            .into()
    }

    /// Equivalent to calling [`Self::compare_exchange_epsilon`] (unsafe) and immediately blocking the calling thread until the operation completes.
    ///
    /// Returns `Ok(old_val)` if the exchange succeeded, or `Err(current_val)` if it failed.
    ///
    /// # Safety
    /// See [`Self::compare_exchange_epsilon`] for safety requirements.
    unsafe fn blocking_compare_exchange_epsilon(
        &self,
        index: usize,
        current: T,
        new: T,
        eps: T,
    ) -> Result<T, T> {
        // SAFETY: forwards this fn's arguments unchanged, so the caller's upholding of the `# Safety` contract of `Self::compare_exchange_epsilon` carries over.
        unsafe { self.compare_exchange_epsilon(index, current, new, eps) }.block()
    }

    /// This call performs a batched version of the [compare_exchange_epsilon][CompareExchangeEpsilonOps::compare_exchange_epsilon] function,
    ///
    /// Instead of a single value and index this function expects a list of (new)`vals`, or a list of `indices` or both.
    /// Note that presently only a single `current` value and a single `epsilon` value can be provided, and they will be used for all operations in the batch.
    /// Please see the general [CompareExchangeEpsilonOps] documentation for more information on batch operation input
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
    /// let array = UnsafeArray::<f32>::new(&world,100,Distribution::Block).block();
    ///
    /// let indices = vec![3,54,12,88,29,68];
    /// let current = 0.0;
    /// let epsilon = 0.001;
    /// let req = unsafe{ array.batch_compare_exchange_epsilon(indices,current,10.321,epsilon)};
    /// let results = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeCompareExchangeEpsilonOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn batch_compare_exchange_epsilon<'a>(
        &self,
        index: impl OpInput<'a, usize>,
        current: T,
        new: impl OpInput<'a, T>,
        eps: T,
    ) -> ArrayResultBatchOpHandle<T> {
        self.inner_array().initiate_batch_result_op_2(
            new,
            index,
            ArrayOpCmd::CompareExchangeEps(current, eps),
            self.as_lamellar_byte_array(),
        )
    }
}

pub(crate) trait LocalCompareExchangeOps<T: ElementCompareEqOps> {
    fn local_compare_exchange(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        current: T,
    ) -> Vec<Result<T, T>>;
}

impl<T: ElementCompareEqOps> LocalCompareExchangeOps<T> for __LamellarMutLocalData<'_, T> {
    // fn local_compare_exchange(
    //     &mut self,
    //     idx_vals: impl Iterator<Item = (usize, T)>,
    //     current: T,
    // ) -> Vec<Result<T, T>> {
    //     match self {
    //         __LamellarMutLocalData::Slice(data) => data.local_compare_exchange(idx_vals, current),
    //         __LamellarMutLocalData::LocalLock(ref mut data) => {
    //             let mut slice: &mut [T] = &mut *data;
    //             slice.local_compare_exchange(idx_vals, current)
    //         }
    //         __LamellarMutLocalData::GlobalLock(ref mut data) => {
    //             let mut slice: &mut [T] = &mut *data;
    //             slice.local_compare_exchange(idx_vals, current)
    //         }
    //         __LamellarMutLocalData::NativeAtomic(ref mut data) => {
    //             data.local_compare_exchange(idx_vals, current)
    //         }
    //         __LamellarMutLocalData::GenericAtomic(ref mut data) => {
    //             data.local_compare_exchange(idx_vals, current)
    //         }
    //         __LamellarMutLocalData::NetworkAtomic(ref mut data) => {
    //             data.local_compare_exchange(idx_vals, current)
    //         }
    //     }
    // }
    local_ops_fn!(local_compare_exchange,Vec<Result<T, T>>, idx_vals: impl Iterator<Item = (usize, T)>, current: T);
}

// The same implementation for a locked `&mut [T]` and for the element-wise view of an UnsafeArray.
macro_rules! __impl_LocalCompareExchangeOps_on_elements {
    ($elems:ty) => {
        impl<T: ElementCompareEqOps> LocalCompareExchangeOps<T> for $elems {
            fn local_compare_exchange(
                &mut self,
                idx_vals: impl Iterator<Item = (usize, T)>,
                current: T,
            ) -> Vec<Result<T, T>> {
                idx_vals
                    .map(|(idx, val)| {
                        if self[idx] == current {
                            self[idx] = val;
                            Ok(current)
                        } else {
                            Err(self[idx])
                        }
                    })
                    .collect()
            }
        }
    };
}
__impl_LocalCompareExchangeOps_on_elements!(&mut [T]);
__impl_LocalCompareExchangeOps_on_elements!(crate::array::__LocalElems<'_, T>);

pub(crate) trait LocalCompareExchangeOpsEpsilon<T: ElementComparePartialEqOps> {
    fn local_compare_exchange_epsilon(
        &mut self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        current: T,
        eps: T,
    ) -> Vec<Result<T, T>>;
}

impl<T: Dist + ElementComparePartialEqOps> LocalCompareExchangeOpsEpsilon<T>
    for __LamellarMutLocalData<'_, T>
{
    // fn local_compare_exchange_epsilon(
    //     &mut self,
    //     idx_vals: impl Iterator<Item = (usize, T)>,
    //     current: T,
    //     eps: T,
    // ) -> Vec<Result<T, T>> {
    //     match self {
    //         __LamellarMutLocalData::Slice(data) => {
    //             data.local_compare_exchange_epsilon(idx_vals, current, eps)
    //         }
    //         __LamellarMutLocalData::LocalLock(ref mut data) => {
    //             let mut slice: &mut [T] = &mut *data;
    //             slice.local_compare_exchange_epsilon(idx_vals, current, eps)
    //         }
    //         __LamellarMutLocalData::GlobalLock(ref mut data) => {
    //             let mut slice: &mut [T] = &mut *data;
    //             slice.local_compare_exchange_epsilon(idx_vals, current, eps)
    //         }
    //         __LamellarMutLocalData::NativeAtomic(ref mut data) => {
    //             data.local_compare_exchange_epsilon(idx_vals, current, eps)
    //         }
    //         __LamellarMutLocalData::GenericAtomic(ref mut data) => {
    //             data.local_compare_exchange_epsilon(idx_vals, current, eps)
    //         }
    //         __LamellarMutLocalData::NetworkAtomic(ref mut data) => {
    //             data.local_compare_exchange_epsilon(idx_vals, current, eps)
    //         }
    //     }
    // }
    local_ops_fn!(local_compare_exchange_epsilon,Vec<Result<T, T>>, idx_vals: impl Iterator<Item = (usize, T)>, current: T, eps: T);
}

// The same implementation for a locked `&mut [T]` and for the element-wise view of an UnsafeArray.
macro_rules! __impl_LocalCompareExchangeOpsEpsilon_on_elements {
    ($elems:ty) => {
        impl<T: Dist + ElementComparePartialEqOps> LocalCompareExchangeOpsEpsilon<T> for $elems {
            fn local_compare_exchange_epsilon(
                &mut self,
                idx_vals: impl Iterator<Item = (usize, T)>,
                current: T,
                eps: T,
            ) -> Vec<Result<T, T>> {
                idx_vals
                    .map(|(idx, val)| {
                        let same = if current < self[idx] {
                            self[idx] - current < eps
                        } else {
                            current - self[idx] < eps
                        };
                        if same {
                            self[idx] = val;
                            Ok(current)
                        } else {
                            Err(self[idx])
                        }
                    })
                    .collect()
            }
        }
    };
}
__impl_LocalCompareExchangeOpsEpsilon_on_elements!(&mut [T]);
__impl_LocalCompareExchangeOpsEpsilon_on_elements!(crate::array::__LocalElems<'_, T>);
