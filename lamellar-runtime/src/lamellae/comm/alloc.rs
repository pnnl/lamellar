use crate::lamellae::collective::{
    BroadcastInput, CollectiveAllGatherIntoBufferOpHandle, CollectiveAllGatherOpHandle,
    CollectiveAllReduceInPlaceOpHandle, CollectiveAllReduceIntoBufferOpHandle,
    CollectiveAllReduceOpHandle, CollectiveAllToAllIntoBufferOpHandle, CollectiveAllToAllOpHandle,
    CollectiveBroadcastIntoBufferOpHandle, CollectiveBroadcastOpHandle,
    CollectiveGatherIntoBufferOpHandle, CollectiveGatherOpHandle,
    CollectiveReduceIntoBufferOpHandle, CollectiveReduceOpHandle,
    CollectiveReduceScatterIntoBufferOpHandle, CollectiveReduceScatterOpHandle,
    CollectiveScatterIntoBufferOpHandle, CollectiveScatterOpHandle, CommAllocCollectiveAllGather,
    CommAllocCollectiveAllReduce, CommAllocCollectiveAllToAll, CommAllocCollectiveBroadcast,
    CommAllocCollectiveGather, CommAllocCollectiveReduce, CommAllocCollectiveReduceScatter,
    CommAllocCollectiveScatter, ReduceOp, RootOrLamellarBuffer, RootSrcOrLamellarBuffer,
    ScatterInput,
};
#[cfg(feature = "enable-libfabric-basic")]
use crate::lamellae::libfabric_basic_lamellae::fabric::{
    LibfabricBasicAlloc, OneSidedLibfabricBasicAlloc,
};
#[cfg(feature = "enable-libfabric")]
use crate::lamellae::libfabric_lamellae::fabric::{LibfabricAlloc, OneSidedLibfabricAlloc};
#[cfg(feature = "enable-libfabric-safe-basic")]
use crate::lamellae::libfabric_safe_basic_lamellae::fabric::{
    LibfabricSafeBasicAlloc, OneSidedLibfabricSafeBasicAlloc,
};
#[cfg(feature = "enable-rofi-c")]
use crate::lamellae::rofi_c_lamellae::fabric::{OneSidedRofiCAlloc, RofiCAlloc};
use crate::lamellae::shmem_lamellae::external::ShmemExternAlloc;
use crate::lamellae::shmem_lamellae::fabric::{OneSidedShmemAlloc, ShmemAlloc};
#[cfg(feature = "enable-ucx-basic")]
use crate::lamellae::ucx_basic_lamellae::fabric::{OneSidedUcxBasicAlloc, UcxBasicAlloc};
#[cfg(feature = "enable-ucx")]
use crate::lamellae::ucx_lamellae::fabric::{OneSidedUcxAlloc, UcxAlloc};

use crate::{
    AtomicCompareExchangeOpHandle, AtomicFetchOpHandle, AtomicOpHandle, Deserialize, RdmaHandle,
    Remote, Serialize,
    active_messaging::AMCounters,
    lamellae::{
        AtomicOp, CommAllocAtomic, CommAllocRdma, CommSlice, RdmaGetBufferHandle, RdmaGetHandle,
        RdmaGetIntoBufferHandle,
        local_lamellae::comm::LocalAlloc,
        shmem_dist_emu_lamellae::fabric::{OneSidedShmemDistEmuAlloc, ShmemDistEmuAlloc},
    },
    memregion::{AsLamellarBuffer, LamellarBuffer, MemregionRdmaInputInner},
    scheduler::Scheduler,
};

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tracing::trace;

// Masks and functions for encoding/decoding reference count and padding into a single usize
// to be used when tracking allocations from the fabric and runtime sides.
pub(crate) const PADDING_MASK: usize = 0xFF << (usize::BITS - 8);
pub(crate) const COUNT_MASK: usize = !PADDING_MASK;

pub(crate) fn encode_ref_count_and_padding(ref_count: usize, padding: usize) -> usize {
    assert!(padding < 256, "Padding must fit within 8 bits");
    (ref_count & COUNT_MASK) | ((padding << (usize::BITS - 8)) & PADDING_MASK)
}

#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric"
))]
pub(crate) fn decode_ref_count_and_padding(encoded: usize) -> (usize, usize) {
    let ref_count = encoded & COUNT_MASK;
    let padding = (encoded & PADDING_MASK) >> (usize::BITS - 8);
    (ref_count, padding)
}

pub(crate) fn decode_padding(encoded: usize) -> usize {
    (encoded & PADDING_MASK) >> (usize::BITS - 8)
}

pub(crate) fn decode_ref_count(encoded: usize) -> usize {
    encoded & COUNT_MASK
}

// WARNING: in theory this could overflow if ref count exceeds 56^2 -1 = 72057594037927935
// which if we had that many references to a single allocation something has likely has gone very wrong
pub(crate) fn increment_ref_count(counter: &AtomicUsize) -> usize {
    decode_ref_count(counter.fetch_add(1, Ordering::SeqCst))
}

pub(crate) fn decrement_ref_count(counter: &AtomicUsize) -> usize {
    decode_ref_count(counter.fetch_sub(1, Ordering::SeqCst))
}

// pub(crate) fn get_padding(counter: &AtomicUsize) -> usize {
//     decode_padding(counter.load(Ordering::SeqCst))
// }

#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric"
))]
pub(crate) fn get_ref_count(counter: &AtomicUsize) -> usize {
    decode_ref_count(counter.load(Ordering::SeqCst))
}
// --------------------------------------------------------------------

pub(crate) fn calc_alloc_padding_size_align(size: usize, align: usize) -> (usize, usize, usize) {
    // add space for ref count
    let ref_cnt_size = std::mem::size_of::<AtomicUsize>();
    let ref_cnt_align = std::mem::align_of::<AtomicUsize>();
    let align = std::cmp::max(align, ref_cnt_align);
    // padding absorbs ALL alignment slack (not just the ref-cnt-alignment portion),
    // so `total - padding - ref_cnt_size == size` always holds exactly. Every
    // backend's rt_alloc derives its reported byte count that way, and primary
    // alloc constructors report `size` (the original request) directly - both
    // rely on this invariant surviving align_of::<T>() > ref_cnt_align (e.g. i128).
    let unaligned_total = size + ref_cnt_size;
    let total = unaligned_total.div_ceil(align) * align;
    let padding = total - size - ref_cnt_size;
    (padding, total, align)
}
//

#[derive(Clone, Debug)]
pub(crate) enum CommAllocInner {
    /// A bare address and size with no allocation behind it: nothing owns, pins, registers or frees the memory.
    ///
    /// Only valid for memory that is *already* registered with the network and kept alive by something else
    /// (for example a window into a runtime-owned heap or an active message buffer that is released through
    /// the command queue). It is NOT for arbitrary caller memory such as a user's stack, heap or `.data`:
    /// a [`CommSlice`] built on it is assumed to be registered (see `MemregionRdmaInputInner::Slice`), so the
    /// backends send from it directly with no staging. Caller memory must go through
    /// `MemregionRdmaInputInner::Unregistered` / `UnregisteredSlice` instead. It can only be the local side
    /// of a transfer; using it as the remote target panics.
    Raw(usize, usize), //address, size
    LocalAlloc(Arc<LocalAlloc>),
    ShmemDistEmuAlloc(ShmemDistEmuAlloc),
    ShmemAlloc(ShmemAlloc),
    /// Caller-owned memory (e.g. `.data`/`.bss`) made shared with the other PEs; RMA and atomics only.
    ShmemExternAlloc(ShmemExternAlloc),
    OneSidedShmemDistEmuAlloc(OneSidedShmemDistEmuAlloc),
    OneSidedShmemAlloc(OneSidedShmemAlloc),
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasicAlloc(LibfabricBasicAlloc),
    #[cfg(feature = "enable-libfabric")]
    LibfabricAlloc(LibfabricAlloc),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasicAlloc(LibfabricSafeBasicAlloc),
    #[cfg(feature = "enable-libfabric-basic")]
    OneSidedLibfabricBasicAlloc(OneSidedLibfabricBasicAlloc),
    #[cfg(feature = "enable-libfabric")]
    OneSidedLibfabricAlloc(OneSidedLibfabricAlloc),
    #[cfg(feature = "enable-libfabric-safe-basic")]
    OneSidedLibfabricSafeBasicAlloc(OneSidedLibfabricSafeBasicAlloc),
    #[cfg(feature = "enable-rofi-c")]
    RofiCAlloc(RofiCAlloc),
    #[cfg(feature = "enable-rofi-c")]
    OneSidedRofiCAlloc(OneSidedRofiCAlloc),
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasicAlloc(UcxBasicAlloc),
    #[cfg(feature = "enable-ucx")]
    UcxAlloc(UcxAlloc),
    #[cfg(feature = "enable-ucx-basic")]
    OneSidedUcxBasicAlloc(OneSidedUcxBasicAlloc),
    #[cfg(feature = "enable-ucx")]
    OneSidedUcxAlloc(OneSidedUcxAlloc),
}

impl CommAllocInner {
    /// PERF-ATOM2: this process's address of byte `offset_bytes` of world PE `pe`'s part of this allocation, when that
    /// memory is mapped here: a same-node peer's part through the backend's on-node shared memory (`enable-on-node-shmem`,
    /// unless disabled at run time), or any PE's part on the shmem backend. `None` otherwise, and for the backends
    /// without such a mapping. The address is the peer's own memory, not a copy, so CPU atomics on it are coherent with
    /// the peer's own CPU atomics.
    #[allow(unused_variables)] // `pe` and `offset_bytes` are only read by the backends that map peers' memory
    pub(crate) fn same_node_addr(&self, pe: usize, offset_bytes: usize) -> Option<usize> {
        match self {
            CommAllocInner::ShmemAlloc(inner_alloc) => (offset_bytes < inner_alloc.num_bytes())
                .then(|| inner_alloc.pe_base_offset(pe) + offset_bytes),
            #[cfg(all(feature = "enable-ucx", feature = "enable-on-node-shmem"))]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.same_node_addr(pe, offset_bytes).map(|a| a.0)
            }
            #[cfg(all(feature = "enable-ucx-basic", feature = "enable-on-node-shmem"))]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.same_node_addr(pe, offset_bytes).map(|a| a.0)
            }
            #[cfg(all(feature = "enable-libfabric", feature = "enable-on-node-shmem"))]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.same_node_addr(pe, offset_bytes).map(|a| a.0)
            }
            #[cfg(all(feature = "enable-libfabric-basic", feature = "enable-on-node-shmem"))]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.same_node_addr(pe, offset_bytes).map(|a| a.0)
            }
            #[cfg(all(
                feature = "enable-libfabric-safe-basic",
                feature = "enable-on-node-shmem"
            ))]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.same_node_addr(pe, offset_bytes).map(|a| a.0)
            }
            _ => None,
        }
    }

    /// Address of world PE `pe`'s copy of local address `addr` of this allocation, for
    /// backends where every alloc PE can load every other's memory directly.
    // `pe` and `addr` are only read by the backends that can load a peer's memory directly
    pub(crate) fn peer_addr(&self, pe: usize, addr: usize) -> Option<usize> {
        match self {
            CommAllocInner::ShmemAlloc(inner_alloc) => inner_alloc.peer_copy_addr(pe, addr),
            CommAllocInner::ShmemExternAlloc(inner_alloc) => inner_alloc.peer_copy_addr(pe, addr),
            _ => None,
        }
    }

    /// Hot-path accessor: a small match over the commonly used variants that the compiler always inlines, falling back to
    /// the full match (`addr_full`) for the rest.  With every backend compiled in the full match has ~25 arms and is no
    /// longer inlined, which made this call a measurable cost in the command-queue polling loops (batch ops ~2x slower).
    #[inline(always)]
    #[allow(unreachable_patterns)]
    pub(crate) fn addr(&self) -> CommAllocAddr {
        match self {
            CommAllocInner::Raw(a, _) => CommAllocAddr(*a),
            CommAllocInner::LocalAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                CommAllocAddr(inner_alloc.start())
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            _ => self.addr_full(),
        }
    }

    /// Full match over every compiled-in backend; reached only for the less common variants (see `addr`).
    #[cold]
    #[inline(never)]
    fn addr_full(&self) -> CommAllocAddr {
        match self {
            CommAllocInner::Raw(addr, _) => CommAllocAddr(*addr),
            CommAllocInner::LocalAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            CommAllocInner::ShmemAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            CommAllocInner::ShmemExternAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                CommAllocAddr(inner_alloc.start())
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                CommAllocAddr(inner_alloc.start())
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                CommAllocAddr(inner_alloc.start())
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                CommAllocAddr(inner_alloc.start())
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => CommAllocAddr(inner_alloc.start()),
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                CommAllocAddr(inner_alloc.start())
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                CommAllocAddr(inner_alloc.start())
            }
        }
    }

    pub(crate) fn leak(self) -> Option<CommAllocAddr> {
        match self {
            CommAllocInner::Raw(_, _) => None,
            CommAllocInner::LocalAlloc(inner_alloc) => inner_alloc.leak(),
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => inner_alloc.leak(),
            CommAllocInner::ShmemAlloc(inner_alloc) => inner_alloc.leak(),
            CommAllocInner::ShmemExternAlloc(inner_alloc) => inner_alloc.leak(),
            CommAllocInner::OneSidedShmemDistEmuAlloc(_inner_alloc) => {
                panic!("OneSidedShmemDistEmuAlloc cannot be leaked")
            }
            CommAllocInner::OneSidedShmemAlloc(_inner_alloc) => {
                panic!("OneSidedShmemAlloc cannot be leaked")
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => inner_alloc.leak(),
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => inner_alloc.leak(),
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(_inner_alloc) => {
                panic!("OneSidedLibfabricBasicAlloc cannot be leaked")
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(_inner_alloc) => {
                panic!("OneSidedLibfabricAlloc cannot be leaked")
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => inner_alloc.leak(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(_inner_alloc) => {
                panic!("OneSidedLibfabricSafeBasicAlloc cannot be leaked")
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => inner_alloc.leak(),
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(_inner_alloc) => {
                panic!("OneSidedRofiCAlloc cannot be leaked")
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => inner_alloc.leak(),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => inner_alloc.leak(),
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(_inner_alloc) => {
                panic!("OneSidedUcxBasicAlloc cannot be leaked")
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(_inner_alloc) => {
                panic!("OneSidedUcxAlloc cannot be leaked")
            }
        }
    }
    /// Hot-path accessor: a small match over the commonly used variants that the compiler always inlines, falling back to
    /// the full match (`size_full`) for the rest.  With every backend compiled in the full match has ~25 arms and is no
    /// longer inlined, which made this call a measurable cost in the command-queue polling loops (batch ops ~2x slower).
    #[inline(always)]
    #[allow(unreachable_patterns)]
    pub(crate) fn size(&self) -> usize {
        match self {
            CommAllocInner::Raw(_, sz) => *sz,
            CommAllocInner::LocalAlloc(inner_alloc) => inner_alloc.num_bytes(),
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => inner_alloc.num_bytes(),
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => inner_alloc.num_bytes(),
            CommAllocInner::ShmemAlloc(inner_alloc) => inner_alloc.num_bytes(),
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => inner_alloc.num_bytes(),
            _ => self.size_full(),
        }
    }

    /// Full match over every compiled-in backend; reached only for the less common variants (see `size`).
    #[cold]
    #[inline(never)]
    fn size_full(&self) -> usize {
        match self {
            CommAllocInner::Raw(_, size) => *size,
            CommAllocInner::LocalAlloc(inner_alloc) => inner_alloc.num_bytes(),
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => inner_alloc.num_bytes(),
            CommAllocInner::ShmemAlloc(inner_alloc) => inner_alloc.num_bytes(),
            CommAllocInner::ShmemExternAlloc(inner_alloc) => inner_alloc.num_bytes(),
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => inner_alloc.num_bytes(),
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => inner_alloc.num_bytes(),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => inner_alloc.num_bytes(),
        }
    }
    pub(crate) fn sub_alloc(&self, offset: usize, size: usize) -> CommAllocInner {
        trace!("sub_alloc offset: {} size: {}", offset, size);
        assert!(offset + size <= self.size());
        match self {
            CommAllocInner::Raw(addr, _) => CommAllocInner::Raw(*addr + offset, size),
            CommAllocInner::LocalAlloc(inner_alloc) => CommAllocInner::LocalAlloc(
                inner_alloc
                    .sub_alloc(offset, size)
                    .expect("Invalid sub allocation"),
            ),
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => CommAllocInner::ShmemDistEmuAlloc(
                inner_alloc
                    .sub_alloc(offset, size)
                    .expect("Invalid sub allocation"),
            ),
            CommAllocInner::ShmemAlloc(inner_alloc) => CommAllocInner::ShmemAlloc(
                inner_alloc
                    .sub_alloc(offset, size)
                    .expect("Invalid sub allocation"),
            ),
            CommAllocInner::ShmemExternAlloc(inner_alloc) => CommAllocInner::ShmemExternAlloc(
                inner_alloc
                    .sub_alloc(offset, size)
                    .expect("Invalid sub allocation"),
            ),
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                CommAllocInner::OneSidedShmemDistEmuAlloc(
                    inner_alloc
                        .sub_alloc(offset, size)
                        .expect("Invalid sub allocation"),
                )
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => CommAllocInner::OneSidedShmemAlloc(
                inner_alloc
                    .sub_alloc(offset, size)
                    .expect("Invalid sub allocation"),
            ),
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                CommAllocInner::LibfabricBasicAlloc(
                    inner_alloc
                        .sub_alloc(offset, size)
                        .expect("Invalid sub allocation"),
                )
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => CommAllocInner::LibfabricAlloc(
                inner_alloc
                    .sub_alloc(offset, size)
                    .expect("Invalid sub allocation"),
            ),
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                CommAllocInner::OneSidedLibfabricBasicAlloc(
                    inner_alloc
                        .sub_alloc(offset, size)
                        .expect("Invalid sub allocation"),
                )
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                CommAllocInner::OneSidedLibfabricAlloc(
                    inner_alloc
                        .sub_alloc(offset, size)
                        .expect("Invalid sub allocation"),
                )
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                CommAllocInner::LibfabricSafeBasicAlloc(
                    inner_alloc
                        .sub_alloc(offset, size)
                        .expect("Invalid sub allocation"),
                )
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                CommAllocInner::OneSidedLibfabricSafeBasicAlloc(
                    inner_alloc
                        .sub_alloc(offset, size)
                        .expect("Invalid sub allocation"),
                )
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => CommAllocInner::RofiCAlloc(
                inner_alloc
                    .sub_alloc(offset, size)
                    .expect("Invalid sub allocation"),
            ),
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => CommAllocInner::OneSidedRofiCAlloc(
                inner_alloc
                    .sub_alloc(offset, size)
                    .expect("Invalid sub allocation"),
            ),
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => CommAllocInner::UcxBasicAlloc(
                inner_alloc
                    .sub_alloc(offset, size)
                    .expect("Invalid sub allocation"),
            ),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => CommAllocInner::UcxAlloc(
                inner_alloc
                    .sub_alloc(offset, size)
                    .expect("Invalid sub allocation"),
            ),
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                CommAllocInner::OneSidedUcxBasicAlloc(
                    inner_alloc
                        .sub_alloc(offset, size)
                        .expect("Invalid sub allocation"),
                )
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => CommAllocInner::OneSidedUcxAlloc(
                inner_alloc
                    .sub_alloc(offset, size)
                    .expect("Invalid sub allocation"),
            ),
        }
    }
    pub(crate) fn contains(&self, addr: &usize) -> bool {
        let my_addr: usize = self.addr().into();
        my_addr <= *addr && *addr < my_addr + self.size()
    }

    pub(crate) fn wait(&self) {
        match self {
            CommAllocInner::Raw(_, _) => {}
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.wait();
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.wait();
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.wait();
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                inner_alloc.wait();
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.wait();
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                inner_alloc.wait();
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.wait();
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.wait();
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.alloc.wait();
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                inner_alloc.alloc.wait();
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc
                    .wait()
                    .expect("error waiting on libfabric alloc");
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc
                    .alloc
                    .wait()
                    .expect("error waiting on onesided libfabric alloc");
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.wait();
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.wait();
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                inner_alloc.alloc.wait();
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                inner_alloc.alloc.wait();
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.wait().expect("error waiting on rofi-c alloc");
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                inner_alloc
                    .alloc
                    .wait()
                    .expect("error waiting on onesided rofi-c alloc");
            }
        }
    }

    /// Wait for this PE's outstanding one-sided operations on the allocation, without waiting for collectives.  On the UCX
    /// backends this is the worker flush, on the libfabric backends the put and get counters; on every other backend it is
    /// the same as [`CommAllocInner::wait`].
    pub(crate) fn wait_rma(&self) {
        match self {
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => inner_alloc.wait_rma(),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => inner_alloc.wait_rma(),
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => inner_alloc.alloc.wait_rma(),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => inner_alloc.alloc.wait_rma(),
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => inner_alloc.wait_rma(),
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.alloc.wait_rma()
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => inner_alloc.wait_rma(),
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => inner_alloc.alloc.wait_rma(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => inner_alloc
                .wait_rma()
                .expect("error waiting on libfabric alloc"),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => inner_alloc
                .alloc
                .wait_rma()
                .expect("error waiting on onesided libfabric alloc"),
            _ => self.wait(),
        }
    }

    /// Wait for outstanding collectives that use the allocation.  Only the UCX backends track these separately (their
    /// [`CommAllocInner::wait_rma`] leaves them out); on every other backend collectives are covered by `wait` and this is a
    /// no-op.
    #[allow(dead_code)]
    pub(crate) fn wait_collectives(&self) {
        match self {
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => inner_alloc.wait_collectives(),
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => inner_alloc.wait_collectives(),
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                inner_alloc.alloc.wait_collectives()
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => inner_alloc.alloc.wait_collectives(),
            _ => {}
        }
    }
}

impl CommAllocRdma for CommAllocInner {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put(inner_alloc, scheduler, counters, src, pe, offset) }
            }
        }
    }
    unsafe fn put_blocking<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        src: T,
        pe: usize,
        offset: usize,
    ) {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_blocking(inner_alloc, scheduler, src, pe, offset) }
            }
        }
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        trace!("CommAllocInner::put_unmanaged called");
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_unmanaged(inner_alloc, src, pe, offset) }
            }
        }
    }
    unsafe fn put_flag_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        trace!("CommAllocInner::put_flag_unmanaged called");
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_flag_unmanaged(inner_alloc, src, pe, offset) }
            }
        }
    }
    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_buffer(inner_alloc, scheduler, counters, src, pe, offset)
                }
            }
        }
    }
    unsafe fn put_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_buffer_unmanaged(inner_alloc, src, pe, offset) }
            }
        }
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all(inner_alloc, scheduler, counters, src, offset) }
            }
        }
    }
    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize) {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_unmanaged(inner_alloc, src, offset) }
            }
        }
    }
    unsafe fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::put_all_buffer(inner_alloc, scheduler, counters, src, offset)
                }
            }
        }
    }
    unsafe fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::put_all_buffer_unmanaged(inner_alloc, src, offset) }
            }
        }
    }

    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get(inner_alloc, scheduler, counters, pe, offset) }
            }
        }
    }

    unsafe fn blocking_get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::blocking_get(inner_alloc, scheduler, pe, offset) }
            }
        }
    }

    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_buffer(inner_alloc, scheduler, counters, pe, offset, len)
                }
            }
        }
    }
    unsafe fn blocking_get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_buffer(inner_alloc, scheduler, pe, offset, len)
                }
            }
        }
    }
    unsafe fn get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::get_into_buffer(
                        inner_alloc,
                        scheduler,
                        counters,
                        pe,
                        offset,
                        dst,
                    )
                }
            }
        }
    }
    unsafe fn blocking_get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe {
                    CommAllocRdma::blocking_get_into_buffer(inner_alloc, scheduler, pe, offset, dst)
                }
            }
        }
    }
    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to
                // the backend allocation.
                unsafe { CommAllocRdma::get_into_buffer_unmanaged(inner_alloc, pe, offset, dst) }
            }
        }
    }
}

impl CommAllocAtomic for CommAllocInner {
    fn atomic_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_op(scheduler, counters, op, pe, offset)
            }
        }
    }
    fn atomic_op_blocking<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_op_blocking(scheduler, op, pe, offset)
            }
        }
    }
    fn atomic_op_unmanaged<T: Remote>(&self, op: AtomicOp<T>, pe: usize, offset: usize) {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_op_unmanaged(op, pe, offset)
            }
        }
    }
    fn atomic_op_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        offset: usize,
    ) -> AtomicOpHandle<T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all(scheduler, counters, op, offset)
            }
        }
    }
    fn atomic_op_all_unmanaged<T: Remote>(&self, op: AtomicOp<T>, offset: usize) {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_op_all_unmanaged(op, offset)
            }
        }
    }
    fn atomic_fetch_op<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> AtomicFetchOpHandle<T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            }
        }
    }
    fn atomic_fetch_op_blocking<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        op: AtomicOp<T>,
        pe: usize,
        offset: usize,
    ) -> T {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_fetch_op_blocking(scheduler, op, pe, offset)
            }
        }
    }
    fn atomic_compare_exchange<T: Remote + PartialEq>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        current: T,
        new: T,
        pe: usize,
        offset: usize,
    ) -> AtomicCompareExchangeOpHandle<T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange(scheduler, counters, current, new, pe, offset)
            }
        }
    }
    fn atomic_compare_exchange_blocking<T: Remote + PartialEq>(
        &self,
        scheduler: &Arc<Scheduler>,
        current: T,
        new: T,
        pe: usize,
        offset: usize,
    ) -> Result<T, T> {
        match self {
            CommAllocInner::Raw(_addr, _size) => {
                panic!("Raw allocation not supported")
            }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            CommAllocInner::ShmemExternAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            CommAllocInner::OneSidedShmemAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::OneSidedLibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::OneSidedLibfabricAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::OneSidedUcxAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::OneSidedRofiCAlloc(inner_alloc) => {
                inner_alloc.atomic_compare_exchange_blocking(scheduler, current, new, pe, offset)
            }
        }
    }
}

impl CommAllocCollectiveAllReduce for CommAllocInner {
    fn reduce_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        op: ReduceOp,
    ) -> CollectiveAllReduceOpHandle<T> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.reduce_all(scheduler, counters, index, len, op)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.reduce_all(scheduler, counters, index, len, op)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.reduce_all(scheduler, counters, index, len, op)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_all(scheduler, counters, index, len, op)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_all(scheduler, counters, index, len, op)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.reduce_all(scheduler, counters, index, len, op)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.reduce_all(scheduler, counters, index, len, op)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_all(scheduler, counters, index, len, op)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.reduce_all(scheduler, counters, index, len, op)
            }
            _ => {
                panic!(
                    "this memory region collective is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.reduce_all(scheduler, counters, index, len, op)
              // }

              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.reduce_all(scheduler, counters, index, len, op)
              // }
        }
    }
    fn reduce_all_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        op: ReduceOp,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllReduceIntoBufferOpHandle<T, B> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.reduce_all_into_buffer(scheduler, counters, index, len, op, buffer)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.reduce_all_into_buffer(scheduler, counters, index, len, op, buffer)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.reduce_all_into_buffer(scheduler, counters, index, len, op, buffer)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_all_into_buffer(scheduler, counters, index, len, op, buffer)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_all_into_buffer(scheduler, counters, index, len, op, buffer)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.reduce_all_into_buffer(scheduler, counters, index, len, op, buffer)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.reduce_all_into_buffer(scheduler, counters, index, len, op, buffer)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_all_into_buffer(scheduler, counters, index, len, op, buffer)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.reduce_all_into_buffer(scheduler, counters, index, len, op, buffer)
            }
            _ => {
                panic!(
                    "memory region collective `reduce_all` is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }

              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
    fn reduce_all_in_place<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_and_dst: LamellarBuffer<T, B>,
        op: ReduceOp,
    ) -> CollectiveAllReduceInPlaceOpHandle<T, B> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.reduce_all_in_place(scheduler, counters, src_and_dst, op)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.reduce_all_in_place(scheduler, counters, src_and_dst, op)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.reduce_all_in_place(scheduler, counters, src_and_dst, op)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_all_in_place(scheduler, counters, src_and_dst, op)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_all_in_place(scheduler, counters, src_and_dst, op)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.reduce_all_in_place(scheduler, counters, src_and_dst, op)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.reduce_all_in_place(scheduler, counters, src_and_dst, op)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_all_in_place(scheduler, counters, src_and_dst, op)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.reduce_all_in_place(scheduler, counters, src_and_dst, op)
            }
            _ => {
                panic!(
                    "this memory region collective is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }

              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::UcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
}

impl CommAllocCollectiveReduce for CommAllocInner {
    fn reduce<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveReduceOpHandle<T> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.reduce(scheduler, counters, op, index, len, root_pe)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.reduce(scheduler, counters, op, index, len, root_pe)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.reduce(scheduler, counters, op, index, len, root_pe)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.reduce(scheduler, counters, op, index, len, root_pe)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.reduce(scheduler, counters, op, index, len, root_pe)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.reduce(scheduler, counters, op, index, len, root_pe)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.reduce(scheduler, counters, op, index, len, root_pe)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.reduce(scheduler, counters, op, index, len, root_pe)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.reduce(scheduler, counters, op, index, len, root_pe)
            }
            _ => {
                panic!(
                    "this memory region collective is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
    fn reduce_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveReduceIntoBufferOpHandle<T, B> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.reduce_into_buffer(scheduler, counters, op, index, len, root_or_buffer)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.reduce_into_buffer(scheduler, counters, op, index, len, root_or_buffer)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.reduce_into_buffer(scheduler, counters, op, index, len, root_or_buffer)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_into_buffer(scheduler, counters, op, index, len, root_or_buffer)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_into_buffer(scheduler, counters, op, index, len, root_or_buffer)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.reduce_into_buffer(scheduler, counters, op, index, len, root_or_buffer)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.reduce_into_buffer(scheduler, counters, op, index, len, root_or_buffer)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_into_buffer(scheduler, counters, op, index, len, root_or_buffer)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.reduce_into_buffer(scheduler, counters, op, index, len, root_or_buffer)
            }
            _ => {
                panic!(
                    "this memory region collective is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }

              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
    // fn reduce_in_place<T: Remote> ( // TODO: FIX
    //     &self,
    //     scheduler: &Arc<Scheduler>,
    //     counters: Option<Arc<[Arc<AMCounters>]>>,
    //     op: ReduceOp,
    //     root_pe: usize,
    // ) -> CollectiveReduceInPlaceOpHandle<T> {
    //     match self {
    //         // CommAllocInner::Raw(_addr, _size) => {
    //         //     panic!("Raw allocation not supported")
    //         // }
    //         // CommAllocInner::LocalAlloc(inner_alloc) => {
    //         //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
    //         // }
    //         // CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
    //         //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
    //         // }
    //         // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
    //         //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
    //         // }
    //         #[cfg(feature = "enable-libfabric-safe-basic")]
    //         CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
    //             inner_alloc.reduce_in_place(scheduler, counters, op, root_pe)
    //         }
    //         _ => {
    //             panic!("Collective reduce not supported for this CommAlloc type")
    //         }
    //         // #[cfg(feature = "enable-libfabric-safe-basic")]
    //         // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
    //         //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
    //         // }
    //         // #[cfg(feature = "enable-ucx-basic")]
    //         // CommAllocInner::UcxBasicAlloc(inner_alloc) => {
    //         //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
    //         // }
    //         // #[cfg(feature = "enable-ucx-basic")]
    //         // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
    //         //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
    //         // }
    //     }
    // }
}

impl CommAllocCollectiveAllGather for CommAllocInner {
    fn gather_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllGatherOpHandle<T> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.gather_all(scheduler, counters, index, len)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.gather_all(scheduler, counters, index, len)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.gather_all(scheduler, counters, index, len)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.gather_all(scheduler, counters, index, len)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.gather_all(scheduler, counters, index, len)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.gather_all(scheduler, counters, index, len)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.gather_all(scheduler, counters, index, len)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.gather_all(scheduler, counters, index, len)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.gather_all(scheduler, counters, index, len)
            }
            _ => {
                panic!(
                    "this memory region collective is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
    fn gather_all_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllGatherIntoBufferOpHandle<T, B> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.gather_all_into_buffer(scheduler, counters, index, len, buffer)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.gather_all_into_buffer(scheduler, counters, index, len, buffer)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.gather_all_into_buffer(scheduler, counters, index, len, buffer)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.gather_all_into_buffer(scheduler, counters, index, len, buffer)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.gather_all_into_buffer(scheduler, counters, index, len, buffer)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.gather_all_into_buffer(scheduler, counters, index, len, buffer)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.gather_all_into_buffer(scheduler, counters, index, len, buffer)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.gather_all_into_buffer(scheduler, counters, index, len, buffer)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.gather_all_into_buffer(scheduler, counters, index, len, buffer)
            }
            _ => {
                panic!(
                    "this memory region collective is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
}

impl CommAllocCollectiveGather for CommAllocInner {
    fn gather<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        root_pe: usize,
    ) -> CollectiveGatherOpHandle<T> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.gather(scheduler, counters, index, len, root_pe)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.gather(scheduler, counters, index, len, root_pe)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.gather(scheduler, counters, index, len, root_pe)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.gather(scheduler, counters, index, len, root_pe)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.gather(scheduler, counters, index, len, root_pe)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.gather(scheduler, counters, index, len, root_pe)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.gather(scheduler, counters, index, len, root_pe)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.gather(scheduler, counters, index, len, root_pe)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.gather(scheduler, counters, index, len, root_pe)
            }
            _ => {
                panic!(
                    "memory region collective `gather` is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
    fn gather_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        root_or_buffer: RootOrLamellarBuffer<T, B>,
    ) -> CollectiveGatherIntoBufferOpHandle<T, B> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.gather_into_buffer(scheduler, counters, index, len, root_or_buffer)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.gather_into_buffer(scheduler, counters, index, len, root_or_buffer)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.gather_into_buffer(scheduler, counters, index, len, root_or_buffer)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.gather_into_buffer(scheduler, counters, index, len, root_or_buffer)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.gather_into_buffer(scheduler, counters, index, len, root_or_buffer)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.gather_into_buffer(scheduler, counters, index, len, root_or_buffer)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.gather_into_buffer(scheduler, counters, index, len, root_or_buffer)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.gather_into_buffer(scheduler, counters, index, len, root_or_buffer)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.gather_into_buffer(scheduler, counters, index, len, root_or_buffer)
            }
            _ => {
                panic!(
                    "memory region collective `gather` is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }

              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
}

impl CommAllocCollectiveAllToAll for CommAllocInner {
    fn alltoall<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
    ) -> CollectiveAllToAllOpHandle<T> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.alltoall(scheduler, counters, index, len)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.alltoall(scheduler, counters, index, len)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.alltoall(scheduler, counters, index, len)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.alltoall(scheduler, counters, index, len)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.alltoall(scheduler, counters, index, len)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.alltoall(scheduler, counters, index, len)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.alltoall(scheduler, counters, index, len)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.alltoall(scheduler, counters, index, len)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.alltoall(scheduler, counters, index, len)
            }
            _ => {
                panic!(
                    "this memory region collective is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }

              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
    fn alltoall_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveAllToAllIntoBufferOpHandle<T, B> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.alltoall_into_buffer(scheduler, counters, index, len, buffer)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.alltoall_into_buffer(scheduler, counters, index, len, buffer)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.alltoall_into_buffer(scheduler, counters, index, len, buffer)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.alltoall_into_buffer(scheduler, counters, index, len, buffer)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.alltoall_into_buffer(scheduler, counters, index, len, buffer)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.alltoall_into_buffer(scheduler, counters, index, len, buffer)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.alltoall_into_buffer(scheduler, counters, index, len, buffer)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.alltoall_into_buffer(scheduler, counters, index, len, buffer)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.alltoall_into_buffer(scheduler, counters, index, len, buffer)
            }
            _ => {
                panic!(
                    "this memory region collective is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            }
        }
    }
}

impl CommAllocCollectiveBroadcast for CommAllocInner {
    fn broadcast<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_root_pe: BroadcastInput,
        len: usize,
    ) -> CollectiveBroadcastOpHandle<T> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.broadcast(scheduler, counters, src_or_root_pe, len)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.broadcast(scheduler, counters, src_or_root_pe, len)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.broadcast(scheduler, counters, src_or_root_pe, len)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.broadcast(scheduler, counters, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.broadcast(scheduler, counters, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.broadcast(scheduler, counters, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.broadcast(scheduler, counters, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.broadcast(scheduler, counters, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.broadcast(scheduler, counters, src_or_root_pe, len)
            }
            _ => {
                panic!(
                    "memory region collective `broadcast` is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
    fn broadcast_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        root_or_buffer: RootSrcOrLamellarBuffer<T, B>,
        len: usize,
    ) -> CollectiveBroadcastIntoBufferOpHandle<T, B> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.broadcast_into_buffer(scheduler, counters, root_or_buffer, len)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.broadcast_into_buffer(scheduler, counters, root_or_buffer, len)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.broadcast_into_buffer(scheduler, counters, root_or_buffer, len)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.broadcast_into_buffer(scheduler, counters, root_or_buffer, len)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.broadcast_into_buffer(scheduler, counters, root_or_buffer, len)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.broadcast_into_buffer(scheduler, counters, root_or_buffer, len)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.broadcast_into_buffer(scheduler, counters, root_or_buffer, len)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.broadcast_into_buffer(scheduler, counters, root_or_buffer, len)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.broadcast_into_buffer(scheduler, counters, root_or_buffer, len)
            }
            _ => {
                panic!(
                    "memory region collective `broadcast` is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
}

impl CommAllocCollectiveScatter for CommAllocInner {
    fn scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterOpHandle<T> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.scatter(scheduler, counters, src_or_root_pe, len)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.scatter(scheduler, counters, src_or_root_pe, len)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.scatter(scheduler, counters, src_or_root_pe, len)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.scatter(scheduler, counters, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.scatter(scheduler, counters, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.scatter(scheduler, counters, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.scatter(scheduler, counters, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.scatter(scheduler, counters, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.scatter(scheduler, counters, src_or_root_pe, len)
            }
            _ => {
                panic!(
                    "memory region collective `scatter` is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }

              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
    fn scatter_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        buf: LamellarBuffer<T, B>,
        src_or_root_pe: ScatterInput,
        len: usize,
    ) -> CollectiveScatterIntoBufferOpHandle<T, B> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.scatter_into_buffer(scheduler, counters, buf, src_or_root_pe, len)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.scatter_into_buffer(scheduler, counters, buf, src_or_root_pe, len)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.scatter_into_buffer(scheduler, counters, buf, src_or_root_pe, len)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.scatter_into_buffer(scheduler, counters, buf, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.scatter_into_buffer(scheduler, counters, buf, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.scatter_into_buffer(scheduler, counters, buf, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.scatter_into_buffer(scheduler, counters, buf, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.scatter_into_buffer(scheduler, counters, buf, src_or_root_pe, len)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.scatter_into_buffer(scheduler, counters, buf, src_or_root_pe, len)
            }
            _ => {
                panic!(
                    "memory region collective `scatter` is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
}

impl CommAllocCollectiveReduceScatter for CommAllocInner {
    fn reduce_scatter<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
    ) -> CollectiveReduceScatterOpHandle<T> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter(scheduler, counters, op, index, len)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter(scheduler, counters, op, index, len)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter(scheduler, counters, op, index, len)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter(scheduler, counters, op, index, len)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter(scheduler, counters, op, index, len)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter(scheduler, counters, op, index, len)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter(scheduler, counters, op, index, len)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter(scheduler, counters, op, index, len)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter(scheduler, counters, op, index, len)
            }
            _ => {
                panic!(
                    "memory region collective `reduce_scatter` is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
    fn reduce_scatter_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        op: ReduceOp,
        index: usize,
        len: usize,
        buffer: LamellarBuffer<T, B>,
    ) -> CollectiveReduceScatterIntoBufferOpHandle<T, B> {
        match self {
            // CommAllocInner::Raw(_addr, _size) => {
            //     panic!("Raw allocation not supported")
            // }
            CommAllocInner::LocalAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter_into_buffer(scheduler, counters, op, index, len, buffer)
            }
            CommAllocInner::ShmemDistEmuAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter_into_buffer(scheduler, counters, op, index, len, buffer)
            }
            CommAllocInner::ShmemAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter_into_buffer(scheduler, counters, op, index, len, buffer)
            }
            CommAllocInner::ShmemExternAlloc(_inner_alloc) => {
                panic!("collective operations are not supported on externally registered memory")
            }
            // CommAllocInner::OneSidedShmemDistEmuAlloc(inner_alloc) => {
            //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
            // }
            #[cfg(feature = "enable-libfabric-safe-basic")]
            CommAllocInner::LibfabricSafeBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter_into_buffer(scheduler, counters, op, index, len, buffer)
            }
            #[cfg(feature = "enable-ucx-basic")]
            CommAllocInner::UcxBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter_into_buffer(scheduler, counters, op, index, len, buffer)
            }
            #[cfg(feature = "enable-ucx")]
            CommAllocInner::UcxAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter_into_buffer(scheduler, counters, op, index, len, buffer)
            }
            #[cfg(feature = "enable-libfabric")]
            CommAllocInner::LibfabricAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter_into_buffer(scheduler, counters, op, index, len, buffer)
            }
            #[cfg(feature = "enable-libfabric-basic")]
            CommAllocInner::LibfabricBasicAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter_into_buffer(scheduler, counters, op, index, len, buffer)
            }
            #[cfg(feature = "enable-rofi-c")]
            CommAllocInner::RofiCAlloc(inner_alloc) => {
                inner_alloc.reduce_scatter_into_buffer(scheduler, counters, op, index, len, buffer)
            }
            _ => {
                panic!(
                    "memory region collective `reduce_scatter` is not supported by this lamellae's allocations (e.g. rofi_c); use the array collectives, which fall back to a put/get implementation"
                )
            } // #[cfg(feature = "enable-libfabric-safe-basic")]
              // #[cfg(feature = "enable-libfabric-safe-basic")]
              // CommAllocInner::OneSidedLibfabricSafeBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
              // #[cfg(feature = "enable-ucx-basic")]
              // CommAllocInner::OneSidedUcxBasicAlloc(inner_alloc) => {
              //     inner_alloc.atomic_fetch_op(scheduler, counters, op, pe, offset)
              // }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CommAlloc {
    pub(crate) inner_alloc: Arc<CommAllocInner>,
    // pub(crate) alloc_type: CommAllocType,
}

impl CommAlloc {
    //#[tracing::instrument(skip(self), level = "debug")]
    pub(crate) fn as_comm_slice<T>(&self) -> CommSlice<T> {
        CommSlice {
            inner_alloc: Arc::clone(&self.inner_alloc),
            _phantom: std::marker::PhantomData,
        }
    }
    //#[tracing::instrument(level = "debug")]
    pub(crate) fn comm_slice_at_byte_offset<T>(
        &self,
        offset: usize,
        num_elems: usize,
    ) -> CommSlice<T> {
        trace!(
            "{:?} offset: {}  num_elems: {} bytes: {}",
            self,
            offset,
            num_elems,
            num_elems * std::mem::size_of::<T>()
        );
        assert!(offset + num_elems * std::mem::size_of::<T>() <= self.num_bytes());
        CommSlice {
            inner_alloc: Arc::new(
                self.inner_alloc
                    .sub_alloc(offset, num_elems * std::mem::size_of::<T>()),
            ),
            _phantom: std::marker::PhantomData,
        }
    }

    pub(crate) unsafe fn as_ptr<T>(&self) -> *const T {
        self.inner_alloc.addr().as_ptr::<T>()
    }
    pub(crate) unsafe fn as_mut_ptr<T>(&self) -> *mut T {
        self.inner_alloc.addr().as_mut_ptr::<T>()
    }
    // pub(crate) unsafe fn as_ref<T>(&self) -> Option<&T> {
    //     self.as_ptr::<T>().as_ref()
    // }
    pub(crate) fn comm_addr(&self) -> CommAllocAddr {
        self.inner_alloc.addr()
    }
    pub(crate) fn num_bytes(&self) -> usize {
        self.inner_alloc.size()
    }

    // For Allocs that have been created using rt_alloc, this functions
    // will consume the CommAlloc and return the underlying address
    // and prevent the memory from being freed when the CommAlloc is dropped (if it was the last reference)
    // if the CommAlloc was allocated directly from the fabric then None is returned
    // since we cannot guarantee the memory will remain valid
    pub(crate) fn leak(self) -> Option<CommAllocAddr> {
        (*self.inner_alloc).clone().leak()
    }
    pub(crate) fn sub_alloc(&self, offset: usize, size: usize) -> CommAlloc {
        CommAlloc {
            inner_alloc: Arc::new(self.inner_alloc.sub_alloc(offset, size)),
            // alloc_type: self.alloc_type,
        }
    }
}

impl CommAllocRdma for CommAlloc {
    unsafe fn put<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe { self.inner_alloc.put(scheduler, counters, src, pe, offset) }
    }
    unsafe fn put_blocking<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        src: T,
        pe: usize,
        offset: usize,
    ) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe { self.inner_alloc.put_blocking(scheduler, src, pe, offset) }
    }
    unsafe fn put_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe { self.inner_alloc.put_unmanaged(src, pe, offset) }
    }
    unsafe fn put_flag_unmanaged<T: Remote>(&self, src: T, pe: usize, offset: usize) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe { self.inner_alloc.put_flag_unmanaged(src, pe, offset) }
    }
    unsafe fn put_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe {
            self.inner_alloc
                .put_buffer(scheduler, counters, src, pe, offset)
        }
    }
    unsafe fn put_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        pe: usize,
        offset: usize,
    ) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe { self.inner_alloc.put_buffer_unmanaged(src, pe, offset) }
    }
    unsafe fn put_all<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: T,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe { self.inner_alloc.put_all(scheduler, counters, src, offset) }
    }
    unsafe fn put_all_unmanaged<T: Remote>(&self, src: T, offset: usize) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe { self.inner_alloc.put_all_unmanaged(src, offset) }
    }
    unsafe fn put_all_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) -> RdmaHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe {
            self.inner_alloc
                .put_all_buffer(scheduler, counters, src, offset)
        }
    }
    unsafe fn put_all_buffer_unmanaged<T: Remote>(
        &self,
        src: impl Into<MemregionRdmaInputInner<T>>,
        offset: usize,
    ) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe { self.inner_alloc.put_all_buffer_unmanaged(src, offset) }
    }
    unsafe fn get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
    ) -> RdmaGetHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe { self.inner_alloc.get(scheduler, counters, pe, offset) }
    }
    unsafe fn blocking_get<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
    ) -> T {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe { self.inner_alloc.blocking_get(scheduler, pe, offset) }
    }
    unsafe fn get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> RdmaGetBufferHandle<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe {
            self.inner_alloc
                .get_buffer(scheduler, counters, pe, offset, len)
        }
    }
    unsafe fn blocking_get_buffer<T: Remote>(
        &self,
        scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        len: usize,
    ) -> Vec<T> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe {
            self.inner_alloc
                .blocking_get_buffer(scheduler, pe, offset, len)
        }
    }
    unsafe fn get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        counters: Option<Arc<[Arc<AMCounters>]>>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) -> RdmaGetIntoBufferHandle<T, B> {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe {
            self.inner_alloc
                .get_into_buffer(scheduler, counters, pe, offset, dst)
        }
    }
    unsafe fn blocking_get_into_buffer<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        scheduler: &Arc<Scheduler>,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe {
            self.inner_alloc
                .blocking_get_into_buffer(scheduler, pe, offset, dst)
        }
    }
    unsafe fn get_into_buffer_unmanaged<T: Remote, B: AsLamellarBuffer<T>>(
        &self,
        pe: usize,
        offset: usize,
        dst: LamellarBuffer<T, B>,
    ) {
        // SAFETY: forwards this method's `CommAllocRdma` contract (same `pe`, `offset` and data) unchanged to the
        // backend allocation.
        unsafe { self.inner_alloc.get_into_buffer_unmanaged(pe, offset, dst) }
    }
}

// #[allow(dead_code)]
// #[derive(Debug, Copy, Clone, Eq, PartialEq, PartialOrd, Ord)]
// pub(crate) enum CommAllocType {
//     RtHeap,
//     Fabric,
//     Remote,
// }
// unsafe impl Send for CommAllocType {}
// unsafe impl Sync for CommAllocType {}

#[repr(C)]
#[derive(
    Copy,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    zerocopy::IntoBytes,
    zerocopy::TryFromBytes,
    zerocopy::KnownLayout,
    zerocopy::Immutable,
)]
pub(crate) struct CommAllocAddr(pub(crate) usize);

impl std::ops::Add for CommAllocAddr {
    type Output = CommAllocAddr;
    fn add(self, rhs: CommAllocAddr) -> CommAllocAddr {
        CommAllocAddr(self.0 + rhs.0)
    }
}

impl std::ops::Sub for CommAllocAddr {
    type Output = CommAllocAddr;
    fn sub(self, rhs: CommAllocAddr) -> CommAllocAddr {
        CommAllocAddr(self.0 - rhs.0)
    }
}

impl Into<usize> for &CommAllocAddr {
    fn into(self) -> usize {
        self.0
    }
}

impl Into<usize> for CommAllocAddr {
    fn into(self) -> usize {
        self.0
    }
}

impl Into<CommAllocAddr> for usize {
    fn into(self) -> CommAllocAddr {
        CommAllocAddr(self)
    }
}

impl std::ops::Deref for CommAllocAddr {
    type Target = usize;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::fmt::Debug for CommAllocAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:x}", self.0)
    }
}

impl std::fmt::LowerHex for CommAllocAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:x}", self.0)
    }
}
// unsafe impl Send for CommAllocAddr {}
// unsafe impl Sync for CommAllocAddr {}

impl CommAllocAddr {
    /// The address as a pointer. Creating it is safe; every use of it is not, and those sites carry the SAFETY argument.
    pub(crate) fn as_ptr<T>(&self) -> *const T {
        self.0 as *const T
    }
    /// The address as a mutable pointer. Creating it is safe; every use of it is not, and those sites carry the SAFETY
    /// argument.
    pub(crate) fn as_mut_ptr<T>(&self) -> *mut T {
        self.0 as *mut T
    }

    // pub(crate) unsafe fn as_mut<T>(&self) -> Option<&mut T> {
    //     self.as_mut_ptr::<T>().as_mut()
    // }
}

impl std::ops::Add<usize> for CommAllocAddr {
    type Output = CommAllocAddr;
    fn add(self, rhs: usize) -> Self::Output {
        CommAllocAddr(self.0 + rhs)
    }
}
impl std::ops::Add<usize> for &CommAllocAddr {
    type Output = CommAllocAddr;
    fn add(self, rhs: usize) -> Self::Output {
        CommAllocAddr(self.0 + rhs)
    }
}

impl std::ops::Sub<usize> for CommAllocAddr {
    type Output = CommAllocAddr;
    fn sub(self, rhs: usize) -> Self::Output {
        CommAllocAddr(self.0 - rhs)
    }
}
impl std::ops::Sub<usize> for &CommAllocAddr {
    type Output = CommAllocAddr;
    fn sub(self, rhs: usize) -> Self::Output {
        CommAllocAddr(self.0 - rhs)
    }
}

impl std::convert::AsRef<CommAllocAddr> for CommAllocAddr {
    fn as_ref(&self) -> &CommAllocAddr {
        self
    }
}

impl std::convert::AsRef<usize> for CommAllocAddr {
    fn as_ref(&self) -> &usize {
        &self.0
    }
}
