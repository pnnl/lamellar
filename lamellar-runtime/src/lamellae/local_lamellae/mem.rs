use core::panic;
use std::sync::Arc;

use tracing::trace;

use crate::lamellae::{
    AllocError, CommAlloc, CommAllocAddr, CommAllocInner,
    comm::{CommMem, error::AllocResult},
    local_lamellae::comm::LocalAlloc,
};

use super::{AllocationType, comm::LocalComm};

/// Allocate `layout` from the global allocator. A zero size is rounded up to one byte (`alloc` with a zero size is
/// UB, and every allocation needs a distinct address for the lookup tables). The local backend never frees its
/// allocations; a future `free` must deallocate with the rounded layout, not `layout`.
fn alloc_bytes(layout: std::alloc::Layout) -> AllocResult<*mut u8> {
    let real = std::alloc::Layout::from_size_align(layout.size().max(1), layout.align())
        .expect("rounding a valid layout up to one byte stays valid");
    // SAFETY: `real` has a non-zero size.
    let ptr = unsafe { std::alloc::alloc(real) };
    if ptr.is_null() {
        return Err(AllocError::OutOfMemoryError(layout.size()));
    }
    Ok(ptr)
}

impl CommMem for LocalComm {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn alloc(
        &self,
        size: usize,
        _alloc_type: AllocationType,
        align: usize,
    ) -> AllocResult<CommAlloc> {
        let layout = std::alloc::Layout::from_size_align(size, align).unwrap();
        let data_ptr = alloc_bytes(layout)?;
        let data_addr = data_ptr as usize;
        let alloc = Arc::new(LocalAlloc {
            ptr: data_ptr.cast::<u8>(),
            layout,
        });
        let mut allocs = self.allocs.lock();
        allocs.insert(data_addr, alloc.clone());
        trace!("new alloc: {:?} {}", alloc.ptr, alloc.layout.size());
        Ok(CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::LocalAlloc(alloc)),
            // alloc_type: CommAllocType::Fabric,
        })
    }

    /// The local backend has one PE and plain memory, so caller-owned memory is already reachable: wrap it (never freed here).
    fn register_external(&self, ptr: *mut u8, len: usize) -> AllocResult<CommAlloc> {
        let layout = std::alloc::Layout::from_size_align(len, 1).unwrap();
        let alloc = Arc::new(LocalAlloc { ptr, layout });
        self.allocs.lock().insert(ptr as usize, alloc.clone());
        Ok(CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::LocalAlloc(alloc)),
        })
    }

    // //#[tracing::instrument(skip_all, level = "debug")]
    // fn free(&self, alloc: CommAlloc) {
    //     assert!(alloc.alloc_type == CommAllocType::Fabric);
    //     let mut allocs = self.allocs.lock();
    //     if let Some(data_ptr) = allocs.remove(&alloc.comm_addr().into()) {
    //         trace!("freeing alloc: {:x}", alloc.comm_addr());
    //         unsafe {
    //             std::alloc::dealloc(data_ptr.ptr, data_ptr.layout);
    //         };
    //     }
    // }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn rt_alloc(&self, size: usize, align: usize) -> AllocResult<CommAlloc> {
        let layout = std::alloc::Layout::from_size_align(size, align).unwrap();
        let data_ptr = alloc_bytes(layout)?;
        let data_addr = data_ptr as usize;
        let alloc = Arc::new(LocalAlloc {
            ptr: data_ptr,
            layout,
        });
        let mut allocs = self.heap_allocs.lock();
        allocs.insert(data_addr, alloc.clone());
        trace!("new rt alloc: {:x} {}", data_addr, size);
        Ok(CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::LocalAlloc(alloc)),
            // alloc_type: CommAllocType::RtHeap,
        })
    }

    fn rt_check_alloc(&self, _size: usize, _align: usize) -> bool {
        true
    }

    // //#[tracing::instrument(skip_all, level = "debug")]
    // fn rt_free(&self, alloc: CommAlloc) {
    //     assert!(alloc.alloc_type == CommAllocType::RtHeap);
    //     let mut allocs = self.heap_allocs.lock();
    //     if let Some(data_ptr) = allocs.remove(&alloc.comm_addr().into()) {
    //         trace!("freeing alloc: {:x}", alloc.comm_addr());
    //         unsafe {
    //             std::alloc::dealloc(data_ptr.ptr, data_ptr.layout);
    //         };
    //     }
    // }

    fn mem_occupied(&self) -> usize {
        let mut occupied = 0;
        let allocs = self.allocs.lock();
        for alloc in allocs.iter() {
            occupied += alloc.1.layout.size();
        }
        occupied
    }

    fn alloc_pool(&self, _min_size: usize) {
        self.print_pools();
        panic!("should never alloc a pool in local")
    }
    fn num_pool_allocs(&self) -> usize {
        1
    }

    fn print_pools(&self) {
        println!("no pools in local")
    }

    fn local_addr(&self, _remote_pe: usize, remote_addr: usize) -> CommAllocAddr {
        CommAllocAddr(remote_addr)
    }

    fn one_sided_alloc_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
        num_bytes: usize,
    ) -> CommAlloc {
        let (alloc, offset) =
            self.local_alloc_and_offset_from_remote_pe_and_addr(remote_pe, remote_addr);
        assert!(
            offset + num_bytes <= alloc.num_bytes(),
            "one sided alloc from remote pe and addr requested num_bytes: {} exceeds local alloc size: {}",
            num_bytes,
            alloc.num_bytes() - offset
        );
        alloc.sub_alloc(offset, num_bytes)
    }

    fn local_alloc_and_offset_from_remote_pe_and_addr(
        &self,
        _remote_pe: usize,
        remote_addr: usize,
    ) -> (CommAlloc, usize) {
        let allocs = self.allocs.lock();
        for (_addr, alloc) in allocs.iter() {
            if alloc.start() <= remote_addr && remote_addr < alloc.start() + alloc.num_bytes() {
                return (alloc.clone().into(), remote_addr - alloc.start());
            }
        }
        let allocs = self.heap_allocs.lock();
        for (_addr, alloc) in allocs.iter() {
            if alloc.start() <= remote_addr && remote_addr < alloc.start() + alloc.num_bytes() {
                return (alloc.clone().into(), remote_addr - alloc.start());
            }
        }
        panic!(
            "failed to find local alloc for remote addr: {}",
            remote_addr
        );
    }

    fn local_rt_alloc_from_local_addr(&self, addr: usize) -> AllocResult<CommAlloc> {
        let allocs = self.heap_allocs.lock();
        for (_addr, alloc) in allocs.iter() {
            if alloc.start() <= addr && addr < alloc.start() + alloc.num_bytes() {
                return Ok(CommAlloc {
                    inner_alloc: Arc::new(CommAllocInner::LocalAlloc(alloc.clone())),
                    // alloc_type: CommAllocType::RtHeap,
                });
            }
        }
        Err(AllocError::LocalNotFound(CommAllocAddr(addr)))
    }

    fn remote_addr(&self, _pe: usize, local_addr: usize) -> CommAllocAddr {
        CommAllocAddr(local_addr)
    }

    fn get_alloc_cloned(&self, addr: CommAllocAddr) -> AllocResult<CommAlloc> {
        let allocs = self.allocs.lock();
        if let Some(alloc) = allocs.get(&addr.0) {
            return Ok(CommAlloc {
                inner_alloc: Arc::new(CommAllocInner::LocalAlloc(alloc.clone())),
                // alloc_type: CommAllocType::Fabric,
            });
        }
        let allocs = self.heap_allocs.lock();
        if let Some(alloc) = allocs.get(&addr.0) {
            return Ok(CommAlloc {
                inner_alloc: Arc::new(CommAllocInner::LocalAlloc(alloc.clone())),
                // alloc_type: CommAllocType::RtHeap,
            });
        }
        Err(AllocError::LocalNotFound(addr))
    }
}
