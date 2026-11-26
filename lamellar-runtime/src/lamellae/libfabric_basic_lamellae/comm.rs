use crate::{
    Backend,
    lamellae::{
        AllocationType, CollectiveOpKind,
        comm::{AtomicOp, CommInfo, CommMem, CommProgress, CommShutdown},
    },
    lamellar_alloc::{BTreeAlloc, LamellarAlloc},
};

use super::{CommandQueue, fabric::*};

use tracing::trace;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Debug)]
pub(crate) struct LibfabricBasicComm {
    pub(crate) ofi: Arc<Ofi>,
    // runtime_allocs now lives on Ofi itself (see Ofi::runtime_allocs) --
    // LibfabricBasicAlloc/OneSidedLibfabricBasicAlloc have no path back to
    // LibfabricBasicComm, only to Ofi, so the pool moved there.
    // pub(crate) fabric_allocs: RwLock<HashMap<usize, CommAlloc>>,
    _init: AtomicBool,
    pub(crate) num_pes: usize,
    pub(crate) my_pe: usize,
    pub(crate) put_amt: Arc<AtomicUsize>,
    // pub(crate) put_cnt: Arc<AtomicUsize>,
    pub(crate) get_amt: Arc<AtomicUsize>,
    // pub(crate) get_cnt: Arc<AtomicUsize>,
}

pub(crate) static HEAP_SIZE: AtomicUsize = AtomicUsize::new(4 * 1024 * 1024 * 1024);
const RT_MEM: usize = 100 * 1024 * 1024;
impl LibfabricBasicComm {
    #[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn new(provider: Option<&str>, domain: Option<&str>) -> LibfabricBasicComm {
        if let Some(size) = crate::env_var::heap_size() {
            HEAP_SIZE.store(size, Ordering::SeqCst);
        }
        let ofi = Ofi::new(provider, domain).expect("error in ofi init");
        trace!("ofi initialized: {:?}", ofi);

        ofi.barrier()
            .expect("error in libfabric-sys barrier during init");
        ofi.init_barrier().expect("error initializing barrier");
        let num_pes = ofi.num_pes;
        let cmd_q_mem = CommandQueue::mem_per_pe() * num_pes;
        let total_mem = cmd_q_mem + RT_MEM + HEAP_SIZE.load(Ordering::SeqCst);
        // let mem_per_pe = total_mem; // / num_pes;

        let alloc_info = ofi
            .alloc(
                total_mem,
                AllocationType::Global,
                std::mem::align_of::<u8>(),
            )
            .expect("error in ofi alloc");
        trace!(
            "ofi allocated memory: addr={:?}, len={:?}",
            alloc_info.start(),
            alloc_info.num_bytes()
        );
        let mut initial_pool = BTreeAlloc::new("libfabric_basic_rt_mem".to_string());
        initial_pool.init(alloc_info.start(), total_mem);
        ofi.runtime_allocs
            .write()
            .push((alloc_info.clone(), initial_pool));

        let lib_fabric_comm = LibfabricBasicComm {
            ofi: ofi.clone(),
            // fabric_allocs: RwLock::new(HashMap::new()),
            _init: AtomicBool::new(true),
            num_pes: num_pes,
            my_pe: ofi.my_pe,
            put_amt: Arc::new(AtomicUsize::new(0)),
            // put_cnt: Arc::new(AtomicUsize::new(0)),
            get_amt: Arc::new(AtomicUsize::new(0)),
            // get_cnt: Arc::new(AtomicUsize::new(0)),
        };
        trace!("lib_fabric_comm initialized: {:?}", lib_fabric_comm);
        lib_fabric_comm
    }

    // pub(crate) fn heap_size() -> usize {
    //     HEAP_SIZE.load(Ordering::SeqCst)
    // }
}

impl CommShutdown for LibfabricBasicComm {
    fn force_shutdown(&self) {}
}

impl CommProgress for LibfabricBasicComm {
    fn flush_all(&self) {
        self.ofi.progress_all();
    }
    fn thread_flush(&self) {
        self.ofi.thread_progress();
    }
    fn wait_all(&self) {
        self.ofi.wait_all();
    }
    fn thread_wait(&self) {
        self.ofi.thread_wait();
    }
    fn quiesce(&self) {
        self.ofi.quiesce();
    }
    #[tracing::instrument(skip_all, level = "debug")]
    fn barrier(&self) {
        self.ofi.barrier().expect("error in libfabric-sys barrier");
    }
}

impl CommInfo for LibfabricBasicComm {
    fn my_pe(&self) -> usize {
        self.my_pe
    }
    fn num_pes(&self) -> usize {
        self.num_pes
    }
    fn backend(&self) -> Backend {
        Backend::LibfabricBasic
    }
    fn atomic_avail<T: 'static>(&self) -> bool {
        self.ofi.atomic_avail::<T>()
    }
    fn atomic_domain(&self) -> crate::lamellae::AtomicDomain {
        crate::lamellae::libfabric_atomic_domain()
    }
    fn atomic_op_avail<T: 'static>(&self, op: AtomicOp<T>) -> bool {
        self.ofi.atomic_op_avail::<T>(op)
    }
    fn MB_sent(&self) -> f64 {
        (self.put_amt.load(Ordering::SeqCst) + self.get_amt.load(Ordering::SeqCst)) as f64
            / 1_000_000.0
    }
    fn collective_avail<T: 'static>(&self, op: CollectiveOpKind) -> bool {
        self.ofi.collective_avail::<T>(op)
    }
}

impl Drop for LibfabricBasicComm {
    #[tracing::instrument(skip_all, level = "debug")]
    fn drop(&mut self) {
        trace!("dropping libfabric-sys comm");
        // the staging slabs still count as allocated: complete the operations in flight and give them back (before
        // `runtime_allocs` is cleared, since they hold references to this backend) ahead of the leak check
        self.ofi.quiesce();
        self.ofi.staging_release();
        if self.mem_occupied() > 0 {
            println!(
                "dropping libfabric-sys -- memory in use {:?}",
                self.mem_occupied()
            );
        }
        if self.ofi.runtime_allocs.read().len() > 1 {
            println!(
                "[LAMELLAR INFO] {:?} additional rt memory pools were allocated, performance may be increased using a larger initial pool, set using the LAMELLAR_HEAP_SIZE envrionment variable. Current initial size = {:?}",
                self.ofi.runtime_allocs.read().len() - 1,
                HEAP_SIZE.load(Ordering::SeqCst)
            );
            self.print_pools();
        }
        let fallbacks = self.ofi.staging_fallbacks();
        if fallbacks > 0 {
            println!(
                "[LAMELLAR INFO][{}] {} RDMA ops fell back to unregistered heap buffers because the registered memory pool was exhausted; consider increasing LAMELLAR_HEAP_SIZE",
                self.my_pe, fallbacks
            );
        }
        // Breaks the Ofi <-> LibfabricBasicAlloc reference cycle created by
        // storing rt-pool allocs on Ofi itself (mirrors clear_allocs() below
        // for the analogous alloc_manager cycle) -- without this, Ofi would
        // never be freed.
        self.ofi.runtime_allocs.write().clear();
        //maybe we want to implement an ofi finit function which will free all resources or something
        // for (addr, _alloc) in self.fabric_allocs.write().drain(..) {
        //     self.ofi.free(addr).expect("error in ofi free");
        // }
        let _ = self.ofi.barrier();
        self.ofi.clear_barrier();
        let _ = self.ofi.clear_allocs();

        // Explicitly drive the PMI barrier + fid closes ourselves, on this
        // thread, rather than relying on the implicit Arc<Ofi> field-drop to
        // trigger it -- PMI barrier calls are not safe from an arbitrary OS
        // thread, and Rust's Drop runs on whichever thread drops the last
        // Arc<Ofi>, which is not deterministic. final_teardown() is
        // idempotent, so whichever thread ends up running the eventual
        // Arc<Ofi>::drop is a harmless no-op once this call has run.
        self.ofi.final_teardown();

        trace!(
            "libfabric-sys comm dropped ofi count: {:?}",
            Arc::strong_count(&self.ofi)
        );
    }
}
