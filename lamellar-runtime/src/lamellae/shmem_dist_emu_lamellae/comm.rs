use crate::{
    Backend,
    lamellae::{
        CollectiveOpKind,
        comm::{
            AtomicOpType, CommInfo, CommMem, CommProgress, CommShutdown,
            atomic::atomic_type_supported,
        },
    },
    lamellar_alloc::{BTreeAlloc, LamellarAlloc},
};

use super::{
    CommandQueue,
    fabric::{ShmemDistEmuAlloc, ShmemDistEmuAllocator},
};

#[cfg(feature = "pmi")]
use pmi::pmi::{Pmi, PmiBuilder};

use parking_lot::RwLock;

use std::env;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tracing::trace;

#[derive(Debug)]
pub(crate) struct ShmemDistEmuComm {
    //size of my segment
    pub(crate) runtime_allocs: RwLock<Vec<(ShmemDistEmuAlloc, BTreeAlloc)>>, //runtime allocations
    _init: AtomicBool,
    pub(crate) num_pes: usize,
    pub(crate) my_pe: usize,
    pub(crate) allocator: ShmemDistEmuAllocator,
}

pub(crate) static SHMEM_SIZE: AtomicUsize = AtomicUsize::new(4 * 1024 * 1024 * 1024);
const RT_MEM: usize = 100 * 1024 * 1024;
impl ShmemDistEmuComm {
    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn new() -> ShmemDistEmuComm {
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

        let cmd_q_mem = CommandQueue::mem_per_pe() * num_pes;
        let total_mem = cmd_q_mem + RT_MEM + SHMEM_SIZE.load(Ordering::SeqCst);
        let mem_per_pe = total_mem; // / num_pes;

        let allocator = ShmemDistEmuAllocator::new(num_pes, my_pe, job_id);
        // SAFETY: every PE builds its `ShmemDistEmuComm` at the same point of init, so they all make this allocation,
        // first, with the same arguments.
        let alloc = unsafe {
            allocator.alloc(
                mem_per_pe,
                std::mem::align_of::<u8>(),
                &(0..num_pes).collect::<Vec<_>>(),
            )
        };

        // every PE has mapped the control segment (the world-wide allocation above needs each PE's word in it)
        if my_pe == 0 {
            allocator.unlink_ctl_name();
        }

        #[cfg(feature = "pmi")]
        if let Some(ref pmi) = pmi_info {
            pmi.barrier(false)
                .expect("PMI barrier failed during shmem init");
        }

        let shmem = ShmemDistEmuComm {
            runtime_allocs: RwLock::new(vec![(
                alloc.clone(),
                BTreeAlloc::new("shmem_rt_mem".to_string()),
            )]),
            _init: AtomicBool::new(true),
            num_pes,
            my_pe,
            allocator,
        };
        shmem.runtime_allocs.write()[0]
            .1
            .init(alloc.start(), mem_per_pe);
        shmem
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

impl CommShutdown for ShmemDistEmuComm {
    fn force_shutdown(&self) {
        // The mappings go with the process; the memfd side files this PE published in /dev/shm would not.
        crate::lamellae::shmem_utils::remove_owned_side_files();
    }
}

impl CommProgress for ShmemDistEmuComm {
    fn flush_all(&self) {}
    fn wait_all(&self) {}
    //#[tracing::instrument(skip_all, level = "debug")]
    fn barrier(&self) {
        // SAFETY: `CommProgress::barrier` is collective: every PE calls it the same number of times.
        unsafe { self.allocator.barrier() };
    }
}

impl CommInfo for ShmemDistEmuComm {
    fn my_pe(&self) -> usize {
        self.my_pe
    }
    fn num_pes(&self) -> usize {
        self.num_pes
    }
    fn backend(&self) -> Backend {
        Backend::ShmemDistEmu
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

impl Drop for ShmemDistEmuComm {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop ShmemDistEmuComm");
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
        trace!(target: "drop", "end drop ShmemDistEmuComm");
    }
}
