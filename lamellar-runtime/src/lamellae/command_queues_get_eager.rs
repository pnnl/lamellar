use super::{
    Comm, Lamellae, SerializedData,
    comm::{CmdQStatus, CommAlloc, CommInfo, CommMem, CommProgress, CommSlice},
};
use crate::{
    LamellarBuffer, env_var::config, lamellae::CommAllocRdma, print_stats, scheduler::Scheduler,
    stats,
};
use async_lock::Mutex;
use core::panic;
use parking_lot::RwLock;
use std::mem::offset_of;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use tracing::{debug, info, trace, warn};

static MSG_ID: AtomicUsize = AtomicUsize::new(1);

fn new_pe_counters() -> Vec<Vec<AtomicUsize>> {
    let mut v = Vec::with_capacity(2);
    for _ in 0..2 {
        let mut t = Vec::with_capacity(32);
        for _ in 0..32 {
            t.push(AtomicUsize::new(0));
        }
        v.push(t);
    }
    v
}

static PE_SENDS: LazyLock<Vec<Vec<AtomicUsize>>> = LazyLock::new(new_pe_counters);
static PE_RECVS: LazyLock<Vec<Vec<AtomicUsize>>> = LazyLock::new(new_pe_counters);

// Eager path constants: messages ≤ EAGER_DATA_SIZE bytes bypass the GET rendezvous entirely.
// The sender claims a ring slot via CAS, PUTs the data, then PUTs the size as a magic terminator.
// The receiver polls the magic field locally and copies out the data without any RDMA GET.
const EAGER_DATA_SIZE: usize = 4096;
const EAGER_RING_SIZE: usize = 8;
const EAGER_SLOT_SIZE: usize = EAGER_DATA_SIZE + std::mem::size_of::<u64>();

/// The magic word that ends an eager slot (UCX-STAB1): the message length (bits 0-15), the low 16 bits of the
/// sender's ring sequence number (bits 16-31) and a checksum of the message bytes (bits 32-63). The receiver takes a
/// slot only when the sequence is the one it expects next and the slot's bytes match the checksum. The flag alone
/// cannot guarantee that: under PCIe relaxed ordering a completed put's data can become visible after a later flag,
/// and a slot can show an older round's flag again, and either way the receiver would run a stale message (a stale
/// AM reply takes back a request's reference twice: use-after-free in `send_data_to_user_handle`).
pub(crate) mod flag_check {
    /// A fast non-cryptographic checksum; it only has to tell a slot's current message from an older or partial one.
    #[inline]
    pub(crate) fn checksum(data: &[u8]) -> u32 {
        const K: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut h = K ^ data.len() as u64;
        let (words, rest) = data.as_chunks::<8>();
        for w in words {
            h = (h ^ u64::from_le_bytes(*w)).wrapping_mul(K).rotate_left(29);
        }
        if !rest.is_empty() {
            let mut w = [0u8; 8];
            w[..rest.len()].copy_from_slice(rest);
            h = (h ^ u64::from_le_bytes(w)).wrapping_mul(K).rotate_left(29);
        }
        ((h >> 32) ^ h) as u32
    }

    /// The magic word for message number `seq` (of its sender's ring to this receiver) with bytes `data`.
    #[inline]
    pub(crate) fn encode(seq: usize, data: &[u8]) -> u64 {
        debug_assert!(!data.is_empty() && data.len() < 1 << 16);
        data.len() as u64 | ((seq as u64 & 0xffff) << 16) | ((checksum(data) as u64) << 32)
    }

    /// The message length a magic word carries.
    #[inline]
    pub(crate) fn len(m: u64) -> usize {
        (m & 0xffff) as usize
    }

    /// Whether magic word `m` belongs to message number `seq`.
    #[inline]
    pub(crate) fn is_seq(m: u64, seq: usize) -> bool {
        (m >> 16) & 0xffff == seq as u64 & 0xffff
    }

    /// The done word of a put-queue message (`command_queues_put*`): the low 32 bits of its `msg_hash` and the
    /// (never zero) checksum of its bytes. The receiver zeroes the word before its Ready, so a done word that matches
    /// also proves the data in front of it is this message's, complete.
    #[inline]
    pub(crate) fn done_word(msg_hash: usize, data: &[u8]) -> u64 {
        (msg_hash as u64 & 0xffff_ffff) | (((checksum(data) | 1) as u64) << 32)
    }

    /// Whether `val`, read from the done word after the `len` bytes at `data`, completes message `msg_hash`.
    ///
    /// # Safety
    /// `data` must be valid for reads of `len` bytes.
    #[inline]
    pub(crate) unsafe fn done_ok(val: u64, msg_hash: usize, data: usize, len: usize) -> bool {
        if val & 0xffff_ffff != msg_hash as u64 & 0xffff_ffff {
            return false;
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        // SAFETY: the caller guarantees `data` is readable for `len` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, len) };
        val == done_word(msg_hash, bytes)
    }

    /// Whether the `len(m)` bytes at `data` match the checksum in `m`.
    ///
    /// # Safety
    /// `data` must be valid for reads of `len(m)` bytes.
    #[inline]
    pub(crate) unsafe fn data_ok(m: u64, data: usize) -> bool {
        // SAFETY: the caller guarantees `data` is readable for `len(m)` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, len(m)) };
        (m >> 32) as u32 == checksum(bytes)
    }

    #[cfg(test)]
    mod tests {
        use super::checksum;

        /// The `chunks_exact` form `checksum` had before the `as_chunks` rewrite; the value must not change.
        fn checksum_chunks_exact(data: &[u8]) -> u32 {
            const K: u64 = 0x9E37_79B9_7F4A_7C15;
            let mut h = K ^ data.len() as u64;
            let mut words = data.chunks_exact(8);
            for w in &mut words {
                let w = u64::from_le_bytes(w.try_into().expect("8-byte chunk"));
                h = (h ^ w).wrapping_mul(K).rotate_left(29);
            }
            let rest = words.remainder();
            if !rest.is_empty() {
                let mut w = [0u8; 8];
                w[..rest.len()].copy_from_slice(rest);
                h = (h ^ u64::from_le_bytes(w)).wrapping_mul(K).rotate_left(29);
            }
            ((h >> 32) ^ h) as u32
        }

        #[test]
        fn checksum_matches_chunks_exact_form() {
            let buf: Vec<u8> = (0..70_000u32)
                .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
                .collect();
            let lens = (0..=33).chain([63, 64, 65, 1000, 4095, 4096, 4097, 65_535, 70_000]);
            for len in lens {
                for off in [0, 1, 7] {
                    let d = &buf[off..off + len.min(buf.len() - off)];
                    assert_eq!(
                        checksum(d),
                        checksum_chunks_exact(d),
                        "len {} off {off}",
                        d.len()
                    );
                }
            }
            // Fixed values (from an independent model of the hash), so a change to both forms is caught too.
            assert_eq!(checksum(&[]), 0xe17d_05ac);
            assert_eq!(checksum(b"lamellar"), 0xa711_31ff);
            let seq: Vec<u8> = (0..33).collect();
            assert_eq!(checksum(&seq), 0x2a9b_6019);
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CmdMsg {
    daddr: usize,
    dsize: usize,
    ack_addr: usize,
    msg_hash: usize,
    cmd_hash: usize,
    cmd: Cmd,
}

#[lamellar_prof::prof]
impl Default for CmdMsg {
    fn default() -> Self {
        CmdMsg {
            daddr: 0,
            dsize: 0,
            ack_addr: 0,
            cmd: Cmd::Clear,
            msg_hash: 0,
            cmd_hash: 0,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
enum Cmd {
    #[default]
    Clear = 1,
    Free,
    Release,
    Tx,
    Alloc,
    Panic,
}

#[lamellar_prof::prof]
impl CmdMsg {
    fn hash(&self) -> usize {
        let mut res = self
            .daddr
            .wrapping_add(self.dsize)
            .wrapping_add(self.ack_addr)
            .wrapping_add(self.cmd as usize)
            .wrapping_add(self.msg_hash);
        if res == 0 {
            res = 1
        }
        res
    }
    fn calc_hash(&mut self) {
        self.cmd_hash = self.hash()
    }
    fn check_hash(&self) -> bool {
        self.cmd_hash == self.hash() && self.cmd_hash != 0
    }
}

#[lamellar_prof::prof]
impl std::fmt::Debug for CmdMsg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "daddr {:#x}({:?}) dsize {:?} ack_addr {:#x} cmd {:?} msg_hash {:?} cmd_hash {:?}",
            self.daddr,
            self.daddr,
            self.dsize,
            self.ack_addr,
            self.cmd,
            self.msg_hash,
            self.cmd_hash,
        )
    }
}

struct InnerCQ {
    send_buffer: Arc<Vec<Mutex<CommSlice<CmdMsg>>>>,
    recv_buffer: Arc<Vec<RwLock<CommSlice<CmdMsg>>>>,
    alloc_buffer: Arc<Vec<Mutex<CommSlice<CmdMsg>>>>,
    panic_buffer: Arc<Mutex<CommSlice<CmdMsg>>>,
    clear_cmd: CmdMsg,
    free_cmd: CmdMsg,
    comm: Arc<Comm>,
    scheduler: Arc<Scheduler>,
    my_pe: usize,
    num_pes: usize,
    pending_alloc: Arc<AtomicBool>,
    sent_cnt: Arc<AtomicUsize>,
    recv_cnt: Arc<AtomicUsize>,
    put_amt: Arc<AtomicUsize>,
    alloc_id: Arc<AtomicUsize>,
    active: Arc<AtomicU8>,
    // Eager path state
    eager_recv_alloc_addr: usize, // local VA of our eager recv ring (for polling)
    eager_send_acks_alloc_addr: usize, // local VA of our send-ack counters (for reading)
    eager_recv_comm_alloc: CommAlloc, // CommAlloc for remote PUTs into any PE's recv ring
    eager_send_acks_comm_alloc: CommAlloc, // CommAlloc for remote PUTs into any PE's ack counters
    eager_recv_head: Arc<Vec<AtomicUsize>>, // per-src: next ring slot index to poll
    eager_send_head: Arc<Vec<AtomicUsize>>, // per-dst: next ring slot index to claim
    eager_recv_processed: Arc<Vec<AtomicUsize>>, // per-src: monotonic count of processed slots
}

#[lamellar_prof::prof]
impl InnerCQ {
    fn new(
        send_buffer_alloc: CommAlloc,
        recv_buffer_alloc: CommAlloc,
        alloc_buffer_alloc: CommAlloc,
        panic_buffer_alloc: CommAlloc,
        eager_recv_alloc: CommAlloc,
        eager_send_acks_alloc: CommAlloc,
        comm: Arc<Comm>,
        scheduler: Arc<Scheduler>,
        my_pe: usize,
        num_pes: usize,
        active: Arc<AtomicU8>,
    ) -> InnerCQ {
        let send_buffer: CommSlice<CmdMsg> = send_buffer_alloc.as_comm_slice();
        let mut send_buffers = vec![];
        for (i, cmd) in send_buffer.clone().iter_mut().enumerate() {
            cmd.daddr = 0;
            cmd.dsize = 0;
            cmd.ack_addr = 0;
            cmd.cmd = Cmd::Clear;
            cmd.msg_hash = 0;
            (*cmd).calc_hash();
            send_buffers.push(Mutex::new(send_buffer.sub_slice(i..=i)));
        }
        trace!("send_buffer init {:?}", send_buffer);

        let recv_buffer: CommSlice<CmdMsg> = recv_buffer_alloc.as_comm_slice();
        let mut recv_buffers = vec![];
        for (i, cmd) in recv_buffer.clone().iter_mut().enumerate() {
            cmd.daddr = 0;
            cmd.dsize = 0;
            cmd.ack_addr = 0;
            cmd.cmd = Cmd::Clear;
            cmd.msg_hash = 0;
            (*cmd).calc_hash();
            recv_buffers.push(RwLock::new(recv_buffer.sub_slice(i..=i)));
        }
        trace!("recv_buffer init {:?}", recv_buffer);

        let alloc_buffer: CommSlice<CmdMsg> = alloc_buffer_alloc.as_comm_slice();
        let mut alloc_buffers = vec![];
        for (i, cmd) in alloc_buffer.clone().iter_mut().enumerate() {
            cmd.daddr = 0;
            cmd.dsize = 0;
            cmd.ack_addr = 0;
            cmd.cmd = Cmd::Clear;
            cmd.msg_hash = 0;
            (*cmd).calc_hash();
            alloc_buffers.push(Mutex::new(alloc_buffer.sub_slice(i..=i)));
        }
        trace!("alloc_buffer init {:?}", alloc_buffer);

        let panic_buffer: CommSlice<CmdMsg> = panic_buffer_alloc.as_comm_slice();
        for cmd in panic_buffer.clone().iter_mut() {
            cmd.daddr = 0;
            cmd.dsize = 0;
            cmd.ack_addr = 0;
            cmd.cmd = Cmd::Clear;
            cmd.msg_hash = 0;
            (*cmd).calc_hash();
        }
        trace!("panic_buffer init {:?}", panic_buffer);

        let mut release_cmd = CmdMsg {
            daddr: 1,
            dsize: 1,
            ack_addr: 0,
            cmd: Cmd::Release,
            msg_hash: 1,
            ..CmdMsg::default()
        };
        release_cmd.calc_hash();
        trace!("release_cmd init {:?}", release_cmd);

        let mut clear_cmd = CmdMsg {
            daddr: 0,
            dsize: 0,
            ack_addr: 0,
            cmd: Cmd::Clear,
            msg_hash: 0,
            ..CmdMsg::default()
        };
        clear_cmd.calc_hash();
        trace!("clear_cmd init {:?}", clear_cmd);

        let mut free_cmd = CmdMsg {
            daddr: 0,
            dsize: 0,
            ack_addr: 0,
            cmd: Cmd::Free,
            msg_hash: 0,
            ..CmdMsg::default()
        };
        free_cmd.calc_hash();
        trace!("free_cmd init {:?}", free_cmd);

        // Zero-initialise the eager recv ring so no spurious magic values are seen.
        {
            let mut slice: CommSlice<u8> = eager_recv_alloc.as_comm_slice();
            for byte in slice.iter_mut() {
                *byte = 0;
            }
        }
        let eager_recv_alloc_addr = eager_recv_alloc.as_comm_slice::<u8>().usize_addr();
        let eager_recv_comm_alloc = eager_recv_alloc.clone();

        // Zero-initialise the send-ack counters.
        {
            let mut slice: CommSlice<u64> = eager_send_acks_alloc.as_comm_slice();
            for val in slice.iter_mut() {
                *val = 0;
            }
        }
        let eager_send_acks_alloc_addr = eager_send_acks_alloc.as_comm_slice::<u8>().usize_addr();
        let eager_send_acks_comm_alloc = eager_send_acks_alloc.clone();

        let mut eager_recv_head = Vec::with_capacity(num_pes);
        let mut eager_send_head = Vec::with_capacity(num_pes);
        let mut eager_recv_processed = Vec::with_capacity(num_pes);
        for _ in 0..num_pes {
            eager_recv_head.push(AtomicUsize::new(0));
            eager_send_head.push(AtomicUsize::new(0));
            eager_recv_processed.push(AtomicUsize::new(0));
        }

        InnerCQ {
            send_buffer: Arc::new(send_buffers),
            recv_buffer: Arc::new(recv_buffers),
            alloc_buffer: Arc::new(alloc_buffers),
            panic_buffer: Arc::new(Mutex::new(panic_buffer)),
            clear_cmd,
            free_cmd,
            comm,
            scheduler,
            my_pe,
            num_pes,
            pending_alloc: Arc::new(AtomicBool::new(false)),
            sent_cnt: Arc::new(AtomicUsize::new(0)),
            recv_cnt: Arc::new(AtomicUsize::new(0)),
            put_amt: Arc::new(AtomicUsize::new(0)),
            alloc_id: Arc::new(AtomicUsize::new(0)),
            active,
            eager_recv_alloc_addr,
            eager_send_acks_alloc_addr,
            eager_recv_comm_alloc,
            eager_send_acks_comm_alloc,
            eager_recv_head: Arc::new(eager_recv_head),
            eager_send_head: Arc::new(eager_send_head),
            eager_recv_processed: Arc::new(eager_recv_processed),
        }
    }

    async fn empty(&self) -> bool {
        for dst in 0..self.num_pes {
            if dst == self.my_pe {
                continue;
            }
            let buf = self.send_buffer[dst].lock().await;
            if buf[0].cmd == Cmd::Tx || buf[0].cmd == Cmd::Free {
                return false;
            }
        }
        true
    }

    fn ready(&self, src: usize) -> Option<CmdMsg> {
        let mut recv_buffer = self.recv_buffer[src].write();
        let cmd = recv_buffer[0];
        if cmd.check_hash() {
            match cmd.cmd {
                Cmd::Clear => None,
                Cmd::Tx => {
                    if cmd.daddr == 0 {
                        return None;
                    }
                    trace!("received cmd:{:?} from pe {} -- [{:?}]", cmd.cmd, src, cmd);
                    let res = Some(cmd);
                    recv_buffer[0] = self.clear_cmd;
                    res
                }
                Cmd::Free | Cmd::Release => panic!("should not see free/release in recv buffer"),
                Cmd::Alloc => panic!("should not encounter alloc here"),
                Cmd::Panic => panic!("should not encounter panic here"),
            }
        } else {
            None
        }
    }

    fn available_to_send(&self, pe: usize) -> bool {
        let send_buf = self.send_buffer[pe].lock_blocking();
        send_buf[0].hash() == self.clear_cmd.hash()
    }

    async fn check_alloc(&self, print: bool) {
        if self
            .pending_alloc
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            if print {
                trace!("checking alloc buffer");
            }
            let mut do_alloc = false;
            let mut min_size = 0;
            for pe in 0..self.num_pes {
                if let Some(alloc_buf) = self.alloc_buffer[pe].try_lock()
                    && alloc_buf[0].cmd == Cmd::Alloc
                    && alloc_buf[0].check_hash()
                {
                    info!("pe {} (allegedly) needs alloc {:?}", pe, alloc_buf[0]);
                    do_alloc = true;
                    min_size = std::cmp::max(min_size, alloc_buf[0].dsize);
                }
            }
            if do_alloc {
                info!(
                    "need to alloc new pool {:?}",
                    std::backtrace::Backtrace::capture()
                );
                self.send_alloc_inner(min_size).await;
            }
            self.pending_alloc.store(false, Ordering::SeqCst);
        }
    }

    fn check_panic(&self) -> bool {
        if let Some(panic_buf) = self.panic_buffer.try_lock() {
            let mut paniced = false;
            for pe in 0..self.num_pes {
                if panic_buf[pe].cmd != Cmd::Clear {
                    debug!(
                        "pe {} panic_buf not clear {:?}",
                        pe, &raw const panic_buf[pe]
                    );
                    debug!("panic_buf {:?}", panic_buf[pe]);
                }
                if panic_buf[pe].check_hash() && panic_buf[pe].cmd == Cmd::Panic {
                    debug!("panic_buf passed hash check {:?}", panic_buf[pe]);
                    paniced = true;
                    break;
                }
            }
            if paniced {
                self.active.store(CmdQStatus::Panic as u8, Ordering::SeqCst);
                return true;
            }
        }
        false
    }

    fn cleanup_transfers(&self) {
        for dst in 0..self.num_pes {
            if dst == self.my_pe {
                continue;
            }
            if let Some(mut send_buf) = self.send_buffer[dst].try_lock()
                && send_buf[0].cmd == Cmd::Free
            {
                debug!("cleanup_transfers: freeing data for dst({dst})");
                if send_buf[0].dsize > 0 {
                    let _alloc = self
                        .comm
                        .local_rt_alloc_from_local_addr(send_buf[0].daddr)
                        .expect("failed to find local alloc from addr");
                }
                send_buf[0] = self.clear_cmd;
            }
        }
    }

    // Rendezvous send: sender keeps data in place, sends pointer via CmdMsg;
    // receiver issues a GET, verifies the hash, then sends a Free ack.
    async fn send(&self, data: CommSlice<u8>, dst: usize, hash: usize) {
        stats!(PE_SENDS[0][dst].fetch_add(1, Ordering::SeqCst));
        debug!("want to send data {:?} {:?} {:x}", data, dst, hash);
        let mut printed = false;
        loop {
            if self.active.load(Ordering::SeqCst) == CmdQStatus::Panic as u8 {
                break;
            }
            {
                let mut send_buf = self.send_buffer[dst].lock_blocking();

                if send_buf[0].cmd == Cmd::Free {
                    debug!("send: clearing free'd slot for dst({dst})");
                    if send_buf[0].dsize > 0 {
                        let _alloc = self
                            .comm
                            .local_rt_alloc_from_local_addr(send_buf[0].daddr)
                            .expect("failed to find local alloc from addr");
                    }
                    send_buf[0] = self.clear_cmd;
                }

                if send_buf[0].hash() == self.clear_cmd.hash() {
                    let ack_addr = send_buf.usize_addr();
                    send_buf[0].daddr = data.usize_addr();
                    send_buf[0].dsize = data.len();
                    send_buf[0].ack_addr = ack_addr;
                    send_buf[0].msg_hash = hash;
                    send_buf[0].cmd = Cmd::Tx;
                    send_buf[0].calc_hash();

                    let recv_buffer = self.recv_buffer[self.my_pe].read();
                    stats!(PE_SENDS[1][dst].fetch_add(1, Ordering::SeqCst));
                    debug!("sending cmd to dst({dst}) {:?}", send_buf[0]);
                    let send_cmd = send_buf[0];
                    // SAFETY: `recv_buffer` is one `CmdMsg` slot of the queue's receive (slot `my_pe`) buffer,
                    // `rt_alloc`'d with `num_pes` slots of `CmdMsg`'s size and alignment on every PE at queue setup, so
                    // element 0 on `dst` is in range and aligned and `dst` is a PE of the queue. The queue protocol
                    // keeps writes to the slot from overlapping (the owner clears it only after consuming a command) and
                    // the owner polls it with a hash check; the command is put by value.
                    unsafe { recv_buffer.put_unmanaged::<CmdMsg>(send_cmd, dst, 0) };
                    self.put_amt
                        .fetch_add(std::mem::size_of::<CmdMsg>(), Ordering::Relaxed);
                    stats!(self.sent_cnt.fetch_add(1, Ordering::SeqCst));
                    break;
                } else {
                    if !printed {
                        printed = true;
                        debug!(
                            "send slot busy for dst({dst}), waiting... {:?}",
                            send_buf[0]
                        );
                    }
                }
            }
            crate::utils::yield_now().await;
        }
    }

    async fn send_alloc(&self, min_size: usize) {
        if self
            .pending_alloc
            .compare_exchange_weak(false, true, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            let prev_cnt = self.comm.num_pool_allocs();
            if !self
                .comm
                .rt_check_alloc(min_size, std::mem::align_of::<CmdMsg>())
            {
                trace!(" {:?} {:?}", prev_cnt, self.comm.num_pool_allocs());
                if prev_cnt == self.comm.num_pool_allocs() {
                    info!(
                        "im responsible for the new alloc of at least {:?}",
                        min_size
                    );
                    self.send_alloc_inner(min_size).await;
                }
            }
            self.pending_alloc.store(false, Ordering::SeqCst);
        } else {
            while self.pending_alloc.load(Ordering::Relaxed) {
                crate::utils::yield_now().await;
            }
        }
    }

    fn send_panic(&self) {
        let mut panic_buf = self.panic_buffer.lock_blocking();
        self.send_panic_inner(&mut panic_buf);
    }

    async fn send_alloc_inner(&self, min_size: usize) {
        debug!("in send_alloc_inner");
        let mut new_alloc = true;
        while new_alloc {
            new_alloc = false;
            let alloc_id = self.alloc_id.fetch_add(1, Ordering::SeqCst);

            let mut my_alloc_buf = self.alloc_buffer[self.my_pe].lock().await;
            if my_alloc_buf[0].hash() == self.clear_cmd.hash() {
                my_alloc_buf[0].daddr = alloc_id;
                my_alloc_buf[0].dsize = min_size;
                my_alloc_buf[0].ack_addr = 0;
                my_alloc_buf[0].cmd = Cmd::Alloc;
                my_alloc_buf[0].msg_hash = 0;
                my_alloc_buf[0].calc_hash();
                for pe in 0..self.num_pes {
                    if pe != self.my_pe {
                        info!("putting alloc cmd to pe {:?}", pe);
                        // SAFETY: `my_alloc_buf` is one `CmdMsg` slot of the queue's alloc (slot `my_pe`) buffer,
                        // `rt_alloc`'d with `num_pes` slots of `CmdMsg`'s size and alignment on every PE at queue setup,
                        // so element 0 on `pe` is in range and aligned and `pe` is a PE of the queue. The queue protocol
                        // keeps writes to the slot from overlapping (the owner clears it only after consuming a command)
                        // and the owner polls it with a hash check; the command is put by value.
                        unsafe { my_alloc_buf.put_unmanaged::<CmdMsg>(my_alloc_buf[0], pe, 0) };
                    }
                }
            }

            let mut start = std::time::Instant::now();
            for pe in 0..self.num_pes {
                if pe != self.my_pe {
                    let alloc_buf = self.alloc_buffer[pe].lock().await;
                    while !alloc_buf[0].check_hash() || alloc_buf[0].cmd != Cmd::Alloc {
                        self.comm.thread_flush();
                        crate::utils::yield_now().await;
                        if start.elapsed().as_secs_f64() > config().deadlock_warning_timeout {
                            info!(
                                "waiting to alloc from[{pe}]: {:?} {:?} {:?}",
                                alloc_buf[0].cmd,
                                alloc_buf.as_slice(),
                                alloc_id,
                            );
                            start = std::time::Instant::now();
                        }
                    }
                    info!(" pe {:?} ready to alloc {:?} {:?}", pe, alloc_id, min_size);
                }
            }
            info!("all pes ready to alloc");

            self.comm.alloc_pool(min_size);
            info!("allocated new pool of at least {:?}", min_size);

            my_alloc_buf[0].daddr = 0;
            my_alloc_buf[0].dsize = 0;
            my_alloc_buf[0].ack_addr = 0;
            my_alloc_buf[0].cmd = Cmd::Clear;
            my_alloc_buf[0].msg_hash = 0;
            my_alloc_buf[0].calc_hash();
            for pe in 0..self.num_pes {
                if pe != self.my_pe {
                    // SAFETY: `my_alloc_buf` is one `CmdMsg` slot of the queue's alloc (slot `my_pe`) buffer,
                    // `rt_alloc`'d with `num_pes` slots of `CmdMsg`'s size and alignment on every PE at queue setup, so
                    // element 0 on `pe` is in range and aligned and `pe` is a PE of the queue. The queue protocol keeps
                    // writes to the slot from overlapping (the owner clears it only after consuming a command) and the
                    // owner polls it with a hash check; the command is put by value.
                    unsafe { my_alloc_buf.put_unmanaged::<CmdMsg>(my_alloc_buf[0], pe, 0) };
                }
            }
            info!("sent clear cmds");
            for pe in 0..self.num_pes {
                if pe == self.my_pe {
                    while !my_alloc_buf[0].check_hash() || my_alloc_buf[0].cmd != Cmd::Clear {
                        if my_alloc_buf[0].cmd == Cmd::Alloc && my_alloc_buf[0].daddr > alloc_id {
                            new_alloc = true;
                            break;
                        }
                        crate::utils::yield_now().await;
                    }
                } else {
                    let alloc_buf = self.alloc_buffer[pe].lock().await;
                    while !alloc_buf[0].check_hash() || alloc_buf[0].cmd != Cmd::Clear {
                        if alloc_buf[0].cmd == Cmd::Alloc && alloc_buf[0].daddr > alloc_id {
                            new_alloc = true;
                            break;
                        }
                        crate::utils::yield_now().await;
                    }
                }
            }
            info!("created new alloc pool");
        }
    }

    fn send_panic_inner(&self, panic_buf: &mut CommSlice<CmdMsg>) {
        if panic_buf[self.my_pe].hash() == self.clear_cmd.hash() {
            let cmd = &mut panic_buf[self.my_pe];
            cmd.daddr = 0;
            cmd.dsize = 0;
            cmd.ack_addr = 0;
            cmd.cmd = Cmd::Panic;
            cmd.msg_hash = 0;
            cmd.calc_hash();
            for pe in 0..self.num_pes {
                if pe != self.my_pe {
                    // SAFETY: `panic_buf` is the queue's whole `num_pes`-slot `CmdMsg` panic buffer (`rt_alloc`'d with
                    // `CmdMsg`'s size and alignment on every PE), so slot `my_pe` on `pe` is in range and aligned. Only
                    // this PE sends to that slot and the owner polls it with a hash check; put by value.
                    unsafe {
                        panic_buf.put_unmanaged::<CmdMsg>(panic_buf[self.my_pe], pe, self.my_pe)
                    };
                }
            }
            self.comm.thread_wait();
        }
    }

    fn send_free(&self, dst: usize, cmd: CmdMsg) {
        trace!(
            "sending free to dst[{dst}]: ack_addr {:#x} cmd: {:?}",
            cmd.ack_addr, cmd,
        );
        let (local_ack_alloc, offset) = self
            .comm
            .local_alloc_and_offset_from_remote_pe_and_addr(dst, cmd.ack_addr);
        let ack_slice =
            local_ack_alloc.comm_slice_at_byte_offset::<Cmd>(offset + offset_of!(CmdMsg, cmd), 1);
        // SAFETY: the `cmd` field of the `CmdMsg` at the address `dst` sent in its command (its ack slot or batch);
        // `local_alloc_and_offset_from_remote_pe_and_addr` maps it to the queue allocation holding it (range asserted by
        // `comm_slice_at_byte_offset`), so the `Cmd` is in range; the by-value put needs no alignment. `dst` polls it.
        unsafe { ack_slice.put_unmanaged::<Cmd>(self.free_cmd.cmd, dst, 0) };
    }

    async fn get_serialized_data(
        &self,
        src: usize,
        cmd: CmdMsg,
        ser_data: &mut SerializedData,
        _msg_id: usize,
        lamellae: &Arc<Lamellae>,
    ) {
        // SAFETY: `ser_data` was allocated for this incoming message by the caller (`new_serialized_data`) and no other
        // handle mutates it until the get into it below completes.
        let mut buffer = unsafe {
            LamellarBuffer::<u8, CommSlice<u8>>::from_comm_slice(
                ser_data.header_and_data_as_bytes_mut(),
                lamellae.clone(),
            )
        };
        trace!("get_serialized_data {:?} {:?} {:x}", src, cmd, cmd.daddr);
        let (local_daddr_alloc, offset) = self
            .comm
            .local_alloc_and_offset_from_remote_pe_and_addr(src, cmd.daddr);
        // SAFETY: `cmd.daddr` is the serialized message `src` allocated in its runtime heap and announced in its hash-
        // checked command; `local_alloc_and_offset_from_remote_pe_and_addr` maps it to the allocation and offset holding
        // it, and `buffer` was sized for this message, so the `u8` range on `src` is that message. src does not write or
        // free it until this PE sends Free.
        let task = unsafe {
            local_daddr_alloc
                .get_into_buffer(&self.scheduler, None, src, offset, buffer.split_off(0))
                .spawn()
        };
        // The GET is complete when this future resolves: the fetched bytes are in `ser_data`. (There used to be a
        // spin here on a checksum of the buffer; see `crate::lamellae::next_msg_hash`.)
        task.await;
        stats!(PE_RECVS[0][src].fetch_add(1, Ordering::SeqCst));
        debug!(
            "got serialized data from {src} {:x} -- {} bytes",
            cmd.daddr,
            ser_data.len()
        );
    }

    async fn get_cmd(
        &self,
        src: usize,
        cmd: CmdMsg,
        msg_id: usize,
        lamellae: &Arc<Lamellae>,
    ) -> SerializedData {
        trace!("getting cmd from {} of size {}", src, cmd.dsize);
        let mut ser_data = self.comm.new_serialized_data(cmd.dsize);
        let mut print = true;

        while ser_data.is_err() && self.active.load(Ordering::SeqCst) != CmdQStatus::Panic as u8 {
            if print {
                debug!("msg_id: {msg_id} get cmd buf stuck waiting for alloc");
                print = false;
            }
            crate::utils::yield_now().await;
            self.send_alloc(cmd.dsize).await;
            ser_data = self.comm.new_serialized_data(cmd.dsize);
        }
        let mut ser_data = ser_data.unwrap();
        self.get_serialized_data(src, cmd, &mut ser_data, msg_id, lamellae)
            .await;
        stats!(self.recv_cnt.fetch_add(1, Ordering::SeqCst));
        ser_data
    }

    // Try to claim an eager ring slot for dst. Returns the claimed sequence number (slot `seq % EAGER_RING_SIZE`) on
    // success, None if the ring is full.
    fn try_claim_eager_slot(&self, dst: usize) -> Option<usize> {
        loop {
            let head = self.eager_send_head[dst].load(Ordering::Acquire);
            // SAFETY: the ack array holds one u64 per PE in an allocation `InnerCQ` keeps for its life, aligned for u64;
            // `dst` indexed `eager_send_head` above, so it is a PE index. `dst` writes it remotely, hence the volatile read.
            let acked = unsafe {
                ((self.eager_send_acks_alloc_addr + dst * std::mem::size_of::<u64>()) as *const u64)
                    .read_volatile() as usize
            };
            if head.wrapping_sub(acked) >= EAGER_RING_SIZE {
                return None;
            }
            if self.eager_send_head[dst]
                .compare_exchange(head, head + 1, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                return Some(head);
            }
        }
    }

    // Eager send: PUT data into dst's ring slot, then PUT size as magic terminator.
    // Uses eager_recv_comm_alloc whose remote_keys[dst].addr is dst's actual recv ring VA.
    async fn send_eager(&self, data: CommSlice<u8>, dst: usize, seq: usize) {
        let size = data.len();
        let slot_idx = seq % EAGER_RING_SIZE;
        let magic = flag_check::encode(seq, &data);
        let byte_offset = (self.my_pe * EAGER_RING_SIZE + slot_idx) * EAGER_SLOT_SIZE;

        let dst_data = self
            .eager_recv_comm_alloc
            .comm_slice_at_byte_offset::<u8>(byte_offset, size);
        let dst_magic = self
            .eager_recv_comm_alloc
            .comm_slice_at_byte_offset::<u64>(byte_offset + EAGER_DATA_SIZE, 1);

        // SAFETY: `dst_data` is `size <= EAGER_DATA_SIZE` bytes at the start of this PE's ring slot `slot_idx` in
        // `dst`'s eager ring (`num_pes * EAGER_RING_SIZE` slots of `EAGER_SLOT_SIZE` bytes, same layout on every PE;
        // range asserted by `comm_slice_at_byte_offset`), reserved by `eager_send_head`, so no other sender writes it;
        // `u8` needs no alignment. The source is unchanged while the awaited put runs.
        unsafe {
            dst_data
                .put_buffer::<u8>(&self.scheduler, None, data, dst, 0)
                .await
        };
        // The awaited put above is flushed (remotely complete) before this flag write is issued, but under PCIe
        // relaxed ordering that does not make the data visible before the flag; the receiver checks the magic's
        // sequence number and checksum before it takes the slot (see `flag_check`).
        // SAFETY: `dst_magic` is the `u64` magic word after the data of this PE's reserved ring slot in `dst`'s eager
        // ring (range asserted by `comm_slice_at_byte_offset`); `dst` polls it, and the by-value put needs no alignment.
        unsafe { dst_magic.put_flag_unmanaged::<u64>(magic, dst, 0) };

        stats!(PE_SENDS[1][dst].fetch_add(1, Ordering::SeqCst));
        stats!(self.sent_cnt.fetch_add(1, Ordering::SeqCst));
    }

    // Eager send for Vec<u8>: stage into registered memory then PUT, or PUT directly.
    async fn send_eager_vec(&self, data: Vec<u8>, dst: usize, seq: usize) {
        let size = data.len();
        let slot_idx = seq % EAGER_RING_SIZE;
        let magic = flag_check::encode(seq, &data);
        let byte_offset = (self.my_pe * EAGER_RING_SIZE + slot_idx) * EAGER_SLOT_SIZE;

        let dst_data = self
            .eager_recv_comm_alloc
            .comm_slice_at_byte_offset::<u8>(byte_offset, size);
        let dst_magic = self
            .eager_recv_comm_alloc
            .comm_slice_at_byte_offset::<u64>(byte_offset + EAGER_DATA_SIZE, 1);

        if let Ok(rt_data) = self.comm.rt_alloc_uninit(size, std::mem::align_of::<u8>()) {
            let mut data_slice = rt_data.as_comm_slice::<u8>();
            data_slice.copy_from_slice(&data);
            self.put_amt.fetch_add(size, Ordering::Relaxed);
            // SAFETY: `dst_data` is `size <= EAGER_DATA_SIZE` bytes at the start of this PE's ring slot `slot_idx` in
            // `dst`'s eager ring (`num_pes * EAGER_RING_SIZE` slots of `EAGER_SLOT_SIZE` bytes, same layout on every PE;
            // range asserted by `comm_slice_at_byte_offset`), reserved by `eager_send_head`, so no other sender writes
            // it; `u8` needs no alignment. The source is unchanged while the awaited put runs.
            unsafe { dst_data.put_buffer::<u8>(&self.scheduler, None, data_slice, dst, 0) }.await;
        } else {
            // SAFETY: `dst_data` is `size <= EAGER_DATA_SIZE` bytes at the start of this PE's ring slot `slot_idx` in
            // `dst`'s eager ring (`num_pes * EAGER_RING_SIZE` slots of `EAGER_SLOT_SIZE` bytes, same layout on every PE;
            // range asserted by `comm_slice_at_byte_offset`), reserved by `eager_send_head`, so no other sender writes
            // it; `u8` needs no alignment. The source is unchanged while the awaited put runs.
            unsafe { dst_data.put_buffer::<u8>(&self.scheduler, None, data, dst, 0) }.await;
        }
        // SAFETY: `dst_magic` is the `u64` magic word after the data of this PE's reserved ring slot in `dst`'s eager
        // ring (range asserted by `comm_slice_at_byte_offset`); `dst` polls it, and the by-value put needs no alignment.
        unsafe { dst_magic.put_flag_unmanaged::<u64>(magic, dst, 0) };

        stats!(PE_SENDS[1][dst].fetch_add(1, Ordering::SeqCst));
        stats!(self.sent_cnt.fetch_add(1, Ordering::SeqCst));
    }

    // Send ack back to src after processing one of its eager slots.
    // Uses eager_send_acks_comm_alloc whose remote_keys[src].addr is src's actual ack buffer VA.
    fn send_eager_ack(&self, src: usize, count: usize) {
        let ack_slot = self
            .eager_send_acks_comm_alloc
            .comm_slice_at_byte_offset::<u64>(self.my_pe * std::mem::size_of::<u64>(), 1);
        // SAFETY: `ack_slot` is word `my_pe` of `src`'s `num_pes`-word ack counter array (same layout on every PE, range
        // asserted by `comm_slice_at_byte_offset`); only this PE writes it and `src` polls it; put by value.
        unsafe { ack_slot.put_unmanaged::<u64>(count as u64, src, 0) };
    }
}

#[lamellar_prof::prof]
impl Drop for InnerCQ {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop InnerCQ");
        debug!("dropping InnerCQ");
        debug!("dropped InnerCQ");
        trace!(target: "drop", "end drop InnerCQ");
    }
}

pub(crate) struct CQGetEager {
    cq: Arc<InnerCQ>,
    _send_buffer: CommAlloc,
    _recv_buffer: CommAlloc,
    _alloc_buffer: CommAlloc,
    _panic_buffer: CommAlloc,
    // The release/clear/free messages are plain values in `InnerCQ` now; these allocations are no longer read but are
    // kept so the runtime-heap allocation sequence (and so every later address, identical on all PEs) is unchanged.
    _release_cmd: CommAlloc,
    _clear_cmd: CommAlloc,
    _free_cmd: CommAlloc,
    _eager_recv_alloc: CommAlloc,
    _eager_send_acks_alloc: CommAlloc,
    _comm: Arc<Comm>,
    pub(crate) scheduler: Arc<Scheduler>,
    active: Arc<AtomicU8>,
}

#[lamellar_prof::prof]
impl CQGetEager {
    pub(crate) fn new(
        comm: Arc<Comm>,
        scheduler: Arc<Scheduler>,
        my_pe: usize,
        num_pes: usize,
        active: Arc<AtomicU8>,
    ) -> CQGetEager {
        let send_buffer = comm
            .rt_alloc(
                num_pes * std::mem::size_of::<CmdMsg>(),
                std::mem::align_of::<CmdMsg>(),
            )
            .unwrap();
        trace!("send_buffer {:?}", send_buffer);
        let recv_buffer = comm
            .rt_alloc(
                num_pes * std::mem::size_of::<CmdMsg>(),
                std::mem::align_of::<CmdMsg>(),
            )
            .unwrap();
        trace!("recv_buffer {:?}", recv_buffer);
        let alloc_buffer = comm
            .rt_alloc(
                num_pes * std::mem::size_of::<CmdMsg>(),
                std::mem::align_of::<CmdMsg>(),
            )
            .unwrap();
        trace!("alloc_buffer {:?}", alloc_buffer);
        let panic_buffer = comm
            .rt_alloc(
                num_pes * std::mem::size_of::<CmdMsg>(),
                std::mem::align_of::<CmdMsg>(),
            )
            .unwrap();
        trace!("panic_buffer {:?}", panic_buffer);
        let release_cmd = comm
            .rt_alloc(
                std::mem::size_of::<CmdMsg>(),
                std::mem::align_of::<CmdMsg>(),
            )
            .unwrap();
        trace!("release_cmd {:?}", release_cmd);
        let clear_cmd = comm
            .rt_alloc(
                std::mem::size_of::<CmdMsg>(),
                std::mem::align_of::<CmdMsg>(),
            )
            .unwrap();
        trace!("clear_cmd {:?}", clear_cmd);
        let free_cmd = comm
            .rt_alloc(
                std::mem::size_of::<CmdMsg>(),
                std::mem::align_of::<CmdMsg>(),
            )
            .unwrap();
        trace!("free_cmd {:?}", free_cmd);

        let eager_recv_alloc = comm
            .rt_alloc(
                num_pes * EAGER_RING_SIZE * EAGER_SLOT_SIZE,
                std::mem::align_of::<u64>(),
            )
            .unwrap();
        trace!("eager_recv_alloc {:?}", eager_recv_alloc);

        let eager_send_acks_alloc = comm
            .rt_alloc(
                num_pes * std::mem::size_of::<u64>(),
                std::mem::align_of::<u64>(),
            )
            .unwrap();
        trace!("eager_send_acks_alloc {:?}", eager_send_acks_alloc);

        let cq = InnerCQ::new(
            send_buffer.clone(),
            recv_buffer.clone(),
            alloc_buffer.clone(),
            panic_buffer.clone(),
            eager_recv_alloc.clone(),
            eager_send_acks_alloc.clone(),
            comm.clone(),
            scheduler.clone(),
            my_pe,
            num_pes,
            active.clone(),
        );
        trace!("created InnerCQ");
        CQGetEager {
            cq: Arc::new(cq),
            _send_buffer: send_buffer,
            _recv_buffer: recv_buffer,
            _alloc_buffer: alloc_buffer,
            _panic_buffer: panic_buffer,
            _release_cmd: release_cmd,
            _clear_cmd: clear_cmd,
            _free_cmd: free_cmd,
            _eager_recv_alloc: eager_recv_alloc,
            _eager_send_acks_alloc: eager_send_acks_alloc,
            _comm: comm,
            scheduler,
            active,
        }
    }

    pub(crate) async fn send_alloc(&self, min_size: usize) {
        self.cq.send_alloc(min_size).await;
    }

    pub(crate) fn send_panic(&self) {
        self.cq.send_panic();
    }

    pub(crate) async fn send_data(&self, data: SerializedData, dst: usize) {
        if data.len() > 0
            && data.len() <= EAGER_DATA_SIZE
            && let Some(seq) = self.cq.try_claim_eager_slot(dst)
        {
            self.cq
                .send_eager(data.ser_data_bytes.clone(), dst, seq)
                .await;
            // send_eager awaits the PUT — data is safe to drop here, no Free ack needed
            return;
        }
        let hash = crate::lamellae::next_msg_hash();
        let data_slice = data.ser_data_bytes.clone();
        data.leak_alloc()
            .leak()
            .expect("failed to leak alloc in send_data");
        self.cq.send(data_slice, dst, hash).await;
    }

    pub(crate) async fn send_vec(&self, vec_data: Vec<u8>, dst: usize) {
        trace!(
            "sending vec_data of len {:?} to dst {:?}",
            vec_data.len(),
            dst
        );
        if !vec_data.is_empty()
            && vec_data.len() <= EAGER_DATA_SIZE
            && let Some(seq) = self.cq.try_claim_eager_slot(dst)
        {
            self.cq.send_eager_vec(vec_data, dst, seq).await;
            return;
        }
        // Rendezvous fallback: copy into registered memory and send via GET.
        let mut data = self
            .cq
            .comm
            .rt_alloc_uninit(vec_data.len(), std::mem::align_of::<u8>());
        while data.is_err() {
            crate::utils::yield_now().await;
            data = self
                .cq
                .comm
                .rt_alloc_uninit(vec_data.len(), std::mem::align_of::<u8>());
        }
        let data = data.unwrap();
        // SAFETY: `data` is the `vec_data.len()`-byte runtime allocation `rt_alloc_uninit` just returned, so it is
        // valid for the writes, nothing else refers to it yet, and it cannot overlap `vec_data`.
        let data_ptr = unsafe { data.as_mut_ptr::<u8>() };
        // SAFETY: as above.
        unsafe { std::ptr::copy_nonoverlapping(vec_data.as_ptr(), data_ptr, vec_data.len()) };
        let data_slice = data.as_comm_slice::<u8>().clone();
        let hash = crate::lamellae::next_msg_hash();
        data.leak().expect("failed to leak alloc in send_vec");
        self.cq.send(data_slice, dst, hash).await;
    }

    pub(crate) fn wait_all_print(&self) {
        println!("command queue");
        println!(
            "sends {:?}",
            print_stats!(
                PE_SENDS
                    .iter()
                    .map(|x| x
                        .iter()
                        .map(|y| y.load(Ordering::SeqCst))
                        .collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            )
        );
        println!(
            "recvs {:?}",
            print_stats!(
                PE_RECVS
                    .iter()
                    .map(|x| x
                        .iter()
                        .map(|y| y.load(Ordering::SeqCst))
                        .collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            )
        );
        for pe in 0..self.cq.num_pes {
            let mut sends = Vec::new();
            stats!(
                sends = PE_SENDS
                    .iter()
                    .map(|x| x[pe].load(Ordering::SeqCst))
                    .collect::<Vec<_>>()
            );
            let mut recvs = Vec::new();
            stats!(
                recvs = PE_RECVS
                    .iter()
                    .map(|x| x[pe].load(Ordering::SeqCst))
                    .collect::<Vec<_>>()
            );
            println!("PE {pe} sends: {:?} recvs: {:?}", sends, recvs);
            let send_buffer = self.cq.send_buffer[pe].lock_blocking();
            let recv_buffer = self.cq.recv_buffer[pe].read();
            println!(
                "recv_buffer ptr for pe {pe}: {:x}",
                recv_buffer.usize_addr()
            );
            println!(
                "send_buffer ptr for pe {pe}: {:x}",
                send_buffer.usize_addr()
            );
            println!("recv buffer: {:?}", recv_buffer[0]);
            println!("send buffer: {:?}", send_buffer[0]);
        }
        println!("finished command queue wait_all_print");
    }

    pub(crate) async fn alloc_task(&self) {
        // let mut timer = std::time::Instant::now();
        let print = false;
        while self.scheduler.active(0)
            && self.active.load(Ordering::SeqCst) != CmdQStatus::Panic as u8
        {
            // if timer.elapsed().as_secs_f64() > 10.0 {
            //     trace!("alloc_task still running");
            //     timer = std::time::Instant::now();
            //     print = true;
            // }
            self.cq.check_alloc(print).await;
            // print = false;
            // crate::utils::yield_now().await;
            async_io::Timer::after(std::time::Duration::from_millis(10)).await;
        }
    }

    pub(crate) async fn panic_task(&self) {
        let mut panic = false;
        while self.scheduler.active(0) && !panic {
            panic = self.cq.check_panic();
            async_io::Timer::after(std::time::Duration::from_millis(1000)).await;
        }
        if panic {
            warn!("received panic from other PE");
            panic!("received panic from other PE");
        }
    }

    pub(crate) async fn recv_data(&self, lamellae: Arc<Lamellae>) {
        let comm = lamellae.comm();
        let num_pes = comm.num_pes();
        let my_pe = comm.my_pe();
        let mut timer = std::time::Instant::now();
        while self.active.load(Ordering::SeqCst) == CmdQStatus::Active as u8
            || !self.cq.empty().await
            || self.scheduler.active(0)
        {
            if timer.elapsed().as_secs_f64() > 5.0 {
                trace!(
                    "recv_data still running -- cq empty? {:?}  scheduler active? {:?}",
                    self.cq.empty().await,
                    self.scheduler.active(0)
                );
                timer = std::time::Instant::now();
            }
            for src in 0..num_pes {
                if src != my_pe {
                    // --- Eager path: poll ring slot before checking rendezvous buffer ---
                    {
                        let head = self.cq.eager_recv_head[src].load(Ordering::Relaxed);
                        let slot_idx = head % EAGER_RING_SIZE;
                        let byte_offset = (src * EAGER_RING_SIZE + slot_idx) * EAGER_SLOT_SIZE;
                        let magic_addr =
                            self.cq.eager_recv_alloc_addr + byte_offset + EAGER_DATA_SIZE;
                        // SAFETY: slot `slot_idx` of `src`'s ring lies inside the `num_pes * EAGER_RING_SIZE * EAGER_SLOT_SIZE`-byte
                        // receive ring `InnerCQ` owns; its magic word, at `EAGER_DATA_SIZE` (a multiple of 8) into the slot, is aligned.
                        // `src` writes it remotely, hence the volatile read.
                        let magic = unsafe { (magic_addr as *const u64).read_volatile() };
                        // The slot is taken only when its magic carries the expected sequence number and the data
                        // matches the magic's checksum (see `flag_check`); otherwise it is polled again later.
                        if magic != 0 && flag_check::is_seq(magic, head) {
                            // the fence keeps the reads of the data from being ordered before the flag's read
                            std::sync::atomic::fence(Ordering::Acquire);
                            let size = flag_check::len(magic);
                            // the size comes from the peer: never copy past the slot
                            assert!(
                                size <= EAGER_DATA_SIZE,
                                "eager message of {size} bytes from PE {src} exceeds its slot"
                            );
                            let data_addr = self.cq.eager_recv_alloc_addr + byte_offset;
                            // SAFETY: `data_addr` is the start of the slot's `EAGER_DATA_SIZE` data bytes in the receive ring, and
                            // `size <= EAGER_DATA_SIZE` (asserted).
                            if unsafe { flag_check::data_ok(magic, data_addr) } {
                                // Allocate output SerializedData and copy from ring slot.
                                let ser_data = loop {
                                    match self.cq.comm.new_serialized_data(size) {
                                        Ok(sd) => break sd,
                                        Err(_) => {
                                            self.cq.send_alloc(size).await;
                                            self.cq.comm.thread_flush();
                                            crate::utils::yield_now().await;
                                        }
                                    }
                                };
                                // SAFETY: the slot data is `size <= EAGER_DATA_SIZE` bytes at `data_addr` (asserted), in place since the magic was
                                // seen (fence above); `ser_data` is a fresh `size`-byte allocation, so it is valid for the writes and disjoint.
                                unsafe {
                                    std::ptr::copy_nonoverlapping(
                                        data_addr as *const u8,
                                        ser_data.ser_data_bytes.usize_addr() as *mut u8,
                                        size,
                                    );
                                }
                                // Zero the magic field so the slot can be reused.
                                // SAFETY: the magic word read above (in bounds, aligned); `src` does not reuse the slot until our ack.
                                unsafe { (magic_addr as *mut u64).write_volatile(0u64) };
                                self.cq.eager_recv_head[src].fetch_add(1, Ordering::SeqCst);
                                let processed = self.cq.eager_recv_processed[src]
                                    .fetch_add(1, Ordering::SeqCst)
                                    + 1;
                                self.cq.send_eager_ack(src, processed);
                                stats!(self.cq.recv_cnt.fetch_add(1, Ordering::SeqCst));
                                stats!(PE_RECVS[1][src].fetch_add(1, Ordering::SeqCst));
                                self.scheduler.submit_remote_am(ser_data, &lamellae);
                            }
                        }
                    }

                    // --- Rendezvous path: GET-based protocol for large messages ---
                    if let Some(cmd) = self.cq.ready(src) {
                        trace!("recv_data {:?}", cmd);
                        match cmd.cmd {
                            Cmd::Alloc => panic!("should not encounter alloc here"),
                            Cmd::Panic => panic!("should not encounter panic here"),
                            Cmd::Clear | Cmd::Release | Cmd::Free => {
                                panic!(
                                    "should not be possible to see cmd clear, release, or free here"
                                )
                            }
                            Cmd::Tx => {
                                trace!("got tx from {src}");
                                let cq = self.cq.clone();
                                let lamellae = lamellae.clone();
                                let scheduler1 = self.scheduler.clone();
                                let task = async move {
                                    let msg_id = MSG_ID.fetch_add(1, Ordering::SeqCst);
                                    debug!("getting cmd from {src} {:?} msg_id: {msg_id}", cmd);
                                    let work_data = cq.get_cmd(src, cmd, msg_id, &lamellae).await;
                                    debug!("msg_id: {msg_id} submitting remote am from {src}");
                                    scheduler1.submit_remote_am(work_data, &lamellae);
                                    cq.send_free(src, cmd);
                                };
                                self.scheduler.submit_io_task(task);
                            }
                        }
                    }
                }
            }

            comm.background_flush();
            self.cq.cleanup_transfers();
            crate::utils::yield_now().await;
        }
        self.active
            .store(CmdQStatus::Finished as u8, Ordering::SeqCst);
    }

    pub(crate) fn mem_per_pe() -> usize {
        4 * std::mem::size_of::<CmdMsg>()
            + EAGER_RING_SIZE * EAGER_SLOT_SIZE
            + std::mem::size_of::<u64>()
    }

    pub(crate) fn available_to_send(&self, pe: usize) -> bool {
        self.cq.available_to_send(pe)
    }
}

#[lamellar_prof::prof]
impl Drop for CQGetEager {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop CQGetEager");
        debug!(
            "sends {:?}",
            print_stats!(
                PE_SENDS
                    .iter()
                    .map(|x| x
                        .iter()
                        .map(|y| y.load(Ordering::SeqCst))
                        .collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            )
        );
        debug!(
            "recvs {:?}",
            print_stats!(
                PE_RECVS
                    .iter()
                    .map(|x| x
                        .iter()
                        .map(|y| y.load(Ordering::SeqCst))
                        .collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            )
        );
        trace!(target: "drop", "end drop CQGetEager");
    }
}
