use crate::{
    AsLamellarBuffer, Dist, ElementArithmeticOps, ElementBitWiseOps, ElementComparePartialEqOps,
    LamellarBuffer, LamellarEnv,
    array::{
        collective::{
            algorithm::{
                do_all_gather, do_all_gather_in_buffer, do_all_reduce, do_all_reduce_bitwise,
                do_all_reduce_bitwise_in_buffer, do_all_reduce_comparison,
                do_all_reduce_comparison_in_buffer, do_all_reduce_in_buffer, do_all_to_all,
                do_all_to_all_in_buffer, do_broadcast, do_broadcast_in_buffer, do_gather,
                do_gather_in_buffer, do_reduce, do_reduce_bitwise, do_reduce_bitwise_in_buffer,
                do_reduce_comparison, do_reduce_comparison_in_buffer, do_reduce_in_buffer,
                do_reduce_scatter, do_reduce_scatter_bitwise, do_reduce_scatter_bitwise_in_buffer,
                do_reduce_scatter_comparison, do_reduce_scatter_comparison_in_buffer,
                do_reduce_scatter_in_buffer, do_scatter, do_scatter_in_buffer,
            },
            broadcast_handle::{
                ArrayCollectiveAllToAllHandle, ArrayCollectiveAllToAllIntoBufferHandle,
                ArrayCollectiveAllToAllIntoBufferState, ArrayCollectiveAllToAllState,
                ArrayCollectiveBroadcastHandle, ArrayCollectiveBroadcastIntoBufferHandle,
                ArrayCollectiveBroadcastIntoBufferState, ArrayCollectiveBroadcastState,
                ArrayCollectiveScatterHandle, ArrayCollectiveScatterIntoBufferHandle,
                ArrayCollectiveScatterIntoBufferState, ArrayCollectiveScatterState,
                CollectiveAllToAllIntoBufferManualOpHandle, CollectiveAllToAllManualOpHandle,
                CollectiveBroadcastIntoBufferManualOpHandle, CollectiveBroadcastManualOpHandle,
                CollectiveScatterIntoBufferManualOpHandle, CollectiveScatterManualOpHandle,
            },
            gather_handle::{
                ArrayCollectiveAllGatherHandle, ArrayCollectiveAllGatherIntoBufferHandle,
                ArrayCollectiveAllGatherIntoBufferState, ArrayCollectiveAllGatherState,
                ArrayCollectiveGatherHandle, ArrayCollectiveGatherIntoBufferHandle,
                ArrayCollectiveGatherIntoBufferState, ArrayCollectiveGatherState,
                CollectiveAllGatherIntoBufferManualOpHandle, CollectiveAllGatherManualOpHandle,
                CollectiveGatherIntoBufferManualOpHandle, CollectiveGatherManualOpHandle,
            },
            reduce_handle::{
                ArrayCollectiveAllReduceHandle, ArrayCollectiveAllReduceInPlaceHandle,
                ArrayCollectiveAllReduceIntoBufferHandle, ArrayCollectiveAllReduceIntoBufferState,
                ArrayCollectiveAllReduceState, ArrayCollectiveReduceHandle,
                ArrayCollectiveReduceIntoBufferHandle, ArrayCollectiveReduceIntoBufferState,
                ArrayCollectiveReduceState, CollectiveAllReduceIntoBufferManualOpHandle,
                CollectiveAllReduceManualOpHandle, CollectiveReduceIntoBufferManualOpHandle,
                CollectiveReduceManualOpHandle,
            },
            reduce_scatter_handle::{
                ArrayCollectiveReduceScatterHandle, ArrayCollectiveReduceScatterIntoBufferHandle,
                ArrayCollectiveReduceScatterIntoBufferState, ArrayCollectiveReduceScatterState,
                CollectiveReduceScatterIntoBufferManualOpHandle,
                CollectiveReduceScatterManualOpHandle,
            },
        },
        global_lock_atomic::GlobalLockCollectiveMutLocalData,
        private::LamellarArrayPrivate,
    },
    lamellae::collective::{
        BroadcastInput, ReduceOp, RootOrLamellarBuffer, RootSrcOrLamellarBuffer, ScatterInput,
    },
};
use tracing::debug;

use crate::array::collective::{CollectiveLockKeepalive, HoldsCollectiveLock};

impl<T: Dist> GlobalLockCollectiveMutLocalData<T> {
    // A shared clone of this guard's lock, for a handle that must keep the lock held until it completes.
    // `name` is the collective's method name, reported if the guard is dereferenced while it runs (BE-GLC1).
    fn lock_keepalive(&self, name: &'static str) -> CollectiveLockKeepalive {
        let mem_region = &self.array.array.inner.data.mem_region;
        CollectiveLockKeepalive::new(
            self._lock_guard.clone(),
            mem_region.scheduler.clone(),
            mem_region.counters.clone(),
            self.collective_activity.clone(),
            name,
        )
    }

    // Attaches this guard's lock to a handle returned by the underlying `UnsafeArray` collective.
    fn keep_lock<H: HoldsCollectiveLock>(&self, name: &'static str, mut handle: H) -> H {
        handle.set_lock_keepalive(self.lock_keepalive(name));
        handle
    }
}

impl<T: ElementArithmeticOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.sum_all(0, 1).block();
    ///```
    pub fn sum_all(&self, index: usize, len: usize) -> ArrayCollectiveAllReduceHandle<T> {
        if !self.array.array.collective_support.all_sum {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceState::CollectiveAllReduceManual(
                    CollectiveAllReduceManualOpHandle {
                        future: Box::pin(do_all_reduce(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Sum,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("sum_all")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::sum_all`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("sum_all", unsafe { self.array.array.sum_all(index, len) })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.prod_all(0, 1).block();
    ///```
    pub fn prod_all(&self, index: usize, len: usize) -> ArrayCollectiveAllReduceHandle<T> {
        if !self.array.array.collective_support.all_prod {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceState::CollectiveAllReduceManual(
                    CollectiveAllReduceManualOpHandle {
                        future: Box::pin(do_all_reduce(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Prod,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("prod_all")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::prod_all`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("prod_all", unsafe { self.array.array.prod_all(index, len) })
        }
    }
}

impl<T: ElementComparePartialEqOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.max_all(0, 1).block();
    ///```
    pub fn max_all(&self, index: usize, len: usize) -> ArrayCollectiveAllReduceHandle<T> {
        if !self.array.array.collective_support.all_max {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceState::CollectiveAllReduceManual(
                    CollectiveAllReduceManualOpHandle {
                        future: Box::pin(do_all_reduce_comparison(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Max,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("max_all")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::max_all`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("max_all", unsafe { self.array.array.max_all(index, len) })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.min_all(0, 1).block();
    ///```
    pub fn min_all(&self, index: usize, len: usize) -> ArrayCollectiveAllReduceHandle<T> {
        if !self.array.array.collective_support.all_min {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceState::CollectiveAllReduceManual(
                    CollectiveAllReduceManualOpHandle {
                        future: Box::pin(do_all_reduce_comparison(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Min,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("min_all")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::min_all`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("min_all", unsafe { self.array.array.min_all(index, len) })
        }
    }
}

impl<T: ElementBitWiseOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.bit_and_all(0, 1).block();
    ///```
    pub fn bit_and_all(&self, index: usize, len: usize) -> ArrayCollectiveAllReduceHandle<T> {
        if !self.array.array.collective_support.all_bit_and {
            debug!(target: "collective", " bit and all AM");
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            debug!(target: "collective", " bit and all AM my_ticket: {:?}", my_ticket.number());
            ArrayCollectiveAllReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceState::CollectiveAllReduceManual(
                    CollectiveAllReduceManualOpHandle {
                        future: Box::pin(do_all_reduce_bitwise(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitAnd,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_and_all")),
            }
        } else {
            debug!(target: "collective", " bit and all native");
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_and_all`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_and_all", unsafe {
                self.array.array.bit_and_all(index, len)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.bit_or_all(0, 1).block();
    ///```
    pub fn bit_or_all(&self, index: usize, len: usize) -> ArrayCollectiveAllReduceHandle<T> {
        if !self.array.array.collective_support.all_bit_or {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceState::CollectiveAllReduceManual(
                    CollectiveAllReduceManualOpHandle {
                        future: Box::pin(do_all_reduce_bitwise(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitOr,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_or_all")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_or_all`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_or_all", unsafe {
                self.array.array.bit_or_all(index, len)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.bit_xor_all(0, 1).block();
    ///```
    pub fn bit_xor_all(&self, index: usize, len: usize) -> ArrayCollectiveAllReduceHandle<T> {
        if !self.array.array.collective_support.all_bit_xor {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceState::CollectiveAllReduceManual(
                    CollectiveAllReduceManualOpHandle {
                        future: Box::pin(do_all_reduce_bitwise(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitXor,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_xor_all")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_xor_all`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_xor_all", unsafe {
                self.array.array.bit_xor_all(index, len)
            })
        }
    }
}

impl<T: ElementArithmeticOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.sum_all_into_buffer(0, 1, buf).block();
    ///```
    pub fn sum_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.all_sum {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceIntoBufferState::CollectiveAllReduceIntoBufferManual(
                    CollectiveAllReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_all_reduce_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Sum,
                            buffer,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("sum_all_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::sum_all_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("sum_all_into_buffer", unsafe {
                self.array.array.sum_all_into_buffer(index, len, buffer)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.prod_all_into_buffer(0, 1, buf).block();
    ///```
    pub fn prod_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.all_prod {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceIntoBufferState::CollectiveAllReduceIntoBufferManual(
                    CollectiveAllReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_all_reduce_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Prod,
                            buffer,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("prod_all_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::prod_all_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("prod_all_into_buffer", unsafe {
                self.array.array.prod_all_into_buffer(index, len, buffer)
            })
        }
    }
}

impl<T: ElementComparePartialEqOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.max_all_into_buffer(0, 1, buf).block();
    ///```
    pub fn max_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.all_max {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceIntoBufferState::CollectiveAllReduceIntoBufferManual(
                    CollectiveAllReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_all_reduce_comparison_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Max,
                            buffer,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("max_all_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::max_all_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("max_all_into_buffer", unsafe {
                self.array.array.max_all_into_buffer(index, len, buffer)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.min_all_into_buffer(0, 1, buf).block();
    ///```
    pub fn min_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.all_min {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceIntoBufferState::CollectiveAllReduceIntoBufferManual(
                    CollectiveAllReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_all_reduce_comparison_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Min,
                            buffer,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("min_all_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::min_all_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("min_all_into_buffer", unsafe {
                self.array.array.min_all_into_buffer(index, len, buffer)
            })
        }
    }
}

impl<T: ElementBitWiseOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.bit_and_all_into_buffer(0, 1, buf).block();
    ///```
    pub fn bit_and_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.all_bit_and {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceIntoBufferState::CollectiveAllReduceIntoBufferManual(
                    CollectiveAllReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_all_reduce_bitwise_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitAnd,
                            buffer,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_and_all_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_and_all_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_and_all_into_buffer", unsafe {
                self.array.array.bit_and_all_into_buffer(index, len, buffer)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.bit_or_all_into_buffer(0, 1, buf).block();
    ///```
    pub fn bit_or_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.all_bit_or {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceIntoBufferState::CollectiveAllReduceIntoBufferManual(
                    CollectiveAllReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_all_reduce_bitwise_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitOr,
                            buffer,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_or_all_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_or_all_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_or_all_into_buffer", unsafe {
                self.array.array.bit_or_all_into_buffer(index, len, buffer)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// Panics if the result buffer's length is not `len`: the result has exactly `len` elements.
    /// The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.bit_xor_all_into_buffer(0, 1, buf).block();
    ///```
    pub fn bit_xor_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.all_bit_xor {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllReduceIntoBufferState::CollectiveAllReduceIntoBufferManual(
                    CollectiveAllReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_all_reduce_bitwise_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitXor,
                            buffer,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_xor_all_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_xor_all_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_xor_all_into_buffer", unsafe {
                self.array.array.bit_xor_all_into_buffer(index, len, buffer)
            })
        }
    }
}

impl<T: Dist + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.sum_all_in_place(buf).block();
    ///```
    pub fn sum_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceInPlaceHandle<T, B> {
        // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
        // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::sum_all_in_place`
        // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
        // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
        self.keep_lock("sum_all_in_place", unsafe {
            self.array.array.sum_all_in_place(src_and_dst)
        })
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.max_all_in_place(buf).block();
    ///```
    pub fn max_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceInPlaceHandle<T, B> {
        // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
        // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::max_all_in_place`
        // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
        // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
        self.keep_lock("max_all_in_place", unsafe {
            self.array.array.max_all_in_place(src_and_dst)
        })
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.min_all_in_place(buf).block();
    ///```
    pub fn min_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceInPlaceHandle<T, B> {
        // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
        // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::min_all_in_place`
        // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
        // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
        self.keep_lock("min_all_in_place", unsafe {
            self.array.array.min_all_in_place(src_and_dst)
        })
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.prod_all_in_place(buf).block();
    ///```
    pub fn prod_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceInPlaceHandle<T, B> {
        // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
        // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::prod_all_in_place`
        // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
        // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
        self.keep_lock("prod_all_in_place", unsafe {
            self.array.array.prod_all_in_place(src_and_dst)
        })
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.bit_and_all_in_place(buf).block();
    ///```
    pub fn bit_and_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceInPlaceHandle<T, B> {
        // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
        // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_and_all_in_place`
        // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
        // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
        self.keep_lock("bit_and_all_in_place", unsafe {
            self.array.array.bit_and_all_in_place(src_and_dst)
        })
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.bit_or_all_in_place(buf).block();
    ///```
    pub fn bit_or_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceInPlaceHandle<T, B> {
        // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
        // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_or_all_in_place`
        // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
        // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
        self.keep_lock("bit_or_all_in_place", unsafe {
            self.array.array.bit_or_all_in_place(src_and_dst)
        })
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.bit_xor_all_in_place(buf).block();
    ///```
    pub fn bit_xor_all_in_place<B: AsLamellarBuffer<T>>(
        &self,
        src_and_dst: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllReduceInPlaceHandle<T, B> {
        // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
        // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_xor_all_in_place`
        // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
        // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
        self.keep_lock("bit_xor_all_in_place", unsafe {
            self.array.array.bit_xor_all_in_place(src_and_dst)
        })
    }
}

impl<T: ElementArithmeticOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// guard.sum_at_pe(0, 1, 0).block();
    ///```
    pub fn sum_at_pe(&self, index: usize, len: usize, pe: usize) -> ArrayCollectiveReduceHandle<T> {
        if !self.array.array.collective_support.sum {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceState::CollectiveReduceManual(
                    CollectiveReduceManualOpHandle {
                        future: Box::pin(do_reduce(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            pe,
                            ReduceOp::Sum,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("sum_at_pe")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::sum_at_pe`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("sum_at_pe", unsafe {
                self.array.array.sum_at_pe(index, len, pe)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// guard.prod_at_pe(0, 1, 0).block();
    ///```
    pub fn prod_at_pe(
        &self,
        index: usize,
        len: usize,
        pe: usize,
    ) -> ArrayCollectiveReduceHandle<T> {
        if !self.array.array.collective_support.prod {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceState::CollectiveReduceManual(
                    CollectiveReduceManualOpHandle {
                        future: Box::pin(do_reduce(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            pe,
                            ReduceOp::Prod,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("prod_at_pe")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::prod_at_pe`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("prod_at_pe", unsafe {
                self.array.array.prod_at_pe(index, len, pe)
            })
        }
    }
}

impl<T: ElementComparePartialEqOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// guard.max_at_pe(0, 1, 0).block();
    ///```
    pub fn max_at_pe(&self, index: usize, len: usize, pe: usize) -> ArrayCollectiveReduceHandle<T> {
        if !self.array.array.collective_support.max {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceState::CollectiveReduceManual(
                    CollectiveReduceManualOpHandle {
                        future: Box::pin(do_reduce_comparison(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            pe,
                            ReduceOp::Max,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("max_at_pe")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::max_at_pe`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("max_at_pe", unsafe {
                self.array.array.max_at_pe(index, len, pe)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// guard.min_at_pe(0, 1, 0).block();
    ///```
    pub fn min_at_pe(&self, index: usize, len: usize, pe: usize) -> ArrayCollectiveReduceHandle<T> {
        if !self.array.array.collective_support.min {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceState::CollectiveReduceManual(
                    CollectiveReduceManualOpHandle {
                        future: Box::pin(do_reduce_comparison(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            pe,
                            ReduceOp::Min,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("min_at_pe")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::min_at_pe`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("min_at_pe", unsafe {
                self.array.array.min_at_pe(index, len, pe)
            })
        }
    }
}

impl<T: ElementBitWiseOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// guard.bit_and_at_pe(0, 1, 0).block();
    ///```
    pub fn bit_and_at_pe(
        &self,
        index: usize,
        len: usize,
        pe: usize,
    ) -> ArrayCollectiveReduceHandle<T> {
        if !self.array.array.collective_support.bit_and {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceState::CollectiveReduceManual(
                    CollectiveReduceManualOpHandle {
                        future: Box::pin(do_reduce_bitwise(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            pe,
                            ReduceOp::BitAnd,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_and_at_pe")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_and_at_pe`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_and_at_pe", unsafe {
                self.array.array.bit_and_at_pe(index, len, pe)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// guard.bit_or_at_pe(0, 1, 0).block();
    ///```
    pub fn bit_or_at_pe(
        &self,
        index: usize,
        len: usize,
        pe: usize,
    ) -> ArrayCollectiveReduceHandle<T> {
        if !self.array.array.collective_support.bit_or {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceState::CollectiveReduceManual(
                    CollectiveReduceManualOpHandle {
                        future: Box::pin(do_reduce_bitwise(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            pe,
                            ReduceOp::BitOr,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_or_at_pe")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_or_at_pe`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_or_at_pe", unsafe {
                self.array.array.bit_or_at_pe(index, len, pe)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// guard.bit_xor_at_pe(0, 1, 0).block();
    ///```
    pub fn bit_xor_at_pe(
        &self,
        index: usize,
        len: usize,
        pe: usize,
    ) -> ArrayCollectiveReduceHandle<T> {
        if !self.array.array.collective_support.bit_xor {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceState::CollectiveReduceManual(
                    CollectiveReduceManualOpHandle {
                        future: Box::pin(do_reduce_bitwise(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            pe,
                            ReduceOp::BitXor,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_xor_at_pe")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_xor_at_pe`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_xor_at_pe", unsafe {
                self.array.array.bit_xor_at_pe(index, len, pe)
            })
        }
    }
}

impl<T: ElementArithmeticOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = world.alloc_one_sided_mem_region::<usize>(1);
    /// guard.sum_at_pe_into_buffer(0, 1, RootOrLamellarBuffer::Root(buf.into())).block();
    ///```
    pub fn sum_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.sum {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceIntoBufferState::CollectiveReduceIntoBufferManual(
                    CollectiveReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_reduce_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Sum,
                            target,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("sum_at_pe_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::sum_at_pe_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("sum_at_pe_into_buffer", unsafe {
                self.array.array.sum_at_pe_into_buffer(index, len, target)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = world.alloc_one_sided_mem_region::<usize>(1);
    /// guard.prod_at_pe_into_buffer(0, 1, RootOrLamellarBuffer::Root(buf.into())).block();
    ///```
    pub fn prod_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.prod {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceIntoBufferState::CollectiveReduceIntoBufferManual(
                    CollectiveReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_reduce_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Prod,
                            target,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("prod_at_pe_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::prod_at_pe_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("prod_at_pe_into_buffer", unsafe {
                self.array.array.prod_at_pe_into_buffer(index, len, target)
            })
        }
    }
}

impl<T: ElementComparePartialEqOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = world.alloc_one_sided_mem_region::<usize>(1);
    /// guard.max_at_pe_into_buffer(0, 1, RootOrLamellarBuffer::Root(buf.into())).block();
    ///```
    pub fn max_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.max {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceIntoBufferState::CollectiveReduceIntoBufferManual(
                    CollectiveReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_reduce_comparison_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Max,
                            target,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("max_at_pe_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::max_at_pe_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("max_at_pe_into_buffer", unsafe {
                self.array.array.max_at_pe_into_buffer(index, len, target)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = world.alloc_one_sided_mem_region::<usize>(1);
    /// guard.min_at_pe_into_buffer(0, 1, RootOrLamellarBuffer::Root(buf.into())).block();
    ///```
    pub fn min_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.min {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceIntoBufferState::CollectiveReduceIntoBufferManual(
                    CollectiveReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_reduce_comparison_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Min,
                            target,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("min_at_pe_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::min_at_pe_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("min_at_pe_into_buffer", unsafe {
                self.array.array.min_at_pe_into_buffer(index, len, target)
            })
        }
    }
}

impl<T: ElementBitWiseOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = world.alloc_one_sided_mem_region::<usize>(1);
    /// guard.bit_and_at_pe_into_buffer(0, 1, RootOrLamellarBuffer::Root(buf.into())).block();
    ///```
    pub fn bit_and_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.bit_and {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceIntoBufferState::CollectiveReduceIntoBufferManual(
                    CollectiveReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_reduce_bitwise_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitAnd,
                            target,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_and_at_pe_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_and_at_pe_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_and_at_pe_into_buffer", unsafe {
                self.array
                    .array
                    .bit_and_at_pe_into_buffer(index, len, target)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = world.alloc_one_sided_mem_region::<usize>(1);
    /// guard.bit_or_at_pe_into_buffer(0, 1, RootOrLamellarBuffer::Root(buf.into())).block();
    ///```
    pub fn bit_or_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.bit_or {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceIntoBufferState::CollectiveReduceIntoBufferManual(
                    CollectiveReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_reduce_bitwise_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitOr,
                            target,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_or_at_pe_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_or_at_pe_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_or_at_pe_into_buffer", unsafe {
                self.array
                    .array
                    .bit_or_at_pe_into_buffer(index, len, target)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Panics
    /// On the root PE, panics if the `Root` buffer's length is not `len`: the result has exactly
    /// `len` elements. The check runs before the collective starts, on every backend.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = world.alloc_one_sided_mem_region::<usize>(1);
    /// guard.bit_xor_at_pe_into_buffer(0, 1, RootOrLamellarBuffer::Root(buf.into())).block();
    ///```
    pub fn bit_xor_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.bit_xor {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceIntoBufferState::CollectiveReduceIntoBufferManual(
                    CollectiveReduceIntoBufferManualOpHandle {
                        future: Box::pin(do_reduce_bitwise_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitXor,
                            target,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_xor_at_pe_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_xor_at_pe_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_xor_at_pe_into_buffer", unsafe {
                self.array
                    .array
                    .bit_xor_at_pe_into_buffer(index, len, target)
            })
        }
    }
}

// impl<T: Dist + Default> GlobalLockCollectiveMutLocalData<T> {
//     pub fn sum_at_pe_in_place(&self, pe: usize) -> ArrayCollectiveReduceInPlaceHandle<T> {
//         unsafe {
//             self
//                 .array
//                 .array
//                 .sum_at_pe_in_place(pe)
//         }
//     }
//     pub fn max_at_pe_in_place(&self, pe: usize) -> ArrayCollectiveReduceInPlaceHandle<T> {
//         unsafe {
//             self
//                 .array
//                 .array
//                 .max_at_pe_in_place(pe)
//         }
//     }
//     pub fn min_at_pe_in_place(&self, pe: usize) -> ArrayCollectiveReduceInPlaceHandle<T> {
//         unsafe {
//             self
//                 .array
//                 .array
//                 .min_at_pe_in_place(pe)
//         }
//     }
//     pub fn prod_at_pe_in_place(&self, pe: usize) -> ArrayCollectiveReduceInPlaceHandle<T> {
//         unsafe {
//             self
//                 .array
//                 .array
//                 .prod_at_pe_in_place(pe)
//         }
//     }
//     pub fn bit_and_at_pe_in_place(&self, pe: usize) -> ArrayCollectiveReduceInPlaceHandle<T> {
//         unsafe {
//             self
//                 .array
//                 .array
//                 .bit_and_at_pe_in_place(pe)
//         }
//     }
//     pub fn bit_or_at_pe_in_place(&self, pe: usize) -> ArrayCollectiveReduceInPlaceHandle<T> {
//         unsafe {
//             self
//                 .array
//                 .array
//                 .bit_or_at_pe_in_place(pe)
//         }
//     }
//     pub fn bit_xor_at_pe_in_place(&self, pe: usize) -> ArrayCollectiveReduceInPlaceHandle<T> {
//         unsafe {
//             self
//                 .array
//                 .array
//                 .bit_xor_at_pe_in_place(pe)
//         }
//     }
// }

impl<T: Dist + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.gather_all(0, 1).block();
    ///```
    pub fn gather_all(&self, index: usize, len: usize) -> ArrayCollectiveAllGatherHandle<T> {
        if !self.array.array.collective_support.allgather {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllGatherHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllGatherState::CollectiveAllGatherManual(
                    CollectiveAllGatherManualOpHandle {
                        future: Box::pin(do_all_gather(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("gather_all")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::gather_all`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("gather_all", unsafe {
                self.array.array.gather_all(index, len)
            })
        }
    }

    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.gather_all_into_buffer(0, 1, buf).block();
    ///```
    pub fn gather_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllGatherIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.allgather {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllGatherIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllGatherIntoBufferState::CollectiveAllGatherIntoBufferManual(
                    CollectiveAllGatherIntoBufferManualOpHandle {
                        future: Box::pin(do_all_gather_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            buffer,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("gather_all_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::gather_all_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("gather_all_into_buffer", unsafe {
                self.array.array.gather_all_into_buffer(index, len, buffer)
            })
        }
    }
}

impl<T: Dist + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// guard.gather_at_pe(0, 1, 0).block();
    ///```
    pub fn gather_at_pe(
        &self,
        index: usize,
        len: usize,
        pe: usize,
    ) -> ArrayCollectiveGatherHandle<T> {
        if !self.array.array.collective_support.gather {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveGatherHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveGatherState::CollectiveGatherManual(
                    CollectiveGatherManualOpHandle {
                        future: Box::pin(do_gather(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            pe,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("gather_at_pe")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::gather_at_pe`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("gather_at_pe", unsafe {
                self.array.array.gather_at_pe(index, len, pe)
            })
        }
    }

    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = world.alloc_one_sided_mem_region::<usize>(1);
    /// guard.gather_at_pe_into_buffer(0, 1, RootOrLamellarBuffer::Root(buf.into())).block();
    ///```
    pub fn gather_at_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        target: RootOrLamellarBuffer<T, B>,
    ) -> ArrayCollectiveGatherIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.gather {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveGatherIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveGatherIntoBufferState::CollectiveGatherIntoBufferManual(
                    CollectiveGatherIntoBufferManualOpHandle {
                        future: Box::pin(do_gather_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            target,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("gather_at_pe_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::gather_at_pe_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("gather_at_pe_into_buffer", unsafe {
                self.array
                    .array
                    .gather_at_pe_into_buffer(index, len, target)
            })
        }
    }
}

impl<T: Dist + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.broadcast_all(0, 1).block();
    ///```
    pub fn broadcast_all(&self, index: usize, len: usize) -> ArrayCollectiveAllToAllHandle<T> {
        if !self.array.array.collective_support.alltoall {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllToAllHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllToAllState::CollectiveAllToAllManual(
                    CollectiveAllToAllManualOpHandle {
                        future: Box::pin(do_all_to_all(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("broadcast_all")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::alltoall`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("broadcast_all", unsafe {
                self.array.array.alltoall(index, len)
            })
        }
    }

    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.broadcast_all_into_buffer(0, 1, buf).block();
    ///```
    pub fn broadcast_all_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveAllToAllIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.alltoall {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveAllToAllIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveAllToAllIntoBufferState::CollectiveAllToAllIntoBufferManual(
                    CollectiveAllToAllIntoBufferManualOpHandle {
                        future: Box::pin(do_all_to_all_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            buffer,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("broadcast_all_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::alltoall_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("broadcast_all_into_buffer", unsafe {
                self.array.array.alltoall_into_buffer(index, len, buffer)
            })
        }
    }
}

impl<T: Dist + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.broadcast_from_pe(BroadcastInput::Root(0), 1).block();
    ///```
    pub fn broadcast_from_pe(
        &self,
        src_or_root_pe: BroadcastInput,
        len: usize,
    ) -> ArrayCollectiveBroadcastHandle<T> {
        let alloc = self
            .array
            .array
            .inner
            .data
            .mem_region
            .get_collective_sync_alloc();

        let sync_alloc = alloc.unwrap();
        let my_ticket = self
            .array
            .array
            .inner
            .data
            .mem_region
            .take_collective_ticket();

        match src_or_root_pe {
            BroadcastInput::Root(index) => ArrayCollectiveBroadcastHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveBroadcastState::CollectiveBroadcastManual(
                    CollectiveBroadcastManualOpHandle {
                        future: Box::pin(do_broadcast(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            self.array.array.my_pe(),
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("broadcast_from_pe")),
            },
            BroadcastInput::NotRoot(root) => ArrayCollectiveBroadcastHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveBroadcastState::CollectiveBroadcastManual(
                    CollectiveBroadcastManualOpHandle {
                        future: Box::pin(do_broadcast(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            0,
                            len,
                            root,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("broadcast_from_pe")),
            },
        }
    }

    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// guard.broadcast_from_pe_into_buffer(RootSrcOrLamellarBuffer::<usize, OneSidedMemoryRegion<usize>>::Root(0), 1).block();
    ///```
    pub fn broadcast_from_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        target: RootSrcOrLamellarBuffer<T, B>,
        len: usize,
    ) -> ArrayCollectiveBroadcastIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.broadcast {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveBroadcastIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveBroadcastIntoBufferState::CollectiveBroadcastIntoBufferManual(
                    CollectiveBroadcastIntoBufferManualOpHandle {
                        future: Box::pin(do_broadcast_in_buffer(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            len,
                            target,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("broadcast_from_pe_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::broadcast_from_pe_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("broadcast_from_pe_into_buffer", unsafe {
                self.array.array.broadcast_from_pe_into_buffer(target, len)
            })
        }
    }
}

impl<T: Dist + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// guard.scatter_from_pe(ScatterInput::Root(0), 1).block();
    ///```
    pub fn scatter_from_pe(
        &self,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> ArrayCollectiveScatterHandle<T> {
        if !self.array.array.collective_support.scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();

            match src_or_root_pe {
                ScatterInput::Root(index) => ArrayCollectiveScatterHandle {
                    array: self.array.array.as_lamellar_byte_array(),
                    state: ArrayCollectiveScatterState::CollectiveScatterManual(
                        CollectiveScatterManualOpHandle {
                            future: Box::pin(do_scatter(
                                self.array.clone(),
                                self.array.array.inner.data.mem_region.scheduler.clone(),
                                sync_alloc,
                                my_ticket,
                                index,
                                len,
                                self.array.array.my_pe(),
                            )),
                            scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                            counters: self.array.array.inner.data.mem_region.counters.clone(),
                        },
                    ),
                    spawned: false,
                    lock_keepalive: Some(self.lock_keepalive("scatter_from_pe")),
                },
                ScatterInput::NotRoot(root) => ArrayCollectiveScatterHandle {
                    array: self.array.array.as_lamellar_byte_array(),
                    state: ArrayCollectiveScatterState::CollectiveScatterManual(
                        CollectiveScatterManualOpHandle {
                            future: Box::pin(do_scatter(
                                self.array.clone(),
                                self.array.array.inner.data.mem_region.scheduler.clone(),
                                sync_alloc,
                                my_ticket,
                                0,
                                len,
                                root,
                            )),
                            scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                            counters: self.array.array.inner.data.mem_region.counters.clone(),
                        },
                    ),
                    spawned: false,
                    lock_keepalive: Some(self.lock_keepalive("scatter_from_pe")),
                },
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::scatter_from_pe`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("scatter_from_pe", unsafe {
                self.array.array.scatter_from_pe(src_or_root_pe, len)
            })
        }
    }

    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.scatter_from_pe_into_buffer(buf, ScatterInput::Root(0), 1).block();
    ///```
    pub fn scatter_from_pe_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        buf: LamellarBuffer<T, B>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> ArrayCollectiveScatterIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();

            match src_or_root_pe {
                ScatterInput::Root(index) => ArrayCollectiveScatterIntoBufferHandle {
                    array: self.array.array.as_lamellar_byte_array(),
                    state: ArrayCollectiveScatterIntoBufferState::CollectiveScatterIntoBufferManual(
                        CollectiveScatterIntoBufferManualOpHandle {
                            future: Box::pin(do_scatter_in_buffer(
                                self.array.clone(),
                                self.array.array.inner.data.mem_region.scheduler.clone(),
                                sync_alloc,
                                my_ticket,
                                index,
                                len,
                                self.array.array.my_pe(),
                                buf,
                            )),
                            scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                            counters: self.array.array.inner.data.mem_region.counters.clone(),
                        },
                    ),
                    spawned: false,
                    lock_keepalive: Some(self.lock_keepalive("scatter_from_pe_into_buffer")),
                },
                ScatterInput::NotRoot(root) => ArrayCollectiveScatterIntoBufferHandle {
                    array: self.array.array.as_lamellar_byte_array(),
                    state: ArrayCollectiveScatterIntoBufferState::CollectiveScatterIntoBufferManual(
                        CollectiveScatterIntoBufferManualOpHandle {
                            future: Box::pin(do_scatter_in_buffer(
                                self.array.clone(),
                                self.array.array.inner.data.mem_region.scheduler.clone(),
                                sync_alloc,
                                my_ticket,
                                0,
                                len,
                                root,
                                buf,
                            )),
                            scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                            counters: self.array.array.inner.data.mem_region.counters.clone(),
                        },
                    ),
                    spawned: false,
                    lock_keepalive: Some(self.lock_keepalive("scatter_from_pe_into_buffer")),
                },
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::scatter_from_pe_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("scatter_from_pe_into_buffer", unsafe {
                self.array
                    .array
                    .scatter_from_pe_into_buffer(buf, src_or_root_pe, len)
            })
        }
    }
}

impl<T: ElementArithmeticOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.sum_scatter(0, 1).block();
    ///```
    pub fn sum_scatter(&self, index: usize, len: usize) -> ArrayCollectiveReduceScatterHandle<T> {
        if !self.array.array.collective_support.sum_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterState::CollectiveReduceScatterManual(
                    CollectiveReduceScatterManualOpHandle {
                        future: Box::pin(do_reduce_scatter(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Sum,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("sum_scatter")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::sum_scatter`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("sum_scatter", unsafe {
                self.array.array.sum_scatter(index, len)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.prod_scatter(0, 1).block();
    ///```
    pub fn prod_scatter(&self, index: usize, len: usize) -> ArrayCollectiveReduceScatterHandle<T> {
        if !self.array.array.collective_support.prod_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterState::CollectiveReduceScatterManual(
                    CollectiveReduceScatterManualOpHandle {
                        future: Box::pin(do_reduce_scatter(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Prod,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("prod_scatter")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::prod_scatter`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("prod_scatter", unsafe {
                self.array.array.prod_scatter(index, len)
            })
        }
    }
}

impl<T: ElementComparePartialEqOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.max_scatter(0, 1).block();
    ///```
    pub fn max_scatter(&self, index: usize, len: usize) -> ArrayCollectiveReduceScatterHandle<T> {
        if !self.array.array.collective_support.max_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterState::CollectiveReduceScatterManual(
                    CollectiveReduceScatterManualOpHandle {
                        future: Box::pin(do_reduce_scatter_comparison(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Max,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("max_scatter")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::max_scatter`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("max_scatter", unsafe {
                self.array.array.max_scatter(index, len)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.min_scatter(0, 1).block();
    ///```
    pub fn min_scatter(&self, index: usize, len: usize) -> ArrayCollectiveReduceScatterHandle<T> {
        if !self.array.array.collective_support.min_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterState::CollectiveReduceScatterManual(
                    CollectiveReduceScatterManualOpHandle {
                        future: Box::pin(do_reduce_scatter_comparison(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::Min,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("min_scatter")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::min_scatter`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("min_scatter", unsafe {
                self.array.array.min_scatter(index, len)
            })
        }
    }
}

impl<T: ElementBitWiseOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.bit_and_scatter(0, 1).block();
    ///```
    pub fn bit_and_scatter(
        &self,
        index: usize,
        len: usize,
    ) -> ArrayCollectiveReduceScatterHandle<T> {
        if !self.array.array.collective_support.bit_and_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterState::CollectiveReduceScatterManual(
                    CollectiveReduceScatterManualOpHandle {
                        future: Box::pin(do_reduce_scatter_bitwise(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitAnd,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_and_scatter")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_and_scatter`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_and_scatter", unsafe {
                self.array.array.bit_and_scatter(index, len)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.bit_or_scatter(0, 1).block();
    ///```
    pub fn bit_or_scatter(
        &self,
        index: usize,
        len: usize,
    ) -> ArrayCollectiveReduceScatterHandle<T> {
        if !self.array.array.collective_support.bit_or_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterState::CollectiveReduceScatterManual(
                    CollectiveReduceScatterManualOpHandle {
                        future: Box::pin(do_reduce_scatter_bitwise(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitOr,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_or_scatter")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_or_scatter`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_or_scatter", unsafe {
                self.array.array.bit_or_scatter(index, len)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let _result = guard.bit_xor_scatter(0, 1).block();
    ///```
    pub fn bit_xor_scatter(
        &self,
        index: usize,
        len: usize,
    ) -> ArrayCollectiveReduceScatterHandle<T> {
        if !self.array.array.collective_support.bit_xor_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterState::CollectiveReduceScatterManual(
                    CollectiveReduceScatterManualOpHandle {
                        future: Box::pin(do_reduce_scatter_bitwise(
                            self.array.clone(),
                            self.array.array.inner.data.mem_region.scheduler.clone(),
                            sync_alloc,
                            my_ticket,
                            index,
                            len,
                            ReduceOp::BitXor,
                        )),
                        scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                        counters: self.array.array.inner.data.mem_region.counters.clone(),
                    },
                ),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_xor_scatter")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_xor_scatter`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_xor_scatter", unsafe {
                self.array.array.bit_xor_scatter(index, len)
            })
        }
    }
}

impl<T: ElementArithmeticOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.sum_scatter_into_buffer(0, 1, buf).block();
    ///```
    pub fn sum_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceScatterIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.sum_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterIntoBufferState::CollectiveReduceScatterIntoBufferManual(CollectiveReduceScatterIntoBufferManualOpHandle {
                    future: Box::pin(do_reduce_scatter_in_buffer(self.array.clone(), self.array.array.inner.data.mem_region.scheduler.clone(), sync_alloc, my_ticket, index, len, ReduceOp::Sum, buffer)),
                    scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                    counters: self.array.array.inner.data.mem_region.counters.clone(),
                }),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("sum_scatter_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::sum_scatter_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("sum_scatter_into_buffer", unsafe {
                self.array.array.sum_scatter_into_buffer(index, len, buffer)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.prod_scatter_into_buffer(0, 1, buf).block();
    ///```
    pub fn prod_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceScatterIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.prod_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterIntoBufferState::CollectiveReduceScatterIntoBufferManual(CollectiveReduceScatterIntoBufferManualOpHandle {
                    future: Box::pin(do_reduce_scatter_in_buffer(self.array.clone(), self.array.array.inner.data.mem_region.scheduler.clone(), sync_alloc, my_ticket, index, len, ReduceOp::Prod, buffer)),
                    scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                    counters: self.array.array.inner.data.mem_region.counters.clone(),
                }),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("prod_scatter_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::prod_scatter_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("prod_scatter_into_buffer", unsafe {
                self.array
                    .array
                    .prod_scatter_into_buffer(index, len, buffer)
            })
        }
    }
}

impl<T: ElementComparePartialEqOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.max_scatter_into_buffer(0, 1, buf).block();
    ///```
    pub fn max_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceScatterIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.max_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterIntoBufferState::CollectiveReduceScatterIntoBufferManual(CollectiveReduceScatterIntoBufferManualOpHandle {
                    future: Box::pin(do_reduce_scatter_comparison_in_buffer(self.array.clone(), self.array.array.inner.data.mem_region.scheduler.clone(), sync_alloc, my_ticket, index, len, ReduceOp::Max, buffer)),
                    scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                    counters: self.array.array.inner.data.mem_region.counters.clone(),
                }),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("max_scatter_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::max_scatter_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("max_scatter_into_buffer", unsafe {
                self.array.array.max_scatter_into_buffer(index, len, buffer)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.min_scatter_into_buffer(0, 1, buf).block();
    ///```
    pub fn min_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceScatterIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.min_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterIntoBufferState::CollectiveReduceScatterIntoBufferManual(CollectiveReduceScatterIntoBufferManualOpHandle {
                    future: Box::pin(do_reduce_scatter_comparison_in_buffer(self.array.clone(), self.array.array.inner.data.mem_region.scheduler.clone(), sync_alloc, my_ticket, index, len, ReduceOp::Min, buffer)),
                    scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                    counters: self.array.array.inner.data.mem_region.counters.clone(),
                }),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("min_scatter_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::min_scatter_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("min_scatter_into_buffer", unsafe {
                self.array.array.min_scatter_into_buffer(index, len, buffer)
            })
        }
    }
}

impl<T: ElementBitWiseOps + Default> GlobalLockCollectiveMutLocalData<T> {
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.bit_and_scatter_into_buffer(0, 1, buf).block();
    ///```
    pub fn bit_and_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceScatterIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.bit_and_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterIntoBufferState::CollectiveReduceScatterIntoBufferManual(CollectiveReduceScatterIntoBufferManualOpHandle {
                    future: Box::pin(do_reduce_scatter_bitwise_in_buffer(self.array.clone(), self.array.array.inner.data.mem_region.scheduler.clone(), sync_alloc, my_ticket, index, len, ReduceOp::BitAnd, buffer)),
                    scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                    counters: self.array.array.inner.data.mem_region.counters.clone(),
                }),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_and_scatter_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_and_scatter_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_and_scatter_into_buffer", unsafe {
                self.array
                    .array
                    .bit_and_scatter_into_buffer(index, len, buffer)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.bit_or_scatter_into_buffer(0, 1, buf).block();
    ///```
    pub fn bit_or_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceScatterIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.bit_or_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterIntoBufferState::CollectiveReduceScatterIntoBufferManual(CollectiveReduceScatterIntoBufferManualOpHandle {
                    future: Box::pin(do_reduce_scatter_bitwise_in_buffer(self.array.clone(), self.array.array.inner.data.mem_region.scheduler.clone(), sync_alloc, my_ticket, index, len, ReduceOp::BitOr, buffer)),
                    scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                    counters: self.array.array.inner.data.mem_region.counters.clone(),
                }),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_or_scatter_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_or_scatter_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_or_scatter_into_buffer", unsafe {
                self.array
                    .array
                    .bit_or_scatter_into_buffer(index, len, buffer)
            })
        }
    }
    /// # Lock
    /// The collective write lock stays held until the returned handle completes (or is dropped without
    /// being run), even if this guard is dropped first.
    ///
    /// # Examples
    ///```no_run
    /// use lamellar::array::prelude::*;
    /// use lamellar::memregion::prelude::*;
    /// let world = LamellarWorldBuilder::new().build();
    /// let array: GlobalLockArray<usize> = GlobalLockArray::new(&world, world.num_pes(), Distribution::Block).block();
    /// let guard = array.collective_write_local_data().block();
    /// let buf = LamellarBuffer::from_vec(&world, vec![0usize; 1]);
    /// guard.bit_xor_scatter_into_buffer(0, 1, buf).block();
    ///```
    pub fn bit_xor_scatter_into_buffer<B: AsLamellarBuffer<T>>(
        &self,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> ArrayCollectiveReduceScatterIntoBufferHandle<T, B> {
        if !self.array.array.collective_support.bit_xor_scatter {
            let alloc = self
                .array
                .array
                .inner
                .data
                .mem_region
                .get_collective_sync_alloc();

            let sync_alloc = alloc.unwrap();
            let my_ticket = self
                .array
                .array
                .inner
                .data
                .mem_region
                .take_collective_ticket();
            ArrayCollectiveReduceScatterIntoBufferHandle {
                array: self.array.array.as_lamellar_byte_array(),
                state: ArrayCollectiveReduceScatterIntoBufferState::CollectiveReduceScatterIntoBufferManual(CollectiveReduceScatterIntoBufferManualOpHandle {
                    future: Box::pin(do_reduce_scatter_bitwise_in_buffer(self.array.clone(), self.array.array.inner.data.mem_region.scheduler.clone(), sync_alloc, my_ticket, index, len, ReduceOp::BitXor, buffer)),
                    scheduler: self.array.array.inner.data.mem_region.scheduler.clone(),
                    counters: self.array.array.inner.data.mem_region.counters.clone(),
                }),
                spawned: false,
                lock_keepalive: Some(self.lock_keepalive("bit_xor_scatter_into_buffer")),
            }
        } else {
            // SAFETY: every PE holds the array's collective write lock through this guard, and `keep_lock` ties it to the
            // returned handle, so no other array access overlaps the collective (the exclusion `UnsafeArray::bit_xor_scatter_into_buffer`
            // leaves to its caller); index/length/buffer sizes are bounds-checked inside the collective path. NOT fully
            // justified: the guard's own `DerefMut` can reach the local elements while the handle is pending (BE-GLC1).
            self.keep_lock("bit_xor_scatter_into_buffer", unsafe {
                self.array
                    .array
                    .bit_xor_scatter_into_buffer(index, len, buffer)
            })
        }
    }
}
