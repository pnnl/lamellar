#![deny(unsafe_op_in_unsafe_fn)]
use crate::array::*;

use super::handle::{ArrayFetchBatchOpHandle, ArrayFetchOpHandle};

#[doc(alias("One-sided", "onesided"))]
/// The interface for remotely reading elements
///
/// These operations can be performed using any safe LamellarArray type.
/// For UnsafeArrays please see [UnsafeReadOnlyOps]
///
/// Both single element operations and batched element operations are provided
///
/// Generally if you are performing a large number of operations it will be better to
/// use a batched version instead of multiple single element opertations. While the
/// Runtime internally performs message aggregation for both single element and batched
/// operations, single element operations have to be treated as individual requests, resulting
/// in allocation and bookkeeping overheads. A single batched call on the other hand is treated
/// as a single request by the runtime.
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
/// # Examples
///```
/// use lamellar::array::prelude::*;
/// use futures_util::future::join_all;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = AtomicArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// let reqs = indices.iter().map(|i| array.load(*i)).collect::<Vec<_>>();
/// let vals_1 = array.block_on(async move {
///     // reqs.into_iter().map(|req| req.await).collect::<Vec<_>>()
///     join_all(reqs).await
/// });
/// let req = array.batch_load(indices);
/// let vals_2 = req.block();
/// for (v1,v2) in vals_1.iter().zip(vals_2.iter()){
///     assert_eq!(v1,v2);
/// }
///```
pub trait ReadOnlyOps<T: ElementOps>: private::LamellarArrayPrivate<T> {
    /// This call returns the value of the element at the specified index
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the result after the (possibly remote) operation as finished.
    ///
    /// # Element types from `#[derive(ArrayOps)]`
    /// For element types other than the built-in scalars (integers, floats, `bool` and their `Option`s),
    /// this currently reads this PE's local element 0 (or, on a PE that holds no elements, the unused slot of its
    /// allocation) as a placeholder operand. The read is not synchronized with concurrent writes to that element.
    /// Removing it (no operand for loads) is planned for 0.10.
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
    /// let req = array.load(53);
    /// let val = req.block();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn load<'a>(&self, index: usize) -> ArrayFetchOpHandle<T> {
        self.inner_array()
            .initiate_batch_load(index, self.as_lamellar_byte_array())
            .into()
    }

    /// Equivalent to calling [`Self::load`] and immediately blocking the calling thread until the operation completes, returning the value.
    ///
    /// See [`Self::load`] for full documentation.
    fn blocking_load(&self, index: usize) -> T {
        self.load(index).block()
    }

    /// This call performs a batched version of the [load][ReadOnlyOps::load] function,
    /// return a vector of values rather than a single value.
    ///
    /// Instead of a single index, this function expects a list of indicies to load
    /// (See the [OpInput] documentation for a description of valid input containers)
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the results after the (possibly remote) operations have finished.
    ///
    /// # Element types from `#[derive(ArrayOps)]`
    /// For element types other than the built-in scalars (integers, floats, `bool` and their `Option`s),
    /// this currently reads this PE's local element 0 (or, on a PE that holds no elements, the unused slot of its
    /// allocation) as a placeholder operand. The read is not synchronized with concurrent writes to that element.
    /// Removing it (no operand for loads) is planned for 0.10.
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
    /// let indices = vec![3,54,12,88,29,68];
    /// let req = array.batch_load(indices.clone());
    /// let vals = req.block();
    /// assert_eq!(vals.len(),indices.len());
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    fn batch_load<'a>(&self, index: impl OpInput<'a, usize>) -> ArrayFetchBatchOpHandle<T> {
        self.inner_array()
            .initiate_batch_load_local_fast(index, self.as_lamellar_byte_array())
    }
}

#[doc(alias("One-sided", "onesided"))]
/// The interface for remotely reading elements
///
/// These operations can be performed using any LamellarArray type.
///
/// Both single element operations and batched element operations are provided
///
/// Generally if you are performing a large number of operations it will be better to
/// use a batched version instead of multiple single element opertations. While the
/// Runtime internally performs message aggregation for both single element and batched
/// operations, single element operations have to be treated as individual requests, resulting
/// in allocation and bookkeeping overheads. A single batched call on the other hand is treated
/// as a single request by the runtime.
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
/// # Examples
///```
/// use lamellar::array::prelude::*;
/// use futures_util::future::join_all;
///
/// let world = LamellarWorldBuilder::new().build();
/// let array = UnsafeArray::<usize>::new(&world,100,Distribution::Block).block();
///
/// let indices = vec![3,54,12,88,29,68];
/// let reqs = indices.iter().map(|i| unsafe{array.load(*i)}).collect::<Vec<_>>();
/// let vals_1 = array.block_on(async move {
///     // reqs.into_iter().map(|req| req.await).collect::<Vec<_>>()
///     join_all(reqs).await
/// });
/// let req = unsafe{array.batch_load(indices)};
/// let vals_2 = req.block();
/// for (v1,v2) in vals_1.iter().zip(vals_2.iter()){
///     assert_eq!(v1,v2);
/// }
///```
///
/// # Safety
/// An [UnsafeArray][crate::array::UnsafeArray] does no synchronization: the PE that owns an element reads it with an
/// ordinary, non-atomic load, on whichever worker thread runs the request. Until the operation has completed (its
/// handle has been awaited or blocked on), the caller must ensure that nothing writes the same element, from any PE:
/// no element operation that modifies it, no RDMA `put` that covers it, and no write through a local mutable slice of
/// the array on the owning PE. Breaking this is a data race, which is undefined behaviour.
pub trait UnsafeReadOnlyOps<T: ElementOps>: private::LamellarArrayPrivate<T> {
    /// This call returns the value of the element at the specified index for an [UnsafeArray]
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the result after the (possibly remote) operation as finished.
    ///
    /// # Element types from `#[derive(ArrayOps)]`
    /// For element types other than the built-in scalars (integers, floats, `bool` and their `Option`s),
    /// this currently reads this PE's local element 0 (or, on a PE that holds no elements, the unused slot of its
    /// allocation) as a placeholder operand. The read is not synchronized with concurrent writes to that element.
    /// Removing it (no operand for loads) is planned for 0.10.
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
    /// let req = unsafe{ array.load(53)};
    /// let val = req.block();
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeReadOnlyOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn load<'a>(&self, index: usize) -> ArrayFetchOpHandle<T> {
        self.inner_array()
            .initiate_batch_load(index, self.as_lamellar_byte_array())
            .into()
    }

    /// This call performs a batched version of the [load][ReadOnlyOps::load] function,
    /// return a vector of values rather than a single value.
    ///
    /// Instead of a single index, this function expects a list of indicies to load
    /// (See the [OpInput] documentation for a description of valid input containers)
    ///
    /// A future is returned as the result of this call, which is used to retrieve
    /// the results after the (possibly remote) operations have finished.
    ///
    /// # Element types from `#[derive(ArrayOps)]`
    /// For element types other than the built-in scalars (integers, floats, `bool` and their `Option`s),
    /// this currently reads this PE's local element 0 (or, on a PE that holds no elements, the unused slot of its
    /// allocation) as a placeholder operand. The read is not synchronized with concurrent writes to that element.
    /// Removing it (no operand for loads) is planned for 0.10.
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
    /// let indices = vec![3,54,12,88,29,68];
    /// let req = unsafe{ array.batch_load(indices.clone())};
    /// let vals = req.block();
    /// assert_eq!(vals.len(),indices.len());
    ///```
    ///
    /// # Safety
    /// See the [trait-level safety section](UnsafeReadOnlyOps#safety).
    //#[tracing::instrument(skip_all, level = "debug")]
    unsafe fn batch_load<'a>(&self, index: impl OpInput<'a, usize>) -> ArrayFetchBatchOpHandle<T> {
        self.inner_array()
            .initiate_batch_load_local_fast(index, self.as_lamellar_byte_array())
    }
}

pub(crate) trait LocalReadOnlyOps<T: ElementOps> {
    fn local_load<'a>(&self, idx_vals: impl Iterator<Item = (usize, T)>) -> Vec<T>;
}

impl<T: ElementOps> LocalReadOnlyOps<T> for __LamellarMutLocalData<'_, T> {
    fn local_load<'a>(&self, idx_vals: impl Iterator<Item = (usize, T)>) -> Vec<T> {
        match self {
            __LamellarMutLocalData::Slice(data) => data.local_load(idx_vals),
            __LamellarMutLocalData::LocalLock(data) => {
                let slice: &[T] = data;
                slice.local_load(idx_vals)
            }
            __LamellarMutLocalData::GlobalLock(data) => {
                let slice: &[T] = data;
                slice.local_load(idx_vals)
            }
            __LamellarMutLocalData::NativeAtomic(data) => data.local_load(idx_vals),
            __LamellarMutLocalData::GenericAtomic(data) => data.local_load(idx_vals),
            __LamellarMutLocalData::NetworkAtomic(data) => data.local_load(idx_vals),
        }
    }
}

impl<T: ElementOps> LocalReadOnlyOps<T> for __LamellarLocalData<'_, T> {
    fn local_load<'a>(&self, idx_vals: impl Iterator<Item = (usize, T)>) -> Vec<T> {
        match self {
            __LamellarLocalData::Slice(data) => data.local_load(idx_vals),
            __LamellarLocalData::LocalLock(data) => {
                let slice: &[T] = data;
                slice.local_load(idx_vals)
            }
            __LamellarLocalData::GlobalLock(data) => {
                let slice: &[T] = data;
                slice.local_load(idx_vals)
            }
            __LamellarLocalData::NativeAtomic(data) => data.local_load(idx_vals),
            __LamellarLocalData::GenericAtomic(data) => data.local_load(idx_vals),
            __LamellarLocalData::NetworkAtomic(data) => data.local_load(idx_vals),
        }
    }
}

// The same implementation for a locked `&mut [T]` and for the element-wise view of an UnsafeArray.
macro_rules! __impl_LocalReadOnlyOps_on_elements {
    ($elems:ty) => {
        impl<T: ElementOps> LocalReadOnlyOps<T> for $elems {
            fn local_load<'a>(&self, idx_vals: impl Iterator<Item = (usize, T)>) -> Vec<T> {
                idx_vals.map(|(i, _)| self[i]).collect()
            }
        }
    };
}
__impl_LocalReadOnlyOps_on_elements!(&mut [T]);
__impl_LocalReadOnlyOps_on_elements!(crate::array::__LocalElems<'_, T>);

impl<T: ElementOps> LocalReadOnlyOps<T> for &[T] {
    fn local_load<'a>(&self, idx_vals: impl Iterator<Item = (usize, T)>) -> Vec<T> {
        idx_vals.map(|(i, _)| self[i]).collect()
    }
}
