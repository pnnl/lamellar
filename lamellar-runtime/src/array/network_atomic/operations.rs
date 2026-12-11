#![deny(unsafe_op_in_unsafe_fn)]
use crate::array::network_atomic::*;
use crate::array::operations::handle::{
    ArrayFetchOpHandle, ArrayResultOpHandle, FetchOpState, OpState, ResultOpState,
};
use crate::array::operations::read_only::LocalReadOnlyOps;
use crate::array::private::LamellarArrayPrivate;
// use crate::array::Network_atomic::rdma::atomic_store;
// use crate::array::operations::handle::{ArrayFetchOpHandle, BatchOpState, FetchOpState};
use crate::array::*;
use crate::lamellae::AtomicOp;
// use std::collections::VecDeque;

impl<T: ElementOps + 'static> ReadOnlyOps<T> for NetworkAtomicArray<T> {
    fn load<'a>(&self, index: usize) -> ArrayFetchOpHandle<T> {
        if !self.op_support.load {
            let dummy_val = self.inner_array().dummy_val();
            return self
                .array
                .initiate_batch_fetch_op_2(
                    dummy_val,
                    index,
                    ArrayOpCmd::Load,
                    self.as_lamellar_byte_array(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_fetch_op(
                self.array.world_pe(pe),
                offset,
                // SAFETY: `T: Dist` is plain data for which the all-zero bit pattern is valid.
                AtomicOp::Read(unsafe { Box::pin(std::mem::zeroed()) }),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_load(&self, index: usize) -> T {
        if !self.op_support.load {
            let dummy_val = self.inner_array().dummy_val();
            return self
                .array
                .initiate_batch_fetch_op_2(
                    dummy_val,
                    index,
                    ArrayOpCmd::Load,
                    self.as_lamellar_byte_array(),
                )
                .block()[0];
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_fetch_op_blocking(
                self.array.world_pe(pe),
                offset,
                // SAFETY: `T: Dist` is plain data for which the all-zero bit pattern is valid.
                AtomicOp::Read(unsafe { Box::pin(std::mem::zeroed()) }),
            )
        } else {
            panic!("invalid index");
        }
    }
}

//TODO can we add
impl<T: ElementOps + 'static> AccessOps<T> for NetworkAtomicArray<T> {
    fn store<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if !self.op_support.store {
            return self.array.initiate_op(
                val,
                index,
                ArrayOpCmd::Store,
                self.as_lamellar_byte_array(),
            );
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Write(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_store(&self, index: usize, val: T) {
        if !self.op_support.store {
            self.array
                .initiate_op(val, index, ArrayOpCmd::Store, self.as_lamellar_byte_array())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Write(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn store_unmanaged(&self, index: usize, val: T) {
        if !self.op_support.store {
            drop(
                self.array
                    .initiate_op(val, index, ArrayOpCmd::Store, self.as_lamellar_byte_array())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_unmanaged(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Write(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn swap<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if !self.op_support.swap {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::Swap,
                    self.as_lamellar_byte_array(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_fetch_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Write(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }
    fn blocking_swap(&self, index: usize, val: T) -> T {
        if !self.op_support.swap {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::Swap,
                    self.as_lamellar_byte_array(),
                )
                .block()[0];
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_fetch_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Write(Box::pin(val)),
            )
        } else {
            panic!("invalid index");
        }
    }
}

impl<T: ElementArithmeticOps + 'static> ArithmeticOps<T> for NetworkAtomicArray<T> {
    fn add<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if !self.op_support.add {
            return self.array.initiate_op(
                val,
                index,
                ArrayOpCmd::Add,
                self.as_lamellar_byte_array(),
            );
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Sum(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn add_unmanaged(&self, index: usize, val: T) {
        if !self.op_support.add {
            drop(
                self.array
                    .initiate_op(val, index, ArrayOpCmd::Add, self.as_lamellar_byte_array())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_unmanaged(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Sum(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn sub<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if !self.op_support.add {
            return self.array.initiate_op(
                val,
                index,
                ArrayOpCmd::Sub,
                self.as_lamellar_byte_array(),
            );
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Sub(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn sub_unmanaged(&self, index: usize, val: T) {
        if !self.op_support.add {
            drop(
                self.array
                    .initiate_op(val, index, ArrayOpCmd::Sub, self.as_lamellar_byte_array())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_unmanaged(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Sub(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_sub(&self, index: usize, val: T) {
        if !self.op_support.add {
            self.array
                .initiate_op(val, index, ArrayOpCmd::Sub, self.as_lamellar_byte_array())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Sub(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }
    fn blocking_add(&self, index: usize, val: T) {
        if !self.op_support.add {
            self.array
                .initiate_op(val, index, ArrayOpCmd::Add, self.as_lamellar_byte_array())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Sum(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn mul_unmanaged(&self, index: usize, val: T) {
        if !self.op_support.prod {
            drop(
                self.array
                    .initiate_op(val, index, ArrayOpCmd::Mul, self.as_lamellar_byte_array())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_unmanaged(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Prod(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn fetch_add<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if !self.op_support.fetch_add {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchAdd,
                    self.as_lamellar_byte_array(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_fetch_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchSum(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }
    fn mul<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if !self.op_support.prod {
            return self.array.initiate_op(
                val,
                index,
                ArrayOpCmd::Mul,
                self.as_lamellar_byte_array(),
            );
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Prod(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_mul(&self, index: usize, val: T) {
        if !self.op_support.prod {
            self.array
                .initiate_op(val, index, ArrayOpCmd::Mul, self.as_lamellar_byte_array())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Prod(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn fetch_mul<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if !self.op_support.fetch_prod {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchMul,
                    self.as_lamellar_byte_array(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_fetch_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchProd(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_fetch_mul(&self, index: usize, val: T) -> T {
        if !self.op_support.fetch_prod {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchMul,
                    self.as_lamellar_byte_array(),
                )
                .block()[0];
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_fetch_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchProd(Box::pin(val)),
            )
        } else {
            panic!("invalid index");
        }
    }
    fn fetch_sub<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if !self.op_support.fetch_add {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchSub,
                    self.as_lamellar_byte_array(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_fetch_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchSub(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }
}

impl<T: ElementBitWiseOps + 'static> BitWiseOps<T> for NetworkAtomicArray<T> {
    fn bit_and<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if !self.op_support.bit_and {
            return self.array.initiate_op(
                val,
                index,
                ArrayOpCmd::And,
                self.as_lamellar_byte_array(),
            );
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::BitAnd(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_bit_and(&self, index: usize, val: T) {
        if !self.op_support.bit_and {
            self.array
                .initiate_op(val, index, ArrayOpCmd::And, self.as_lamellar_byte_array())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::BitAnd(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn bit_and_unmanaged(&self, index: usize, val: T) {
        if !self.op_support.bit_and {
            drop(
                self.array
                    .initiate_op(val, index, ArrayOpCmd::And, self.as_lamellar_byte_array())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_unmanaged(
                self.array.world_pe(pe),
                offset,
                AtomicOp::BitAnd(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_fetch_bit_and(&self, index: usize, val: T) -> T {
        if !self.op_support.fetch_bit_and {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchAnd,
                    self.as_lamellar_byte_array(),
                )
                .block()[0];
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_fetch_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchBitAnd(Box::pin(val)),
            )
        } else {
            panic!("invalid index");
        }
    }

    fn fetch_bit_and<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if !self.op_support.fetch_bit_and {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchAnd,
                    self.as_lamellar_byte_array(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_fetch_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchBitAnd(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn bit_or<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if !self.op_support.bit_or {
            return self.array.initiate_op(
                val,
                index,
                ArrayOpCmd::Or,
                self.as_lamellar_byte_array(),
            );
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::BitOr(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_bit_or(&self, index: usize, val: T) {
        if !self.op_support.bit_or {
            self.array
                .initiate_op(val, index, ArrayOpCmd::Or, self.as_lamellar_byte_array())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::BitOr(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn bit_or_unmanaged(&self, index: usize, val: T) {
        if !self.op_support.bit_or {
            drop(
                self.array
                    .initiate_op(val, index, ArrayOpCmd::Or, self.as_lamellar_byte_array())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_unmanaged(
                self.array.world_pe(pe),
                offset,
                AtomicOp::BitOr(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_fetch_bit_or(&self, index: usize, val: T) -> T {
        if !self.op_support.fetch_bit_or {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchOr,
                    self.as_lamellar_byte_array(),
                )
                .block()[0];
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_fetch_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchBitOr(Box::pin(val)),
            )
        } else {
            panic!("invalid index");
        }
    }

    fn fetch_bit_or<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if !self.op_support.fetch_bit_or {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchOr,
                    self.as_lamellar_byte_array(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_fetch_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchBitOr(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn bit_xor<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if !self.op_support.bit_xor {
            return self.array.initiate_op(
                val,
                index,
                ArrayOpCmd::Xor,
                self.as_lamellar_byte_array(),
            );
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::BitXor(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_bit_xor(&self, index: usize, val: T) {
        if !self.op_support.bit_xor {
            self.array
                .initiate_op(val, index, ArrayOpCmd::Xor, self.as_lamellar_byte_array())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::BitXor(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn bit_xor_unmanaged(&self, index: usize, val: T) {
        if !self.op_support.bit_xor {
            drop(
                self.array
                    .initiate_op(val, index, ArrayOpCmd::Xor, self.as_lamellar_byte_array())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_unmanaged(
                self.array.world_pe(pe),
                offset,
                AtomicOp::BitXor(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn fetch_bit_xor<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if !self.op_support.fetch_bit_xor {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchXor,
                    self.as_lamellar_byte_array(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_fetch_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchBitXor(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_fetch_bit_xor(&self, index: usize, val: T) -> T {
        if !self.op_support.fetch_bit_xor {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchXor,
                    self.as_lamellar_byte_array(),
                )
                .block()[0];
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_fetch_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchBitXor(Box::pin(val)),
            )
        } else {
            panic!("invalid index");
        }
    }
}

impl<T: ElementMinMaxOps + 'static> MinMaxOps<T> for NetworkAtomicArray<T> {
    fn min<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if !self.op_support.min {
            return self.array.initiate_op(
                val,
                index,
                ArrayOpCmd::Min,
                self.as_lamellar_byte_array(),
            );
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Min(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_min(&self, index: usize, val: T) {
        if !self.op_support.min {
            self.array
                .initiate_op(val, index, ArrayOpCmd::Min, self.as_lamellar_byte_array())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Min(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn min_unmanaged(&self, index: usize, val: T) {
        if !self.op_support.min {
            drop(
                self.array
                    .initiate_op(val, index, ArrayOpCmd::Min, self.as_lamellar_byte_array())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_unmanaged(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Min(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn fetch_min<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if !self.op_support.fetch_min {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchMin,
                    self.as_lamellar_byte_array(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_fetch_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchMin(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_fetch_min(&self, index: usize, val: T) -> T {
        if !self.op_support.fetch_min {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchMin,
                    self.as_lamellar_byte_array(),
                )
                .block()[0];
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_fetch_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchMin(Box::pin(val)),
            )
        } else {
            panic!("invalid index");
        }
    }

    fn max<'a>(&self, index: usize, val: T) -> ArrayOpHandle<T> {
        if !self.op_support.max {
            return self.array.initiate_op(
                val,
                index,
                ArrayOpCmd::Max,
                self.as_lamellar_byte_array(),
            );
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Max(Box::pin(val)),
            );
            ArrayOpHandle {
                array: self.clone().into(),
                state: OpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_max(&self, index: usize, val: T) {
        if !self.op_support.max {
            self.array
                .initiate_op(val, index, ArrayOpCmd::Max, self.as_lamellar_byte_array())
                .block();
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Max(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn max_unmanaged(&self, index: usize, val: T) {
        if !self.op_support.max {
            drop(
                self.array
                    .initiate_op(val, index, ArrayOpCmd::Max, self.as_lamellar_byte_array())
                    .spawn(),
            );
            return;
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_op_unmanaged(
                self.array.world_pe(pe),
                offset,
                AtomicOp::Max(Box::pin(val)),
            );
        } else {
            panic!("invalid index");
        }
    }

    fn fetch_max<'a>(&self, index: usize, val: T) -> ArrayFetchOpHandle<T> {
        if !self.op_support.fetch_max {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchMax,
                    self.as_lamellar_byte_array(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_fetch_op(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchMax(Box::pin(val)),
            );
            ArrayFetchOpHandle {
                array: self.clone().into(),
                state: FetchOpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_fetch_max(&self, index: usize, val: T) -> T {
        if !self.op_support.fetch_max {
            return self
                .array
                .initiate_batch_fetch_op_2(
                    val,
                    index,
                    ArrayOpCmd::FetchMax,
                    self.as_lamellar_byte_array(),
                )
                .block()[0];
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_fetch_op_blocking(
                self.array.world_pe(pe),
                offset,
                AtomicOp::FetchMax(Box::pin(val)),
            )
        } else {
            panic!("invalid index");
        }
    }
}

impl<T: ElementShiftOps + 'static> ShiftOps<T> for NetworkAtomicArray<T> {}

impl<T: ElementCompareEqOps + 'static> CompareExchangeOps<T> for NetworkAtomicArray<T> {
    fn compare_exchange<'a>(&self, index: usize, current: T, new: T) -> ArrayResultOpHandle<T> {
        if !self.op_support.cas {
            return self
                .inner_array()
                .initiate_batch_result_op_2(
                    new,
                    index,
                    ArrayOpCmd::CompareExchange(current),
                    self.as_lamellar_byte_array(),
                )
                .into();
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            let handle = self.array.mem_region.atomic_compare_exchange(
                self.array.world_pe(pe),
                offset,
                current,
                new,
            );
            ArrayResultOpHandle {
                array: self.clone().into(),
                state: ResultOpState::Network(handle),
            }
        } else {
            panic!("invalid index");
        }
    }

    fn blocking_compare_exchange(&self, index: usize, current: T, new: T) -> Result<T, T> {
        if !self.op_support.cas {
            return self
                .inner_array()
                .initiate_batch_result_op_2(
                    new,
                    index,
                    ArrayOpCmd::CompareExchange(current),
                    self.as_lamellar_byte_array(),
                )
                .block()[0];
        }
        if let Some((pe, offset)) = self.array.pe_and_rdma_offset_for_global_index(index) {
            self.array.mem_region.atomic_compare_exchange_blocking(
                self.array.world_pe(pe),
                offset,
                current,
                new,
            )
        } else {
            panic!("invalid index");
        }
    }
}

impl<T: ElementComparePartialEqOps + 'static> CompareExchangeEpsilonOps<T>
    for NetworkAtomicArray<T>
{
}

/// # Safety
///
/// For every method, `val`, `res`, `current` and `eps` must each point to a valid, properly
/// aligned value of the matching atomic's integer type (reinterpreted as `T`); `res` must
/// also be valid for writes. The `nic_*` methods additionally require `i` to be a valid local
/// element index of `data`.
trait NetworkAtomicOps<T: Dist, A> {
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
    /// The same operations as the `local_*` family, but performed as blocking NIC atomics (loopback to our own PE)
    /// so they stay coherent with remote NIC atomics on device-only backends.
    unsafe fn nic_local(
        data: &__NetworkAtomicLocalData<T>,
        i: usize,
        kind: LocalOpKind,
        val: *const T,
        res: *mut T,
    );
    unsafe fn nic_compare_exchange(
        data: &__NetworkAtomicLocalData<T>,
        i: usize,
        val: *const T,
        res: *mut T,
        current: *const T,
    ) -> bool;
    unsafe fn nic_compare_exchange_epsilon(
        data: &__NetworkAtomicLocalData<T>,
        i: usize,
        val: *const T,
        res: *mut T,
        current: *const T,
        eps: *const T,
    ) -> bool;
}

/// Which local operation a leaf call performs (used to select the NIC implementation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalOpKind {
    Load,
    Store,
    Swap,
    FetchAdd,
    FetchSub,
    FetchMul,
    FetchDiv,
    FetchRem,
    FetchBitAnd,
    FetchBitOr,
    FetchBitXor,
    FetchShl,
    FetchShr,
    FetchMin,
    FetchMax,
}

/// How a `NetworkAtomicArray` operation executes on a backend whose atomics are in the device domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpSupport {
    /// The NIC has an atomic for this operation and element type.
    Native,
    /// No NIC atomic, but the operation is built from the NIC's compare-and-swap in a retry loop.
    EmulatedViaCas,
    /// Neither: the operation cannot be performed coherently on this backend.
    Unsupported,
}

impl LocalOpKind {
    /// The op a command executes as, or `None` for commands that are not atomic read-modify-write operations.
    pub(crate) fn from_cmd<T: AmDist>(cmd: &ArrayOpCmd<T>) -> Option<LocalOpKind> {
        Some(match cmd {
            ArrayOpCmd::Add | ArrayOpCmd::FetchAdd => LocalOpKind::FetchAdd,
            ArrayOpCmd::Sub | ArrayOpCmd::FetchSub => LocalOpKind::FetchSub,
            ArrayOpCmd::Mul | ArrayOpCmd::FetchMul => LocalOpKind::FetchMul,
            ArrayOpCmd::Div | ArrayOpCmd::FetchDiv => LocalOpKind::FetchDiv,
            ArrayOpCmd::Rem | ArrayOpCmd::FetchRem => LocalOpKind::FetchRem,
            ArrayOpCmd::And | ArrayOpCmd::FetchAnd => LocalOpKind::FetchBitAnd,
            ArrayOpCmd::Or | ArrayOpCmd::FetchOr => LocalOpKind::FetchBitOr,
            ArrayOpCmd::Xor | ArrayOpCmd::FetchXor => LocalOpKind::FetchBitXor,
            ArrayOpCmd::Shl | ArrayOpCmd::FetchShl => LocalOpKind::FetchShl,
            ArrayOpCmd::Shr | ArrayOpCmd::FetchShr => LocalOpKind::FetchShr,
            ArrayOpCmd::Min | ArrayOpCmd::FetchMin => LocalOpKind::FetchMin,
            ArrayOpCmd::Max | ArrayOpCmd::FetchMax => LocalOpKind::FetchMax,
            ArrayOpCmd::Store => LocalOpKind::Store,
            ArrayOpCmd::Load => LocalOpKind::Load,
            ArrayOpCmd::Swap => LocalOpKind::Swap,
            ArrayOpCmd::Put
            | ArrayOpCmd::Get
            | ArrayOpCmd::CompareExchange(_)
            | ArrayOpCmd::CompareExchangeEps(_, _) => return None,
        })
    }

    /// Whether the backend described by `sup` has a NIC atomic for this operation, can emulate it with a NIC
    /// compare-and-swap, or neither. Only meaningful when the backend's atomic domain is not CPU-coherent.
    pub(crate) fn support(self, sup: &UnsafeAtomicOpSupport) -> OpSupport {
        let native = match self {
            LocalOpKind::Load => sup.load,
            LocalOpKind::Store => sup.store,
            LocalOpKind::Swap => sup.swap,
            LocalOpKind::FetchAdd | LocalOpKind::FetchSub => sup.fetch_add,
            LocalOpKind::FetchMul => sup.fetch_prod,
            LocalOpKind::FetchBitAnd => sup.fetch_bit_and,
            LocalOpKind::FetchBitOr => sup.fetch_bit_or,
            LocalOpKind::FetchBitXor => sup.fetch_bit_xor,
            LocalOpKind::FetchMin => sup.fetch_min,
            LocalOpKind::FetchMax => sup.fetch_max,
            LocalOpKind::FetchDiv
            | LocalOpKind::FetchRem
            | LocalOpKind::FetchShl
            | LocalOpKind::FetchShr => false,
        };
        if native {
            OpSupport::Native
        } else if sup.cas {
            OpSupport::EmulatedViaCas
        } else {
            OpSupport::Unsupported
        }
    }
}

impl LocalOpKind {
    pub(crate) fn from_name(name: &str) -> LocalOpKind {
        match name {
            "load" => LocalOpKind::Load,
            "store" => LocalOpKind::Store,
            "swap" => LocalOpKind::Swap,
            "fetch_add" => LocalOpKind::FetchAdd,
            "fetch_sub" => LocalOpKind::FetchSub,
            "fetch_mul" => LocalOpKind::FetchMul,
            "fetch_div" => LocalOpKind::FetchDiv,
            "fetch_rem" => LocalOpKind::FetchRem,
            "fetch_bit_and" => LocalOpKind::FetchBitAnd,
            "fetch_bit_or" => LocalOpKind::FetchBitOr,
            "fetch_bit_xor" => LocalOpKind::FetchBitXor,
            "fetch_shl" => LocalOpKind::FetchShl,
            "fetch_shr" => LocalOpKind::FetchShr,
            "fetch_min" => LocalOpKind::FetchMin,
            "fetch_max" => LocalOpKind::FetchMax,
            _ => panic!("unknown local op {name}"),
        }
    }
}

/// Called on the issuing PE before an operation on a `NetworkAtomicArray` is sent anywhere. On a backend whose atomics are
/// in the device domain, an operation with neither a NIC atomic nor a compare-and-swap emulation cannot be done
/// coherently, so it panics here, at the call, instead of on the owner PE inside an active message.
pub(crate) fn check_network_atomic_cmd<T: Dist + AmDist + 'static>(
    array: &UnsafeArray<T>,
    cmd: &ArrayOpCmd<T>,
) {
    use crate::lamellae::CommInfo;
    let comm = array.inner.data.team.lamellae.comm();
    if comm.atomic_domain().is_cpu_coherent() {
        return;
    }
    let sup = NetworkAtomicArray::<T>::detect_op_support(array);
    let supported = match cmd {
        ArrayOpCmd::CompareExchange(_) | ArrayOpCmd::CompareExchangeEps(_, _) => sup.cas,
        other => match LocalOpKind::from_cmd(other) {
            Some(kind) => kind.support(&sup) != OpSupport::Unsupported,
            None => true,
        },
    };
    if !supported {
        let name = match cmd {
            ArrayOpCmd::CompareExchange(_) => "compare_exchange".to_string(),
            ArrayOpCmd::CompareExchangeEps(_, _) => "compare_exchange_epsilon".to_string(),
            other => format!(
                "{:?}",
                LocalOpKind::from_cmd(other).expect("a read-modify-write op")
            ),
        };
        nic_unsupported_panic(
            &format!("{:?}", comm.backend()),
            &name,
            std::any::type_name::<T>(),
        );
    }
}

/// Print `msg` the first time `key` is seen in this process.
pub(crate) fn warn_once(key: String, msg: impl FnOnce() -> String) {
    #[cfg(not(feature = "disable-runtime-warnings"))]
    {
        use std::collections::HashSet;
        use std::sync::{Mutex, OnceLock};
        static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
        let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
        if seen.lock().unwrap().insert(key) {
            eprintln!("[LAMELLAR WARNING] {}", msg());
        }
    }
    #[cfg(feature = "disable-runtime-warnings")]
    {
        let _ = (key, msg);
    }
}

fn nic_batch_warning(lamellae: &str) {
    warn_once("nic-batch".to_string(), || {
        format!(
            "Batched operations on a `NetworkAtomicArray` with the `{lamellae}` lamellae (device atomics) are \
             executed as individual NIC atomics, including loopback to the local PE, so that they stay coherent \
             with NIC atomics. For individual element updates, `AtomicArray` is likely faster when most of the \
             traffic stays on the node and `NetworkAtomicArray` is likely faster when most of it goes off node. If \
             you can batch operations from the owner side, the batched API of `AtomicArray` is likely the best \
             option."
        )
    });
}

fn nic_emulation_warning(op: LocalOpKind, ty: &str) {
    warn_once(format!("nic-emulated-{op:?}-{ty}"), || {
        format!(
            "`{op:?}` on `{ty}` is emulated with a compare-and-swap loop on the NIC and is likely slower than \
             expected (at least two round trips, plus retries under contention)."
        )
    });
}

pub(crate) fn nic_unsupported_panic(lamellae: &str, op: &str, ty: &str) -> ! {
    panic!(
        "You are using the `{lamellae}` lamellae with device atomics. The operation `{op}` on `{ty}` has no native \
         NIC atomic (and no CAS emulation). Either run with `UCX_ATOMIC_MODE=cpu` (UCX then performs ALL atomics as \
         software atomics executed by the target CPU) or use `AtomicArray` (`array.into_atomic()`)."
    )
}

macro_rules! ImplNetworkAtomicOps {
    ($t:ty,$at:ty) => {
        impl<T: Dist  > NetworkAtomicOps<T,$at> for $at {
            unsafe fn local_load(&self, _val: *const T, res: *mut T){
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&self.load(Ordering::SeqCst)).cast::<T>()); }
            }
            unsafe fn local_store(&self, val: *const T,_res: *mut T){
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                self.store(unsafe { *val.cast::<$t>() }, Ordering::SeqCst);
            }
            unsafe fn local_swap(&self, val: *const T, res: *mut T){
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let old = self.update(Ordering::SeqCst, Ordering::SeqCst, |_| val_t);
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
            }
            unsafe fn local_fetch_add(&self, val: *const T,res: *mut T){
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&self.fetch_add(*val.cast::<$t>(), Ordering::SeqCst)).cast::<T>()); }
            }
            unsafe fn local_fetch_sub(&self, val: *const T,res: *mut T){
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&self.fetch_sub(*val.cast::<$t>(), Ordering::SeqCst)).cast::<T>()); }
            }
            unsafe fn local_fetch_mul(&self, val: *const T,res: *mut T){
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old.wrapping_mul(val_t);
                while self.compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old.wrapping_mul(val_t);
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
            }
            unsafe fn local_fetch_div(&self, val: *const T,res: *mut T){
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old / val_t;
                while self.compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old / val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
            }
            unsafe fn local_fetch_rem(&self, val: *const T,res: *mut T){
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old % val_t;
                while self.compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old % val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
            }
            unsafe fn local_fetch_bit_and(&self, val: *const T,res: *mut T){
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old & val_t;
                while self.compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old & val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
            }
            unsafe fn local_fetch_bit_or(&self, val: *const T,res: *mut T){
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old | val_t;
                while self.compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old | val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
            }
            unsafe fn local_fetch_bit_xor(&self, val: *const T,res: *mut T){
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old ^ val_t;
                while self.compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old ^ val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
            }
            unsafe fn local_fetch_shl(&self, val: *const T,res: *mut T){
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old << val_t;
                while self.compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old << val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
            }
            unsafe fn local_fetch_shr(&self, val: *const T,res: *mut T){
                let mut old = self.load(Ordering::SeqCst);
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let mut new = old >> val_t;
                while self.compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                    std::thread::yield_now();
                    old = self.load(Ordering::SeqCst);
                    new = old >> val_t;
                }
                // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
            }
            unsafe fn local_fetch_min(&self, val: *const T,res: *mut T){
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let old = self.fetch_min(val_t, Ordering::SeqCst);
                // SAFETY: caller guarantees `res` is valid for writes of `T`; `T` is `$t` (selected by its `TypeId`), so the pointer cast is an identity.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
            }
            unsafe fn local_fetch_max(&self, val: *const T,res: *mut T){
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                let old = self.fetch_max(val_t, Ordering::SeqCst);
                // SAFETY: caller guarantees `res` is valid for writes of `T`; `T` is `$t` (selected by its `TypeId`), so the pointer cast is an identity.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
            }
            unsafe fn local_compare_exchange(&self, val: *const T,res: *mut T, current: *const T) -> bool {
                // SAFETY: caller guarantees `current` points to a valid, aligned `$t`.
                let current_t = unsafe { *current.cast::<$t>() };
                // SAFETY: caller guarantees `val` points to a valid, aligned `$t`.
                let val_t = unsafe { *val.cast::<$t>() };
                match self.compare_exchange(current_t, val_t, Ordering::SeqCst, Ordering::SeqCst){
                    Ok(old) => {
                        // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                        unsafe { *res = *(std::ptr::from_ref::<$t>(&old).cast::<T>()); }
                        true
                    },
                    Err(new) => {
                        // SAFETY: caller guarantees `res` is valid for writes of `T` (and any `val`/`current` read in this expression points to a valid `$t`); `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer casts are identities.
                        unsafe { *res = *(std::ptr::from_ref::<$t>(&new).cast::<T>()); }
                        false
                    }
                }
            }
            unsafe fn local_compare_exchange_epsilon(&self, val: *const T,res: *mut T, current: *const T, epsilon: *const T) -> bool {
                // SAFETY: caller guarantees `current`, `epsilon` and `val` point to valid, aligned `$t`s.
                let (current_t, epsilon_t, val_t) = unsafe { (*current.cast::<$t>(), *epsilon.cast::<$t>(), *val.cast::<$t>()) };
                let (done, observed) = match crate::array::native_atomic::operations::compare_exchange_epsilon::<$t>(self, current_t, val_t, epsilon_t) {
                    Ok(v) => (true, v),
                    Err(v) => (false, v),
                };
                // SAFETY: caller guarantees `res` is valid for writes of `T`; `orig_t` is derived from `T`'s exact `TypeId`, so `$t` is the same type as `T` and the pointer cast is an identity.
                unsafe { *res = *(std::ptr::from_ref::<$t>(&observed).cast::<T>()); }
                done
            }

            unsafe fn nic_local(data: &__NetworkAtomicLocalData<T>, i: usize, kind: LocalOpKind, val: *const T, res: *mut T) {
                let (pe, off) = data.nic_target(i);
                let mr = &data.array.array.mem_region;
                let sup = &data.array.op_support;
                let lamellae = data.nic_lamellae_name();
                let lamellae = lamellae.as_str();
                // SAFETY: the caller guarantees `val` points to a valid, aligned `$t` (`T` is `$t`, selected by its `TypeId`).
                let v = unsafe { val.cast::<$t>().read() };
                let fetch = |op: AtomicOp<$t>| mr.atomic_fetch_op_blocking::<$t>(pe, off, op);
                let native: Option<$t> = match kind {
                    LocalOpKind::Load if sup.load => Some(fetch(AtomicOp::Read(Box::pin(0)))),
                    LocalOpKind::Store if sup.store => {
                        mr.atomic_op_blocking::<$t>(pe, off, AtomicOp::Write(Box::pin(v)));
                        Some(v)
                    }
                    LocalOpKind::Swap if sup.swap => Some(fetch(AtomicOp::Write(Box::pin(v)))),
                    LocalOpKind::FetchAdd if sup.fetch_add => Some(fetch(AtomicOp::FetchSum(Box::pin(v)))),
                    LocalOpKind::FetchSub if sup.fetch_add => Some(fetch(AtomicOp::FetchSub(Box::pin(v)))),
                    LocalOpKind::FetchMul if sup.fetch_prod => Some(fetch(AtomicOp::FetchProd(Box::pin(v)))),
                    LocalOpKind::FetchBitAnd if sup.fetch_bit_and => Some(fetch(AtomicOp::FetchBitAnd(Box::pin(v)))),
                    LocalOpKind::FetchBitOr if sup.fetch_bit_or => Some(fetch(AtomicOp::FetchBitOr(Box::pin(v)))),
                    LocalOpKind::FetchBitXor if sup.fetch_bit_xor => Some(fetch(AtomicOp::FetchBitXor(Box::pin(v)))),
                    LocalOpKind::FetchMin if sup.fetch_min => Some(fetch(AtomicOp::FetchMin(Box::pin(v)))),
                    LocalOpKind::FetchMax if sup.fetch_max => Some(fetch(AtomicOp::FetchMax(Box::pin(v)))),
                    _ => None,
                };
                let out = match native {
                    Some(out) => out,
                    None => {
                        if !sup.cas {
                            nic_unsupported_panic(lamellae, &format!("{kind:?}"), std::any::type_name::<T>());
                        }
                        nic_emulation_warning(kind, std::any::type_name::<T>());
                        if matches!(kind, LocalOpKind::FetchDiv | LocalOpKind::FetchRem) && v == 0 {
                            panic!("attempt to divide by zero");
                        }
                        let f = |old: $t| -> $t {
                            match kind {
                                LocalOpKind::Load => old,
                                LocalOpKind::Store | LocalOpKind::Swap => v,
                                LocalOpKind::FetchAdd => old.wrapping_add(v),
                                LocalOpKind::FetchSub => old.wrapping_sub(v),
                                LocalOpKind::FetchMul => old.wrapping_mul(v),
                                LocalOpKind::FetchDiv => old.wrapping_div(v),
                                LocalOpKind::FetchRem => old.wrapping_rem(v),
                                LocalOpKind::FetchBitAnd => old & v,
                                LocalOpKind::FetchBitOr => old | v,
                                LocalOpKind::FetchBitXor => old ^ v,
                                LocalOpKind::FetchShl => old.wrapping_shl(v as u32),
                                LocalOpKind::FetchShr => old.wrapping_shr(v as u32),
                                LocalOpKind::FetchMin => old.min(v),
                                LocalOpKind::FetchMax => old.max(v),
                            }
                        };
                        let mut old: $t = 0;
                        loop {
                            match mr.atomic_compare_exchange_blocking::<$t>(pe, off, old, f(old)) {
                                Ok(prev) => break prev,
                                Err(cur) => old = cur,
                            }
                        }
                    }
                };
                // SAFETY: the caller guarantees `res` is valid for writes; `T` is `$t`, so the cast is an identity.
                unsafe { res.cast::<$t>().write(out) };
            }
            unsafe fn nic_compare_exchange(data: &__NetworkAtomicLocalData<T>, i: usize, val: *const T, res: *mut T, current: *const T) -> bool {
                let (pe, off) = data.nic_target(i);
                if !data.array.op_support.cas {
                    nic_unsupported_panic(&data.nic_lamellae_name(), "compare_exchange", std::any::type_name::<T>());
                }
                let mr = &data.array.array.mem_region;
                // SAFETY: the caller guarantees `current` and `val` points to a valid, aligned `$t` (`T` is `$t`, selected by its `TypeId`).
                let (current_t, val_t) = unsafe { (current.cast::<$t>().read(), val.cast::<$t>().read()) };
                match mr.atomic_compare_exchange_blocking::<$t>(pe, off, current_t, val_t) {
                    Ok(old) => {
                        // SAFETY: the caller guarantees `res` is valid for writes; `T` is `$t`, so the cast is an identity.
                        unsafe { res.cast::<$t>().write(old) };
                        true
                    }
                    Err(cur) => {
                        // SAFETY: the caller guarantees `res` is valid for writes; `T` is `$t`, so the cast is an identity.
                        unsafe { res.cast::<$t>().write(cur) };
                        false
                    }
                }
            }
            unsafe fn nic_compare_exchange_epsilon(data: &__NetworkAtomicLocalData<T>, i: usize, val: *const T, res: *mut T, current: *const T, epsilon: *const T) -> bool {
                let (pe, off) = data.nic_target(i);
                if !data.array.op_support.cas {
                    nic_unsupported_panic(&data.nic_lamellae_name(), "compare_exchange_epsilon", std::any::type_name::<T>());
                }
                let mr = &data.array.array.mem_region;
                // SAFETY: the caller guarantees `current`, `epsilon` and `val` points to a valid, aligned `$t` (`T` is `$t`, selected by its `TypeId`).
                let current_t = unsafe { current.cast::<$t>().read() };
                // SAFETY: as for `current`.
                let epsilon_t = unsafe { epsilon.cast::<$t>().read() };
                // SAFETY: as for `current`.
                let val_t = unsafe { val.cast::<$t>().read() };
                // Same contract as `native_atomic::operations::compare_exchange_epsilon` (which cannot be used here:
                // the element lives on another PE and the only primitive is a remote CAS): swap iff
                // `|stored - current| < eps`, with the distance taken as the unsigned `abs_diff` and `eps` converted to
                // the same unsigned type (negative -> 0), so a signed difference of 2^(bits-1) or more does not wrap
                // into "within epsilon" (ARR-10) and `eps <= 0` never swaps, not even on an exact match.
                let eps_u = <<$t as crate::array::native_atomic::operations::EpsilonCompareExchange>::Distance>::try_from(epsilon_t).unwrap_or(0);
                let zero_u = <<$t as crate::array::native_atomic::operations::EpsilonCompareExchange>::Distance>::try_from(0 as $t).unwrap_or(0);
                if eps_u <= zero_u {
                    // Nothing can be within a zero (or negative) epsilon. Report the stored value without changing
                    // it: a CAS of `current` for `current` is a read that cannot alter the element, and CAS is the one
                    // primitive this path is guaranteed to have (`op_support.cas` was checked above).
                    let cur = match mr.atomic_compare_exchange_blocking::<$t>(pe, off, current_t, current_t) {
                        Ok(stored) | Err(stored) => stored,
                    };
                    // SAFETY: the caller guarantees `res` is valid for writes; `T` is `$t`, so the cast is an identity.
                    unsafe { res.cast::<$t>().write(cur) };
                    return false;
                }
                // There is no remote load, so the first probe is a CAS against `current`; with `eps > 0` an exact
                // match is within epsilon and the swap is correct. On failure it tells us the stored value.
                let mut cur = match mr.atomic_compare_exchange_blocking::<$t>(pe, off, current_t, val_t) {
                    Ok(old) => {
                        // SAFETY: the caller guarantees `res` is valid for writes; `T` is `$t`, so the cast is an identity.
                        unsafe { res.cast::<$t>().write(old) };
                        return true;
                    }
                    Err(stored) => stored,
                };
                let mut done = false;
                while cur.abs_diff(current_t) < eps_u && !done {
                    cur = match mr.atomic_compare_exchange_blocking::<$t>(pe, off, cur, val_t) {
                        Ok(cur) => { done = true; cur }
                        Err(cur) => { std::thread::yield_now(); cur }
                    }
                }
                // SAFETY: the caller guarantees `res` is valid for writes; `T` is `$t`, so the cast is an identity.
                unsafe { res.cast::<$t>().write(cur) };
                done
            }
        }
    };
}

use std::sync::atomic::{
    AtomicI8, AtomicI16, AtomicI32, AtomicI64, AtomicIsize, AtomicU8, AtomicU16, AtomicU32,
    AtomicU64, AtomicUsize,
};
ImplNetworkAtomicOps!(u8, AtomicU8);
ImplNetworkAtomicOps!(u16, AtomicU16);
ImplNetworkAtomicOps!(u32, AtomicU32);
ImplNetworkAtomicOps!(u64, AtomicU64);
ImplNetworkAtomicOps!(usize, AtomicUsize);
ImplNetworkAtomicOps!(i8, AtomicI8);
ImplNetworkAtomicOps!(i16, AtomicI16);
ImplNetworkAtomicOps!(i32, AtomicI32);
ImplNetworkAtomicOps!(i64, AtomicI64);
ImplNetworkAtomicOps!(isize, AtomicIsize);

impl<T: Dist> NetworkAtomicArray<T> {
    /// True when this array's element updates must go through the NIC even for elements this PE owns, because the
    /// backend's atomics are not coherent with CPU atomics.
    pub(crate) fn uses_nic(&self) -> bool {
        use crate::lamellae::CommInfo;
        !self
            .array
            .inner
            .data
            .team
            .lamellae
            .comm()
            .atomic_domain()
            .is_cpu_coherent()
    }

    /// A view of the whole local segment, for the NIC leaf functions.
    fn nic_local_data(&self) -> __NetworkAtomicLocalData<T> {
        __NetworkAtomicLocalData {
            array: self.clone(),
            start_index: 0,
            end_index: 0,
        }
    }
}

impl<T: Dist> __NetworkAtomicLocalData<T> {
    /// True when this array's element updates must go through the NIC even for our own PE, because the
    /// backend's atomics are not coherent with CPU atomics.
    fn use_nic(&self) -> bool {
        self.array.uses_nic()
    }

    fn nic_lamellae_name(&self) -> String {
        use crate::lamellae::CommInfo;
        format!(
            "{:?}",
            self.array.array.inner.data.team.lamellae.comm().backend()
        )
    }

    /// (world pe, rdma offset) of the element at local index `i` on this PE.
    fn nic_target(&self, i: usize) -> (usize, usize) {
        let inner = &self.array.array.inner;
        // SAFETY: the array's memory region exists on this PE, and `local_as_mut_ptr` points inside it, so both addresses
        // belong to the same allocation.
        let start = unsafe {
            let base = inner
                .data
                .mem_region
                .as_casted_mut_ptr::<u8>()
                .expect("memory exists on this pe") as usize;
            (inner.local_as_mut_ptr() as usize - base) / inner.elem_size
        };
        (self.array.array.world_pe(inner.data.my_pe), start + i)
    }

    /// Counts one more element of the batch being executed through NIC atomics, and warns when it is the second: a
    /// batch of one element, and the single-element accessors, are the NIC path doing what it is meant to.
    fn warn_nic_batch(&self, seen: &std::cell::Cell<usize>) {
        seen.set(seen.get() + 1);
        if seen.get() == 2 {
            nic_batch_warning(&self.nic_lamellae_name());
        }
    }

    fn inner_op<A: NetworkAtomicOps<T, A>>(
        &self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        results: &mut Option<Vec<T>>,
        kind: LocalOpKind,
        op: unsafe fn(&A, *const T, *mut T),
    ) {
        let data = self
            .as_slice::<A>()
            .expect("Slice to be equivalent of underlying Network atomic type");
        let nic = self.use_nic();
        let seen = std::cell::Cell::new(0usize);
        let op = |a: &A, i: usize, val: *const T, res: *mut T| {
            if nic {
                self.warn_nic_batch(&seen);
                // SAFETY: the callers pass pointers to live locals of type `T` (`val`, and `res` valid for writes) and a
                // local element index `i` in range for `a`'s slice, as the `NetworkAtomicOps` contract requires.
                unsafe { A::nic_local(self, i, kind, val, res) }
            } else {
                // SAFETY: as for the NIC path; `a` is element `i` of this PE's slice of the atomic type `A`.
                unsafe { op(a, val, res) }
            }
        };
        if let Some(results) = results.as_mut() {
            let mut new_res = idx_vals
                .map(|(i, val)| {
                    let mut res = val;
                    op(&data[i], i, &raw const val, &raw mut res);
                    res
                })
                .collect();
            std::mem::swap(results, &mut new_res);
        } else {
            idx_vals.for_each(|(i, val)| {
                let mut res = val;
                op(&data[i], i, &raw const val, &raw mut res);
            });
        }
    }
    fn inner_compare_exchange<A: NetworkAtomicOps<T, A>>(
        &self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        current: T,
        op: unsafe fn(&A, *const T, *mut T, *const T) -> bool,
    ) -> Vec<Result<T, T>> {
        let data = self
            .as_slice::<A>()
            .expect("Slice to be equivalent of underlying Network atomic type");
        let nic = self.use_nic();
        let seen = std::cell::Cell::new(0usize);
        idx_vals
            .map(|(i, val)| {
                let mut res = val;
                let success = if nic {
                    self.warn_nic_batch(&seen);
                    // SAFETY: `val`, `res` and `current` point to live locals of type `T`, and `i` is a local element
                    // index, as the `NetworkAtomicOps` contract requires.
                    unsafe {
                        A::nic_compare_exchange(
                            self,
                            i,
                            &raw const val,
                            &raw mut res,
                            &raw const current,
                        )
                    }
                } else {
                    // SAFETY: `val`, `res` and `current` point to live locals of type `T`, as the `op` contract requires.
                    unsafe { op(&data[i], &raw const val, &raw mut res, &raw const current) }
                };
                match success {
                    true => Ok(res),
                    false => Err(res),
                }
            })
            .collect()
    }
    fn inner_compare_exchange_epsilon<A: NetworkAtomicOps<T, A>>(
        &self,
        idx_vals: impl Iterator<Item = (usize, T)>,
        current: T,
        epsilon: T,
        op: unsafe fn(&A, *const T, *mut T, *const T, *const T) -> bool,
    ) -> Vec<Result<T, T>> {
        let data = self
            .as_slice::<A>()
            .expect("Slice to be equivalent of underlying Network atomic type");
        let nic = self.use_nic();
        let seen = std::cell::Cell::new(0usize);
        idx_vals
            .map(|(i, val)| {
                let mut res = val;
                let success = if nic {
                    self.warn_nic_batch(&seen);
                    // SAFETY: `val`, `res`, `current` and `epsilon` point to live locals of type `T`, and `i` is a local
                    // element index, as the `NetworkAtomicOps` contract requires.
                    unsafe {
                        A::nic_compare_exchange_epsilon(
                            self,
                            i,
                            &raw const val,
                            &raw mut res,
                            &raw const current,
                            &raw const epsilon,
                        )
                    }
                } else {
                    // SAFETY: `val`, `res`, `current` and `epsilon` point to live locals of type `T`, as the `op` contract
                    // requires.
                    unsafe {
                        op(
                            &data[i],
                            &raw const val,
                            &raw mut res,
                            &raw const current,
                            &raw const epsilon,
                        )
                    }
                };
                match success {
                    true => Ok(res),
                    false => Err(res),
                }
            })
            .collect()
    }
}

/// Runs `$body` with `$A` bound to the atomic integer type that matches `$T`.
macro_rules! nic_by_type {
    ($T:ty, |$A:ident| $body:expr) => {{
        let t = std::any::TypeId::of::<$T>();
        if t == std::any::TypeId::of::<i8>() {
            type $A = AtomicI8;
            $body
        } else if t == std::any::TypeId::of::<i16>() {
            type $A = AtomicI16;
            $body
        } else if t == std::any::TypeId::of::<i32>() {
            type $A = AtomicI32;
            $body
        } else if t == std::any::TypeId::of::<i64>() {
            type $A = AtomicI64;
            $body
        } else if t == std::any::TypeId::of::<isize>() {
            type $A = AtomicIsize;
            $body
        } else if t == std::any::TypeId::of::<u8>() {
            type $A = AtomicU8;
            $body
        } else if t == std::any::TypeId::of::<u16>() {
            type $A = AtomicU16;
            $body
        } else if t == std::any::TypeId::of::<u32>() {
            type $A = AtomicU32;
            $body
        } else if t == std::any::TypeId::of::<u64>() {
            type $A = AtomicU64;
            $body
        } else if t == std::any::TypeId::of::<usize>() {
            type $A = AtomicUsize;
            $body
        } else {
            panic!("invalid Network atomic type!");
        }
    }};
}

/// Performs `kind` on the local element `i` of `array` as a blocking NIC atomic, and returns the old value. Used by the
/// element accessors (`local_data().at(i)`) when the backend's atomics are not coherent with CPU atomics: a CPU atomic on
/// the word would not be atomic with respect to the NIC atomics other PEs issue on it.
pub(crate) fn nic_element_op<T: Dist>(
    array: &NetworkAtomicArray<T>,
    i: usize,
    kind: LocalOpKind,
    val: T,
) -> T {
    let data = array.nic_local_data();
    nic_by_type!(T, |A| {
        let mut res = val;
        // SAFETY: `val` and `res` are live locals of type `T`, `T` is the integer type `A` wraps, and `i` is an element of
        // this PE's segment (the caller got it from `at`).
        unsafe {
            <A as NetworkAtomicOps<T, A>>::nic_local(&data, i, kind, &raw const val, &raw mut res)
        };
        res
    })
}

/// `compare_exchange` on the local element `i` of `array` as a blocking NIC atomic (see [`nic_element_op`]).
pub(crate) fn nic_element_compare_exchange<T: Dist>(
    array: &NetworkAtomicArray<T>,
    i: usize,
    current: T,
    new: T,
) -> Result<T, T> {
    let data = array.nic_local_data();
    nic_by_type!(T, |A| {
        let mut res = new;
        // SAFETY: as in `nic_element_op`; `current` and `new` are live locals of type `T`.
        let ok = unsafe {
            <A as NetworkAtomicOps<T, A>>::nic_compare_exchange(
                &data,
                i,
                &raw const new,
                &raw mut res,
                &raw const current,
            )
        };
        if ok { Ok(res) } else { Err(res) }
    })
}

/// `compare_exchange_epsilon` on the local element `i` of `array` as a blocking NIC atomic (see [`nic_element_op`]).
pub(crate) fn nic_element_compare_exchange_epsilon<T: Dist>(
    array: &NetworkAtomicArray<T>,
    i: usize,
    current: T,
    new: T,
    eps: T,
) -> Result<T, T> {
    let data = array.nic_local_data();
    nic_by_type!(T, |A| {
        let mut res = new;
        // SAFETY: as in `nic_element_op`; `current`, `new` and `eps` are live locals of type `T`.
        let ok = unsafe {
            <A as NetworkAtomicOps<T, A>>::nic_compare_exchange_epsilon(
                &data,
                i,
                &raw const new,
                &raw mut res,
                &raw const current,
                &raw const eps,
            )
        };
        if ok { Ok(res) } else { Err(res) }
    })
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
                $self.inner_op::<AtomicI8>($idx_vals, &mut results, LocalOpKind::from_name(stringify!($op)), AtomicI8::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<i16>() {
                $self.inner_op::<AtomicI16>($idx_vals, &mut results, LocalOpKind::from_name(stringify!($op)), AtomicI16::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<i32>() {
                $self.inner_op::<AtomicI32>($idx_vals, &mut results, LocalOpKind::from_name(stringify!($op)), AtomicI32::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<i64>() {
                $self.inner_op::<AtomicI64>($idx_vals, &mut results, LocalOpKind::from_name(stringify!($op)), AtomicI64::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<isize>() {
                $self.inner_op::<AtomicIsize>($idx_vals, &mut results, LocalOpKind::from_name(stringify!($op)), AtomicIsize::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<u8>() {
                $self.inner_op::<AtomicU8>($idx_vals, &mut results, LocalOpKind::from_name(stringify!($op)), AtomicU8::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<u16>() {
                $self.inner_op::<AtomicU16>($idx_vals, &mut results, LocalOpKind::from_name(stringify!($op)), AtomicU16::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<u32>() {
                $self.inner_op::<AtomicU32>($idx_vals, &mut results, LocalOpKind::from_name(stringify!($op)), AtomicU32::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<u64>() {
                $self.inner_op::<AtomicU64>($idx_vals, &mut results, LocalOpKind::from_name(stringify!($op)), AtomicU64::[<local_ $op>]);
            } else if t == std::any::TypeId::of::<usize>() {
                $self.inner_op::<AtomicUsize>($idx_vals, &mut results, LocalOpKind::from_name(stringify!($op)), AtomicUsize::[<local_ $op>]);
            }
            else {
                panic!("invalid Network atomic type!");
            }
        }

        results
    }};
}

impl<T: Dist + ElementOps> LocalAccessOps<T> for __NetworkAtomicLocalData<T> {
    fn local_store(&mut self, idx_vals: impl Iterator<Item = (usize, T)>) {
        local_op!(self, idx_vals, false, store);
    }

    fn local_swap(&mut self, idx_vals: impl Iterator<Item = (usize, T)>) -> Vec<T> {
        local_op!(self, idx_vals, true, swap).unwrap()
    }
}

impl<T: Dist + ElementArithmeticOps> LocalArithmeticOps<T> for __NetworkAtomicLocalData<T> {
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

impl<T: Dist + ElementBitWiseOps> LocalBitWiseOps<T> for __NetworkAtomicLocalData<T> {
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

impl<T: Dist + ElementMinMaxOps> LocalMinMaxOps<T> for __NetworkAtomicLocalData<T> {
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

impl<T: ElementOps> LocalReadOnlyOps<T> for __NetworkAtomicLocalData<T> {
    fn local_load<'a>(&self, idx_vals: impl Iterator<Item = (usize, T)>) -> Vec<T> {
        local_op!(self, idx_vals, true, load).unwrap()
    }
}

impl<T: Dist + ElementShiftOps> LocalShiftOps<T> for __NetworkAtomicLocalData<T> {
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

impl<T: Dist + ElementCompareEqOps> LocalCompareExchangeOps<T> for __NetworkAtomicLocalData<T> {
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
            panic!("invalid Network atomic type!");
        }
    }
}

impl<T: Dist + ElementComparePartialEqOps> LocalCompareExchangeOpsEpsilon<T>
    for __NetworkAtomicLocalData<T>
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
            panic!("invalid Network atomic type!");
        }
    }
}
