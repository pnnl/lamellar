use core::panic;
use std::sync::Arc;

use tracing::trace;

use crate::lamellae::{
    AllocError, CommAlloc, CommAllocAddr, CommAllocInner,
    comm::{CommMem, error::AllocResult},
    local_lamellae::comm::{AllocEntry, AllocOwner, AllocTable, LocalAlloc},
};

use super::{AllocationType, comm::LocalComm};

/// Allocate `layout` from the global allocator and enter it in `table`. A zero size is rounded up to one byte
/// (`alloc` with a zero size is UB, and every allocation needs a distinct address for the lookup tables); the
/// allocation keeps that rounded layout and deallocates with it when its last handle goes away (T-16: the local
/// backend used to leak every allocation).
fn alloc_in(table: &AllocTable, layout: std::alloc::Layout) -> AllocResult<Arc<LocalAlloc>> {
    let real = std::alloc::Layout::from_size_align(layout.size().max(1), layout.align())
        .expect("rounding a valid layout up to one byte stays valid");
    // SAFETY: `real` has a non-zero size.
    let ptr = unsafe { std::alloc::alloc(real) };
    if ptr.is_null() {
        return Err(AllocError::OutOfMemoryError(layout.size()));
    }
    let alloc = Arc::new(LocalAlloc {
        ptr,
        layout,
        owner: AllocOwner::Owned {
            real,
            table: table.clone(),
        },
    });
    table.lock().insert(ptr as usize, AllocEntry::new(&alloc));
    Ok(alloc)
}

/// The live allocation in `table` that contains `addr`, if any. Only the match is upgraded, and it is returned, so no
/// handle is dropped under the lock.
fn find_containing(table: &AllocTable, addr: usize) -> Option<(Arc<LocalAlloc>, usize)> {
    let table = table.lock();
    table
        .iter()
        .filter(|(start, entry)| entry.contains(**start, addr))
        .find_map(|(start, entry)| entry.alloc.upgrade().map(|a| (a, addr - start)))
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
        let alloc = alloc_in(&self.allocs, layout)?;
        trace!("new alloc: {:?} {}", alloc.ptr, alloc.layout.size());
        Ok(CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::LocalAlloc(alloc)),
            // alloc_type: CommAllocType::Fabric,
        })
    }

    /// The local backend has one PE and plain memory, so caller-owned memory is already reachable: wrap it (never freed here).
    fn register_external(&self, ptr: *mut u8, len: usize) -> AllocResult<CommAlloc> {
        let layout = std::alloc::Layout::from_size_align(len, 1).unwrap();
        let alloc = Arc::new(LocalAlloc {
            ptr,
            layout,
            owner: AllocOwner::External {
                table: self.allocs.clone(),
            },
        });
        self.allocs
            .lock()
            .insert(ptr as usize, AllocEntry::new(&alloc));
        Ok(CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::LocalAlloc(alloc)),
        })
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn rt_alloc(&self, size: usize, align: usize) -> AllocResult<CommAlloc> {
        let layout = std::alloc::Layout::from_size_align(size, align).unwrap();
        let alloc = alloc_in(&self.heap_allocs, layout)?;
        trace!("new rt alloc: {:x} {}", alloc.start(), size);
        Ok(CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::LocalAlloc(alloc)),
            // alloc_type: CommAllocType::RtHeap,
        })
    }

    fn rt_check_alloc(&self, _size: usize, _align: usize) -> bool {
        true
    }

    fn mem_occupied(&self) -> usize {
        // live entries only: a dead one is about to be removed by its `Drop`
        let allocs = self.allocs.lock();
        allocs
            .values()
            .filter(|entry| entry.alloc.strong_count() > 0)
            .map(|entry| entry.size)
            .sum()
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
        if let Some((alloc, offset)) = find_containing(&self.allocs, remote_addr)
            .or_else(|| find_containing(&self.heap_allocs, remote_addr))
        {
            return (alloc.into(), offset);
        }
        panic!(
            "failed to find local alloc for remote addr: {}",
            remote_addr
        );
    }

    fn local_rt_alloc_from_local_addr(&self, addr: usize) -> AllocResult<CommAlloc> {
        match find_containing(&self.heap_allocs, addr) {
            Some((alloc, _)) => Ok(alloc.into()),
            None => Err(AllocError::LocalNotFound(CommAllocAddr(addr))),
        }
    }

    fn remote_addr(&self, _pe: usize, local_addr: usize) -> CommAllocAddr {
        CommAllocAddr(local_addr)
    }

    fn get_alloc_cloned(&self, addr: CommAllocAddr) -> AllocResult<CommAlloc> {
        // upgrade under each lock and return the handle, so none is dropped under a lock
        let get = |table: &AllocTable| table.lock().get(&addr.0).and_then(|e| e.alloc.upgrade());
        match get(&self.allocs).or_else(|| get(&self.heap_allocs)) {
            Some(alloc) => Ok(alloc.into()),
            None => Err(AllocError::LocalNotFound(addr)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_len(table: &AllocTable) -> usize {
        table.lock().len()
    }

    /// Resident set size in bytes (Linux; `None` elsewhere or under miri).
    fn rss_bytes() -> Option<usize> {
        if cfg!(miri) {
            return None;
        }
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: usize = statm.split_whitespace().nth(1)?.parse().ok()?;
        Some(pages * 4096)
    }

    /// T-16: every `alloc`/`rt_alloc` is freed when its last handle goes away, with the rounded layout (zero sizes
    /// included), so repeated alloc/free keeps the tables empty and the resident set bounded.
    #[test]
    fn repeated_alloc_free_is_bounded() {
        let comm = LocalComm::new();
        // 128 x 16 MiB, every page touched: 2 GiB resident if the allocations leaked
        let (iters, size) = if cfg!(miri) {
            (16, 4096)
        } else {
            (128, 16 << 20)
        };
        let before = rss_bytes();
        for i in 0..iters {
            let a = comm.alloc(size, AllocationType::Global, 64).expect("alloc");
            let r = comm.rt_alloc(size, 8).expect("rt_alloc");
            let z = comm
                .alloc(0, AllocationType::Local, 1)
                .expect("zero-size alloc");
            for alloc in [&a, &r] {
                // SAFETY: the allocation is `size` bytes, owned here, and nothing else accesses it.
                unsafe { std::ptr::write_bytes(alloc.comm_addr().0 as *mut u8, i as u8, size) };
            }
            assert_eq!(table_len(&comm.allocs), 2);
            assert_eq!(table_len(&comm.heap_allocs), 1);
            assert_eq!(comm.mem_occupied(), size);
            drop((a, r, z));
            assert_eq!(table_len(&comm.allocs), 0, "iteration {i}");
            assert_eq!(table_len(&comm.heap_allocs), 0, "iteration {i}");
            assert_eq!(comm.mem_occupied(), 0);
        }
        if let (Some(before), Some(after)) = (before, rss_bytes()) {
            let grown = after.saturating_sub(before);
            assert!(
                grown < 512 << 20,
                "resident set grew by {grown} bytes over {iters} x 2 x {size}-byte allocations"
            );
        }
    }

    /// A sub-allocation keeps its parent alive (and usable) after the parent's own handles are gone, and lookups find
    /// only live allocations.
    #[test]
    fn sub_alloc_keeps_parent_alive() {
        let comm = LocalComm::new();
        let parent = comm.alloc(256, AllocationType::Global, 8).expect("alloc");
        let start = parent.comm_addr().0;
        let sub = comm.one_sided_alloc_from_remote_pe_and_addr(0, start + 64, 64);
        let rt = comm.rt_alloc(32, 8).expect("rt_alloc");
        let rt_start = rt.comm_addr().0;
        assert!(comm.local_rt_alloc_from_local_addr(rt_start + 8).is_ok());
        drop(parent);
        assert_eq!(
            table_len(&comm.allocs),
            1,
            "the sub-allocation keeps the parent's entry"
        );
        assert!(comm.get_alloc_cloned(CommAllocAddr(start)).is_ok());
        // SAFETY: `sub` covers bytes 64..128 of the parent, which is still allocated (the sub-allocation holds it).
        unsafe { std::ptr::write_bytes(sub.comm_addr().0 as *mut u8, 7, 64) };
        drop(sub);
        assert_eq!(table_len(&comm.allocs), 0);
        assert!(comm.get_alloc_cloned(CommAllocAddr(start)).is_err());
        drop(rt);
        assert!(comm.local_rt_alloc_from_local_addr(rt_start + 8).is_err());
    }

    /// An external registration leaves the caller's memory alone and drops its table entry with its last handle.
    #[test]
    fn external_registration_is_not_freed() {
        let comm = LocalComm::new();
        let mut buf = vec![0u8; 128];
        let ext = comm
            .register_external(buf.as_mut_ptr(), buf.len())
            .expect("register");
        assert_eq!(comm.mem_occupied(), 128);
        drop(ext);
        assert_eq!(table_len(&comm.allocs), 0);
        buf[0] = 1; // still the caller's
        assert_eq!(buf[0], 1);
    }
}
