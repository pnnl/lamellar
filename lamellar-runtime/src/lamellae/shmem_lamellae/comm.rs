use crate::{
    Backend, config,
    env_var::HeapMode,
    lamellae::{
        CollectiveOpKind,
        comm::{
            AtomicOpType, CommInfo, CommMem, CommProgress, CommShutdown,
            atomic::atomic_type_supported,
        },
    },
    lamellar_alloc::{BTreeAlloc, LamellarAlloc},
};

use super::fabric::{ShmemAlloc, ShmemAllocator};

#[cfg(feature = "pmi")]
use pmi::pmi::{Pmi, PmiBuilder};

use parking_lot::RwLock;

use std::env;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tracing::trace;

#[derive(Debug)]
pub(crate) struct ShmemComm {
    //size of my segment
    pub(crate) runtime_allocs: RwLock<Vec<(ShmemAlloc, BTreeAlloc)>>, //runtime allocations
    // symmetric reservation backing every rt pool; pools are carved from it locally
    pub(crate) rt_fabric: ShmemAlloc,
    pub(crate) rt_cursor: AtomicUsize, // bytes of rt_fabric handed to pools so far
    _init: AtomicBool,
    pub(crate) num_pes: usize,
    pub(crate) my_pe: usize,
    pub(crate) allocator: ShmemAllocator,
}

pub(crate) static SHMEM_SIZE: AtomicUsize = AtomicUsize::new(4 * 1024 * 1024 * 1024);
const RT_MEM: usize = 100 * 1024 * 1024;
impl ShmemComm {
    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn new() -> ShmemComm {
        #[cfg(feature = "pmi")]
        // An explicit LAMELLAR_NUM_PES (set by oshrun/srun launches) wins: PMIx can come up in singleton mode outside a
        // PMIx launcher and would then report a 1-PE job.
        let pmi_info = if env::var_os("LAMELLAR_NUM_PES").is_some() {
            None
        } else {
            PmiBuilder::init().ok()
        };

        #[cfg(feature = "pmi")]
        let (num_pes, my_pe, job_id) = if let Some(ref pmi) = pmi_info {
            (
                pmi.ranks().len(),
                pmi.rank(),
                crate::lamellae::shm_job_token::shm_job_token_pmi(pmi),
            )
        } else {
            Self::pe_info_from_env()
        };

        #[cfg(not(feature = "pmi"))]
        let (num_pes, my_pe, job_id) = Self::pe_info_from_env();

        if let Some(size) = crate::env_var::heap_size() {
            SHMEM_SIZE.store(size, Ordering::SeqCst);
        }

        // AM traffic lives in the mailbox segment, no command queue carve-out
        let total_mem = RT_MEM + SHMEM_SIZE.load(Ordering::SeqCst);

        let allocator = ShmemAllocator::new(num_pes, my_pe, job_id);
        let region_len = allocator.heap().region_len();
        // dynamic mode reserves a large sparse range up front so pool growth is a local
        // cursor bump (no collective, no alloc_task round trip); untouched pages cost nothing
        let rt_len = if config().heap_mode == HeapMode::Static {
            total_mem
        } else {
            std::cmp::max(total_mem, region_len / 4)
        };
        assert!(
            rt_len < region_len,
            "LAMELLAR_HEAP_SIZE ({total_mem} bytes) does not fit in the shmem region ({region_len} bytes), increase LAMELLAR_SHMEM_REGION"
        );
        // SAFETY: every PE builds its `ShmemComm` at the same point of init, so they all make this allocation, first,
        // with the same arguments.
        let rt_fabric = unsafe {
            allocator.alloc(
                rt_len,
                std::mem::align_of::<u8>(),
                &(0..num_pes).collect::<Vec<_>>(),
            )
        };

        #[cfg(feature = "pmi")]
        if let Some(ref pmi) = pmi_info {
            pmi.barrier(false)
                .expect("PMI barrier failed during shmem init");
        }

        let mut rt_pool = BTreeAlloc::new("shmem_rt_mem".to_string());
        rt_pool.init(rt_fabric.start(), total_mem);
        ShmemComm {
            runtime_allocs: RwLock::new(vec![(rt_fabric.clone(), rt_pool)]),
            rt_fabric,
            rt_cursor: AtomicUsize::new(total_mem),
            _init: AtomicBool::new(true),
            num_pes,
            my_pe,
            allocator,
        }
    }

    /// Add a local rt pool of at least `min_size` bytes from the rt reservation.
    /// Returns false once the reservation is exhausted.
    pub(crate) fn grow_rt_pool(&self, min_size: usize) -> bool {
        let mut allocs = self.runtime_allocs.write();
        let cursor = self.rt_cursor.load(Ordering::Relaxed);
        let remaining = self.rt_fabric.num_bytes() - cursor;
        let size = std::cmp::min(
            std::cmp::max(min_size * 2, SHMEM_SIZE.load(Ordering::SeqCst)),
            remaining,
        );
        if size < min_size || size == 0 {
            return false;
        }
        let mut pool = BTreeAlloc::new("shmem_rt_mem".to_string());
        pool.init(self.rt_fabric.start() + cursor, size);
        allocs.push((self.rt_fabric.clone(), pool));
        self.rt_cursor.store(cursor + size, Ordering::Relaxed);
        trace!("grew rt heap by {size} bytes ({} pools)", allocs.len());
        true
    }

    pub(crate) fn rt_room(&self, size: usize) -> bool {
        config().heap_mode != HeapMode::Static
            && self.rt_fabric.num_bytes() - self.rt_cursor.load(Ordering::Relaxed) >= size
    }

    fn pe_info_from_env() -> (usize, usize, usize) {
        let num_pes = match env::var("LAMELLAR_NUM_PES") {
            Ok(val) => val.parse::<usize>().unwrap(),
            Err(_) => 1,
        };
        let my_pe = match env::var("LAMELLAR_PE_ID") {
            Ok(val) => val.parse::<usize>().unwrap(),
            Err(_) => 0,
        };
        // T-22: the segment-name token (LAMELLAR_JOB_ID, set by oshrun, is one of its parts; no PMI session here)
        let job_id = crate::lamellae::shm_job_token::shm_job_token("", num_pes, None);
        (num_pes, my_pe, job_id)
    }
}

impl CommShutdown for ShmemComm {
    fn force_shutdown(&self) {
        // The heap's names are unlinked right after start-up and its mappings go with the process, so nothing outlives
        // it. Stop recycling offsets across PEs: a peer may be gone or still reading.
        self.allocator.heap().set_shutting_down();
    }
}

impl CommProgress for ShmemComm {
    fn flush_all(&self) {}
    fn wait_all(&self) {}
    //#[tracing::instrument(skip_all, level = "debug")]
    fn barrier(&self) {
        // SAFETY: `CommProgress::barrier` is collective: every PE calls it the same number of times.
        unsafe { self.allocator.barrier() };
    }
}

impl CommInfo for ShmemComm {
    fn my_pe(&self) -> usize {
        self.my_pe
    }
    fn num_pes(&self) -> usize {
        self.num_pes
    }
    fn backend(&self) -> Backend {
        Backend::Shmem
    }
    fn atomic_avail<T: 'static>(&self) -> bool {
        atomic_type_supported::<T>()
    }
    fn atomic_op_avail<T: 'static>(&self, _op: AtomicOpType) -> bool {
        atomic_type_supported::<T>()
    }
    fn collective_avail<T: 'static>(&self, op: CollectiveOpKind) -> bool {
        match op {
            CollectiveOpKind::Barrier => true,
            _ => atomic_type_supported::<T>(),
        }
    }
}

impl Drop for ShmemComm {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop ShmemComm");
        // peers may already be gone; skip cross-PE offset recycling from here on
        self.allocator.heap().set_shutting_down();
        // let allocs = self.alloc.read();
        // for alloc in allocs.iter(){
        //     println!("dropping shmem -- memory in use {:?}", alloc.occupied());
        // }
        if self.mem_occupied() > 0 {
            println!("dropping shmem -- memory in use {:?}", self.mem_occupied());
        }
        if self.runtime_allocs.read().len() > 1 {
            println!(
                "[LAMELLAR INFO] {:?} additional rt memory pools were allocated, performance may be increased using a larger initial pool, set using the LAMELLAR_HEAP_SIZE envrionment variable. Current initial size = {:?}",
                self.runtime_allocs.read().len() - 1,
                SHMEM_SIZE.load(Ordering::SeqCst)
            );
            self.print_pools();
        }
        trace!(target: "drop", "end drop ShmemComm");
    }
}
