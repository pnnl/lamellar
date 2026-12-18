use crate::{
    Backend,
    lamellae::{
        AllocationType,
        comm::atomic::AtomicOpType,
        comm::{CollectiveOpKind, CommInfo, CommMem, CommProgress, CommShutdown},
    },
    lamellar_alloc::{BTreeAlloc, LamellarAlloc},
};

use super::{CommandQueue, fabric::*, rofi::*};

use parking_lot::RwLock;
use tracing::trace;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Debug)]
pub(crate) struct RofiCComm {
    pub(crate) rofi_c: Arc<RofiC>,
    pub(crate) runtime_allocs: RwLock<Vec<(RofiCAlloc, BTreeAlloc)>>, //runtime allocations
    _init: AtomicBool,
    pub(crate) num_pes: usize,
    pub(crate) my_pe: usize,
    #[expect(dead_code)]
    pub(crate) put_cnt: Arc<AtomicUsize>,
    #[expect(dead_code)]
    pub(crate) get_cnt: Arc<AtomicUsize>,
}

pub(crate) static HEAP_SIZE: AtomicUsize = AtomicUsize::new(4 * 1024 * 1024 * 1024);
const RT_MEM: usize = 100 * 1024 * 1024;
impl RofiCComm {
    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn new(provider: &str, domain: &str) -> RofiCComm {
        if let Some(size) = crate::env_var::heap_size() {
            HEAP_SIZE.store(size, Ordering::SeqCst);
        }
        let rofi_c =
            RofiC::new(Some(provider), Some(domain)).expect("Rofi-C initialization failed");
        trace!("rofi-c initialized: {:?}", rofi_c);

        let _ = rofi_c.barrier();
        let num_pes = rofi_c.num_pes;
        let cmd_q_mem = CommandQueue::mem_per_pe() * num_pes;
        let total_mem = cmd_q_mem + RT_MEM + HEAP_SIZE.load(Ordering::SeqCst);

        let alloc_info = rofi_c
            .alloc(
                total_mem,
                AllocationType::Global,
                std::mem::align_of::<u8>(),
            )
            .expect("rofi rt alloc failed");
        let mut first_alloc = BTreeAlloc::new("rofi_c_rt_mem".to_string());
        first_alloc.init(alloc_info.start(), total_mem);
        if let Some(ms) = rofi_wait_timeout_ms() {
            install_rofi_peer_check(ms, alloc_info.start(), rofi_c.my_pe, num_pes);
        }

        let rofi_c_comm = RofiCComm {
            rofi_c: rofi_c.clone(),
            runtime_allocs: RwLock::new(vec![(alloc_info.clone(), first_alloc)]),
            _init: AtomicBool::new(true),
            num_pes,
            my_pe: rofi_c.my_pe,
            put_cnt: Arc::new(AtomicUsize::new(0)),
            get_cnt: Arc::new(AtomicUsize::new(0)),
        };
        rofi_c_comm
    }

    #[expect(dead_code)]
    pub(crate) fn heap_size() -> usize {
        HEAP_SIZE.load(Ordering::SeqCst)
    }
}

/// ROFI-B2-LAM1: with ROFI's wait deadline set, give Lamellar's own waits a peer liveness check (see
/// `lamellae::comm::PeerWatch`). Without it, a PE that waits in `world.barrier()` or for an active message's reply when a peer
/// dies spins for good: it reads local memory and posts nothing to the dead peer, so no ROFI wait, and so no deadline, is
/// involved. The check reads one word from every other PE with a blocking get (`rofi_iget`) at the start of the runtime
/// allocation, which every PE registers at start-up and keeps until shutdown. A live peer's NIC answers at once whatever the
/// peer is doing; a dead peer's get fails at once or runs into the ROFI deadline (-110, and ROFI is then failed on this
/// PE), so a check ends within about one deadline. Not installed without the deadline: nothing changes then.
fn install_rofi_peer_check(timeout_ms: u64, probe_addr: usize, my_pe: usize, num_pes: usize) {
    crate::lamellae::comm::install_peer_check(
        std::time::Duration::from_millis(timeout_ms),
        format!("ROFI_WAIT_TIMEOUT_MS={timeout_ms}"),
        my_pe,
        Box::new(move || {
            for i in 1..num_pes {
                let pe = (my_pe + i) % num_pes;
                // A get that failed may still complete later and write its destination (ROFI.md, "Wait deadline"), so
                // that destination is leaked rather than freed; a get that succeeded is done with it.
                let mut dst = Box::new(0usize);
                if let Err(e) = rofi_c_blocking_get(probe_addr, std::slice::from_mut(&mut *dst), pe)
                {
                    std::mem::forget(dst);
                    return Err((pe, format!("rofi_c probe get returned {e:?}")));
                }
            }
            Ok(())
        }),
    );
}

impl CommShutdown for RofiCComm {
    fn force_shutdown(&self) {}
}

impl CommProgress for RofiCComm {
    fn flush_all(&self) {
        let _ = self.rofi_c.progress_all();
    }
    fn wait_all(&self) {
        let _ = self.rofi_c.wait_all();
    }
    //#[tracing::instrument(skip_all, level = "debug")]
    fn barrier(&self) {
        let _ = self.rofi_c.barrier();
    }
}

impl CommInfo for RofiCComm {
    fn my_pe(&self) -> usize {
        self.my_pe
    }
    fn num_pes(&self) -> usize {
        self.num_pes
    }
    fn backend(&self) -> Backend {
        Backend::RofiC
    }
    fn atomic_avail<T: 'static>(&self) -> bool
    where
        Self: Sized,
    {
        self.rofi_c.atomic_avail::<T>()
    }
    fn atomic_op_avail<T: 'static>(&self, op: AtomicOpType) -> bool {
        self.rofi_c.atomic_op_avail::<T>(op)
    }
    fn atomic_domain(&self) -> crate::lamellae::AtomicDomain {
        crate::lamellae::rofi_c_lamellae::rofi::rofi_c_atomic_domain()
    }
    // Native collectives come from libfabric through ROFI (see `rofi_c_lamellae/collective.rs`); what the provider does not
    // implement for `op` and `T` is false here, which sends region and array collectives to the put/get algorithms.
    fn collective_avail<T: 'static>(&self, op: CollectiveOpKind) -> bool {
        rofi_c_collective_avail::<T>(&op)
    }
}

impl Drop for RofiCComm {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop RofiCComm");
        if self.mem_occupied() > 0 {
            println!("dropping rofi_c -- memory in use {:?}", self.mem_occupied());
        }
        if self.runtime_allocs.read().len() > 1 {
            println!(
                "[LAMELLAR INFO] {:?} additional rt memory pools were allocated, performance may be increased using a larger initial pool, set using the LAMELLAR_HEAP_SIZE envrionment variable. Current initial size = {:?}",
                self.runtime_allocs.read().len() - 1,
                HEAP_SIZE.load(Ordering::SeqCst)
            );
            self.print_pools();
        }
        self.runtime_allocs.write().clear();
        let world_ref_count = Arc::strong_count(&self.rofi_c);
        trace!(
            "dropping rofi_c comm, rofi_c world ref count {:?}",
            world_ref_count
        );
        let _ = self.rofi_c.barrier();
        let _ = rofi_c_finit();
        trace!(target: "drop", "end drop RofiCComm");
    }
}
