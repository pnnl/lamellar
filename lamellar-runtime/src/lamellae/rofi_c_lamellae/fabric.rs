extern crate libc;

use crate::lamellae::FabricError;
use crate::lamellae::comm::alloc::CommAllocAddr;
use crate::lamellae::{
    AllocError, AllocResult, AllocationType, CommAlloc, CommAllocInner, FabricResult, RdmaResult,
    calc_alloc_padding_size_align, decode_padding, decode_ref_count, decrement_ref_count,
    encode_ref_count_and_padding, increment_ref_count,
};
use crate::lamellar_alloc::BTreeAlloc;

use crate::lamellar_alloc::LamellarAlloc;
use std::any::TypeId;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tracing::{error, trace};

/// What ROFI's calls return once its wait deadline has run out on this PE (`-FI_ETIMEDOUT`; see ROFI.md, "Wait deadline").
const ROFI_ETIMEDOUT: i32 = -110;

/// ROFI's opt-in wait deadline, `ROFI_WAIT_TIMEOUT_MS`, parsed as `rofi_init` parses it (`rofi_transport_parse_wait_timeout`):
/// unset, empty, 0 or not a plain decimal number of milliseconds means no deadline. ROFI warns about a bad value itself.
pub(crate) fn rofi_wait_timeout_ms() -> Option<u64> {
    parse_wait_timeout_ms(std::env::var("ROFI_WAIT_TIMEOUT_MS").ok().as_deref())
}

fn parse_wait_timeout_ms(v: Option<&str>) -> Option<u64> {
    let v = v?;
    // strtoull skips leading white space; ROFI rejects a sign (it checks the first byte), trailing bytes and overflow
    let digits = v.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    if v.starts_with(['-', '+']) || digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let ms = digits.parse::<u64>().ok()?;
    (ms != 0).then_some(ms)
}

#[cfg(test)]
mod wait_timeout_tests {
    use super::parse_wait_timeout_ms as p;

    #[test]
    fn parses_like_rofi() {
        assert_eq!(p(None), None);
        assert_eq!(p(Some("")), None);
        assert_eq!(p(Some("0")), None);
        assert_eq!(p(Some("5000")), Some(5000));
        assert_eq!(p(Some(" 5000")), Some(5000));
        assert_eq!(p(Some("5000ms")), None);
        assert_eq!(p(Some("5000 ")), None);
        assert_eq!(p(Some("-5")), None);
        assert_eq!(p(Some("+5")), None);
        assert_eq!(p(Some("abc")), None);
        assert_eq!(p(Some("99999999999999999999999")), None); // ERANGE in strtoull: ROFI ignores it
    }
}

#[derive(Debug)]
pub(crate) struct RofiC {
    pub(crate) num_pes: usize,
    pub(crate) my_pe: usize,
    mem_regions: Arc<Mutex<Vec<RofiCAlloc>>>,
    wait_flag: Arc<AtomicBool>,
    wait_cnt_cur: Arc<AtomicUsize>,
    wait_cnt_fin: Arc<AtomicUsize>,
}

impl RofiC {
    pub(crate) fn new(provider: Option<&str>, domain: Option<&str>) -> FabricResult<Arc<Self>> {
        let prov = provider.unwrap_or("");
        let dom = domain.unwrap_or("");
        // rofi opens its own libfabric endpoint, so it needs the same guard against stale registrations as the
        // libfabric lamellae (see comm::ofi_mr_cache); it has to run before rofi_init opens the fabric
        crate::lamellae::comm::ofi_mr_cache::configure_mr_cache_monitor(
            crate::lamellae::comm::ofi_mr_cache::launcher_rank(),
        );
        if let Err(_) = crate::lamellae::rofi_c_lamellae::rofi::rofi_c_init(prov, dom) {
            return Err(FabricError::InitError(1));
        }
        // every PE is in startup here: join the world's collective group now, not at the first collective (see rofi_c_collective_join)
        crate::lamellae::rofi_c_lamellae::rofi::rofi_c_collective_join(None);
        let num_pes = crate::lamellae::rofi_c_lamellae::rofi::rofi_c_get_size();
        let my_pe = crate::lamellae::rofi_c_lamellae::rofi::rofi_c_get_id();
        let world = Arc::new(RofiC {
            num_pes,
            my_pe,
            mem_regions: Arc::new(Mutex::new(Vec::new())),
            wait_flag: Arc::new(AtomicBool::new(false)),
            // Starts at 1, not 0: try_wait's elect-one-waiter check is `my_cnt > fin`. If both
            // started at 0, ticket #0 would see 0 > 0 == false and skip the real cntr wait,
            // returning as already-covered before anything had actually drained.
            wait_cnt_cur: Arc::new(AtomicUsize::new(1)),
            wait_cnt_fin: Arc::new(AtomicUsize::new(0)),
        });
        Ok(world)
    }
    pub(crate) fn atomic_avail<T: 'static>(&self) -> bool {
        let t = TypeId::of::<T>();
        if t == TypeId::of::<f32>() || t == TypeId::of::<f64>() {
            return false;
        }
        crate::lamellae::rofi_c_lamellae::rofi::rofi_c_atomic_avail::<T>()
    }
    pub(crate) fn atomic_op_avail<T: 'static>(
        &self,
        op: crate::lamellae::comm::atomic::AtomicOpType,
    ) -> bool {
        crate::lamellae::rofi_c_lamellae::rofi::rofi_c_atomic_op_avail::<T>(op)
    }
    pub(crate) fn alloc(
        &self,
        size: usize,
        alloc: AllocationType,
        align: usize,
    ) -> AllocResult<RofiCAlloc> {
        // compute padding and adjusted data size
        let (padding, data_size, _align) = calc_alloc_padding_size_align(size, align);

        let team = match &alloc {
            AllocationType::Sub(pes) => Some(Arc::new(pes.clone())),
            _ => None,
        };

        // call into the rofi C allocator (allocate total bytes including refcount/padding)
        let base_ptr = crate::lamellae::rofi_c_lamellae::rofi::rofi_c_alloc(data_size, alloc)?;

        // construct RofiCAlloc using the constructor that expects the original user data size
        let alloc_info = RofiCAlloc::new(
            base_ptr,
            size,
            padding,
            self.my_pe,
            self.num_pes,
            AllocTable::Fabric(self.mem_regions.clone()),
            self.wait_flag.clone(),
            self.wait_cnt_cur.clone(),
            self.wait_cnt_fin.clone(),
            team,
        )?;

        // register in mem_regions
        let mut regions = self.mem_regions.lock().unwrap();
        regions.push(alloc_info.clone());
        Ok(alloc_info)
    }
    /// Collectively registers `len` bytes at `ptr` (memory the caller owns and never frees through here), exchanging the PEs'
    /// addresses and keys. Every PE calls this in the same order; `ptr` may differ between PEs.
    pub(crate) fn register_external(&self, ptr: *mut u8, len: usize) -> AllocResult<RofiCAlloc> {
        crate::lamellae::rofi_c_lamellae::rofi::rofi_c_register_external(ptr, len)?;
        let alloc = RofiCAlloc::new_external(
            ptr,
            len,
            self.my_pe,
            self.num_pes,
            AllocTable::Fabric(self.mem_regions.clone()),
            self.wait_flag.clone(),
            self.wait_cnt_cur.clone(),
            self.wait_cnt_fin.clone(),
        );
        let mut regions = self.mem_regions.lock().unwrap();
        regions.push(alloc.clone());
        Ok(alloc)
    }
    pub(crate) fn get_alloc_from_start_addr(&self, addr: CommAllocAddr) -> AllocResult<RofiCAlloc> {
        let regions = self.mem_regions.lock().unwrap();
        for a in regions.iter() {
            if a.start() == addr.0 {
                return Ok(a.clone());
            }
        }
        Err(AllocError::LocalNotFound(addr))
    }
    #[expect(dead_code)]
    pub(crate) fn clear_allocs(&self) -> Result<(), ()> {
        let mut allocs = self.mem_regions.lock().unwrap();
        // RofiCAlloc's Drop impl will handle freeing
        allocs.clear();
        Ok(())
    }

    pub(crate) fn barrier(&self) -> Result<(), ()> {
        crate::lamellae::rofi_c_lamellae::rofi::rofi_c_barrier();
        Ok(())
    }
    pub(crate) fn local_addr(&self, remote_pe: usize, remote_addr: usize) -> AllocResult<usize> {
        crate::lamellae::rofi_c_lamellae::rofi::rofi_c_local_addr(remote_pe, remote_addr)
    }

    pub(crate) fn one_sided_alloc_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
        num_bytes: usize,
    ) -> CommAlloc {
        if let Ok(local_addr) =
            crate::lamellae::rofi_c_lamellae::rofi::rofi_c_local_addr(remote_pe, remote_addr)
        {
            let regions = self.mem_regions.lock().unwrap();
            for a in regions.iter() {
                let start = a.start();
                if start <= local_addr && local_addr + num_bytes <= start + a.num_bytes() {
                    let offset = local_addr - start;
                    if let Ok(sub) = a.sub_alloc(offset, num_bytes) {
                        return OneSidedRofiCAlloc { alloc: sub }.into();
                    }
                }
            }
        }
        panic!(
            "unable to find allocation for remote pe: {} addr: {:x} num_bytes: {}",
            remote_pe, remote_addr, num_bytes
        );
    }

    pub(crate) fn local_alloc_and_offset_from_remote_pe_and_addr(
        &self,
        remote_pe: usize,
        remote_addr: usize,
    ) -> Option<(CommAlloc, usize)> {
        if let Ok(local_addr) =
            crate::lamellae::rofi_c_lamellae::rofi::rofi_c_local_addr(remote_pe, remote_addr)
        {
            let regions = self.mem_regions.lock().unwrap();
            for a in regions.iter() {
                let start = a.start();
                if start <= local_addr && local_addr < start + a.num_bytes() {
                    let offset = local_addr - start;
                    return Some((a.clone().into(), offset));
                }
            }
        }
        None
    }

    pub(crate) fn remote_addr(&self, pe: usize, local_addr: usize) -> AllocResult<usize> {
        crate::lamellae::rofi_c_lamellae::rofi::rofi_c_remote_addr(pe, local_addr)
    }

    pub(crate) fn wait_all(&self) -> Result<(), ()> {
        let my_cnt = self.wait_cnt_cur.fetch_add(1, Ordering::SeqCst);
        while let Err(_) =
            self.wait_flag
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        {
            std::thread::yield_now();
        }
        if my_cnt > self.wait_cnt_fin.load(Ordering::SeqCst) {
            // A failed wait (an operation completed in error, or ROFI's wait deadline ran out) means data this PE is about
            // to read may never have arrived; stop here rather than go on with it, as `RofiCAlloc::wait` does.
            let ret = crate::lamellae::rofi_c_lamellae::rofi::rofi_c_wait();
            if ret != 0 {
                self.wait_flag.store(false, Ordering::SeqCst);
                panic!("rofi_c_wait failed with error code: {ret}");
            }
            self.wait_cnt_fin.fetch_max(my_cnt, Ordering::SeqCst);
        }
        self.wait_flag.store(false, Ordering::SeqCst);
        Ok(())
    }

    #[expect(dead_code)]
    pub(crate) fn thread_wait(&self) -> Result<(), ()> {
        let my_cnt = self.wait_cnt_cur.fetch_add(1, Ordering::SeqCst);
        while let Err(_) =
            self.wait_flag
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        {
            std::thread::yield_now();
        }
        if my_cnt > self.wait_cnt_fin.load(Ordering::SeqCst) {
            // A failed wait (an operation completed in error, or ROFI's wait deadline ran out) means data this PE is about
            // to read may never have arrived; stop here rather than go on with it, as `RofiCAlloc::wait` does.
            let ret = crate::lamellae::rofi_c_lamellae::rofi::rofi_c_wait();
            if ret != 0 {
                self.wait_flag.store(false, Ordering::SeqCst);
                panic!("rofi_c_wait failed with error code: {ret}");
            }
            self.wait_cnt_fin.fetch_max(my_cnt, Ordering::SeqCst);
        }
        self.wait_flag.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) fn progress_all(&self) -> Result<(), ()> {
        // Other flush errors are CQ error entries of failed operations, which their waits report; ignored here as before.
        // ROFI_ETIMEDOUT means ROFI has failed on this PE (its wait deadline, ROFI_WAIT_TIMEOUT_MS, ran out): no later
        // operation can complete, so a loop that keeps flushing while it waits for remote data would spin for good.
        let ret = crate::lamellae::rofi_c_lamellae::rofi::rofi_c_flush();
        if ret == ROFI_ETIMEDOUT {
            panic!(
                "rofi_c: ROFI failed on this PE (wait deadline ROFI_WAIT_TIMEOUT_MS ran out; a peer has probably failed)"
            );
        }
        Ok(())
    }

    #[expect(dead_code)]
    pub(crate) fn thread_progress(&self) -> Result<(), ()> {
        let _ = crate::lamellae::rofi_c_lamellae::rofi::rofi_c_flush();
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) enum AllocTable {
    Fabric(Arc<Mutex<Vec<RofiCAlloc>>>),
    Runtime(BTreeAlloc, usize, Arc<Mutex<Vec<RofiCAlloc>>>),
}

pub(crate) struct RofiCAlloc {
    pub(crate) base_data: *mut u8,
    pub(crate) base_data_num_bytes: usize,
    pub(crate) sub_data: *mut u8,
    pub(crate) sub_data_num_bytes: usize,
    pub(crate) my_pe: usize,
    pub(crate) num_pes: usize,
    fabric_ref_cnt_offset: usize,
    rt_ref_cnt_offset: usize,
    alloc_table: AllocTable,
    wait_flag: Arc<AtomicBool>,
    wait_cnt_cur: Arc<AtomicUsize>,
    wait_cnt_fin: Arc<AtomicUsize>,
    /// The PEs (world ids, in team order) the allocation spans, `None` when it spans all of them. Collectives run over this.
    team: Option<Arc<Vec<usize>>>,
    /// The fabric reference count of an allocation over memory the caller owns (`Rofi::register_external`). Such memory cannot
    /// hold the count the way the memory ROFI allocates does, so it lives here, shared by every clone.
    ext_ref_cnt: Option<Arc<AtomicUsize>>,
}

impl std::fmt::Debug for RofiCAlloc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let fabric_ref_count = self.fabric_ref_cnt().load(Ordering::SeqCst);
        let mut temp = f.debug_struct("RofiCAlloc");
        temp.field(
            "sub_data",
            &format_args!(
                "{:p}-{:p}, {}",
                self.sub_data,
                self.sub_data.wrapping_add(self.sub_data_num_bytes),
                self.sub_data_num_bytes
            ),
        )
        .field(
            "base_data",
            &format_args!(
                "{:p}-{:p}, {}",
                self.base_data,
                self.base_data.wrapping_add(self.base_data_num_bytes),
                self.base_data_num_bytes
            ),
        )
        .field("my_pe", &self.my_pe)
        .field("num_pes", &self.num_pes)
        .field(
            "fabric_ref_cnt_offset",
            &format_args!(
                "{} ({:?}): {}",
                self.fabric_ref_cnt_offset,
                unsafe { self.base_data.add(self.fabric_ref_cnt_offset) as *const AtomicUsize },
                fabric_ref_count
            ),
        );
        if let AllocTable::Runtime(_, _, _) = &self.alloc_table {
            let rt_ref_count = unsafe {
                AtomicUsize::from_ptr(self.base_data.add(self.rt_ref_cnt_offset).cast::<usize>())
                    .load(Ordering::SeqCst)
            };
            let padding = decode_padding(rt_ref_count);
            let rt_ref_count = decode_ref_count(rt_ref_count);
            temp.field(
                "rt_ref_cnt_offset",
                &format_args!(
                    "{} ({:?}): {}, {}",
                    self.rt_ref_cnt_offset,
                    unsafe { self.base_data.add(self.rt_ref_cnt_offset) as *const AtomicUsize },
                    rt_ref_count,
                    padding,
                ),
            );
        }
        temp.finish()
    }
}

impl Clone for RofiCAlloc {
    fn clone(&self) -> Self {
        trace!(
            "RofiCAlloc::clone start base={:p} sub={:p} bytes={}",
            self.base_data, self.sub_data, self.sub_data_num_bytes
        );
        let fab = self.increment_fabric_ref_count();
        trace!("RofiCAlloc::clone incremented fabric_ref_count={}", fab);
        if let AllocTable::Runtime(_, _, _) = &self.alloc_table {
            let rt = self.increment_rt_ref_count();
            trace!("RofiCAlloc::clone incremented rt_ref_count={}", rt);
        }
        RofiCAlloc {
            base_data: self.base_data,
            base_data_num_bytes: self.base_data_num_bytes,
            sub_data: self.sub_data,
            sub_data_num_bytes: self.sub_data_num_bytes,
            my_pe: self.my_pe,
            num_pes: self.num_pes,
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: self.rt_ref_cnt_offset,
            alloc_table: self.alloc_table.clone(),
            wait_flag: self.wait_flag.clone(),
            wait_cnt_cur: self.wait_cnt_cur.clone(),
            wait_cnt_fin: self.wait_cnt_fin.clone(),
            team: self.team.clone(),
            ext_ref_cnt: self.ext_ref_cnt.clone(),
        }
    }
}

unsafe impl Sync for RofiCAlloc {}
unsafe impl Send for RofiCAlloc {}

impl RofiCAlloc {
    pub(crate) fn start(&self) -> usize {
        self.sub_data as usize
    }

    // #[allow(private_interfaces)]
    pub(crate) fn new(
        base_data: *mut u8,
        data_num_bytes: usize,
        padding: usize,
        my_pe: usize,
        num_pes: usize,
        alloc_table: AllocTable,
        wait_flag: Arc<AtomicBool>,
        wait_cnt_cur: Arc<AtomicUsize>,
        wait_cnt_fin: Arc<AtomicUsize>,
        team: Option<Arc<Vec<usize>>>,
    ) -> AllocResult<RofiCAlloc> {
        // data_num_bytes here is the user-requested data size (without refcount/padding)
        let fabric_ref_cnt_offset = data_num_bytes + padding; // offset within base where refcount stored
        let rt_ref_cnt_offset = fabric_ref_cnt_offset;
        let sub_data = base_data;

        // num_bytes() must report the original user-requested size, not size+padding,
        // since padding now absorbs full alignment slack (see calc_alloc_padding_size_align)
        let base_data_num_bytes = data_num_bytes;

        let alloc = RofiCAlloc {
            base_data,
            base_data_num_bytes,
            sub_data,
            sub_data_num_bytes: base_data_num_bytes,
            my_pe,
            num_pes,
            fabric_ref_cnt_offset,
            rt_ref_cnt_offset,
            alloc_table,
            wait_flag,
            wait_cnt_cur,
            wait_cnt_fin,
            team,
            ext_ref_cnt: None,
        };

        // initialize ref count: 1 with padding
        let encoded = encode_ref_count_and_padding(1, padding);
        unsafe {
            AtomicUsize::from_ptr(
                alloc
                    .base_data
                    .add(alloc.fabric_ref_cnt_offset)
                    .cast::<usize>(),
            )
            .store(encoded, Ordering::SeqCst);
        }

        trace!(target: "rofi", "RofiCAlloc::new base={:p} base_bytes={} sub={:p} sub_bytes={} padding={} my_pe={} num_pes={}", base_data, base_data_num_bytes, sub_data, base_data_num_bytes, padding, my_pe, num_pes);
        Ok(alloc)
    }

    /// An allocation over `len` bytes at `base_data` that the caller owns and ROFI has registered (`rofi_c_register_external`).
    /// Nothing is stored in the memory: the reference count lives in the allocation, and releasing the last reference only
    /// deregisters the region.
    pub(crate) fn new_external(
        base_data: *mut u8,
        len: usize,
        my_pe: usize,
        num_pes: usize,
        alloc_table: AllocTable,
        wait_flag: Arc<AtomicBool>,
        wait_cnt_cur: Arc<AtomicUsize>,
        wait_cnt_fin: Arc<AtomicUsize>,
    ) -> RofiCAlloc {
        RofiCAlloc {
            base_data,
            base_data_num_bytes: len,
            sub_data: base_data,
            sub_data_num_bytes: len,
            my_pe,
            num_pes,
            fabric_ref_cnt_offset: 0,
            rt_ref_cnt_offset: 0,
            alloc_table,
            wait_flag,
            wait_cnt_cur,
            wait_cnt_fin,
            team: None,
            ext_ref_cnt: Some(Arc::new(AtomicUsize::new(encode_ref_count_and_padding(
                1, 0,
            )))),
        }
    }

    pub(crate) fn num_bytes(&self) -> usize {
        self.sub_data_num_bytes
    }

    /// The PEs collectives on this allocation run over (`None`: all of them).
    pub(crate) fn team_pes(&self) -> Option<&[usize]> {
        self.team.as_ref().map(|team| team.as_slice())
    }

    /// The world PEs the allocation spans, in order (all of them for a world allocation, the members for a sub-team's).
    pub(crate) fn all_pes(&self) -> Vec<usize> {
        match &self.team {
            Some(team) => team.as_ref().clone(),
            None => (0..self.num_pes).collect(),
        }
    }

    /// Number of PEs the allocation spans.
    pub(crate) fn team_size(&self) -> usize {
        self.team.as_ref().map_or(self.num_pes, |team| team.len())
    }

    /// This PE's team PE within the allocation's PEs.
    pub(crate) fn team_pe(&self) -> usize {
        match &self.team {
            Some(team) => team
                .iter()
                .position(|pe| *pe == self.my_pe)
                .expect("this PE is not part of the allocation's team"),
            None => self.my_pe,
        }
    }

    pub(crate) fn sub_alloc(&self, offset: usize, len: usize) -> AllocResult<RofiCAlloc> {
        if offset + len > self.sub_data_num_bytes {
            return Err(AllocError::InvalidSubAlloc(offset, len));
        }
        let new_data = unsafe { self.sub_data.add(offset) };
        trace!(
            "RofiCAlloc::sub_alloc offset={} len={} base={:p} sub={:p}",
            offset, len, self.base_data, self.sub_data
        );
        let fab = self.increment_fabric_ref_count();
        trace!("RofiCAlloc::sub_alloc fabric_ref_count={}", fab);
        if let AllocTable::Runtime(_, _, _) = &self.alloc_table {
            let rt = self.increment_rt_ref_count();
            trace!("RofiCAlloc::sub_alloc rt_ref_count={}", rt);
        }
        let alloc = RofiCAlloc {
            base_data: self.base_data,
            base_data_num_bytes: self.base_data_num_bytes,
            sub_data: new_data,
            sub_data_num_bytes: len,
            my_pe: self.my_pe,
            num_pes: self.num_pes,
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: self.rt_ref_cnt_offset,
            alloc_table: self.alloc_table.clone(),
            wait_flag: self.wait_flag.clone(),
            wait_cnt_cur: self.wait_cnt_cur.clone(),
            wait_cnt_fin: self.wait_cnt_fin.clone(),
            team: self.team.clone(),
            ext_ref_cnt: self.ext_ref_cnt.clone(),
        };
        trace!(target: "rofi", "RofiCAlloc::sub_alloc created sub base={:p} sub={:p} bytes={}", alloc.base_data, alloc.sub_data, alloc.sub_data_num_bytes);
        Ok(alloc)
    }

    pub(crate) fn rt_alloc(
        &self,
        alloc_table: BTreeAlloc,
        offset: usize,
        padding: usize,
        len: usize,
    ) -> AllocResult<RofiCAlloc> {
        if offset + len > self.sub_data_num_bytes {
            return Err(AllocError::InvalidSubAlloc(offset, len));
        }
        // we add a new ref count at the end of this allocation for the runtime allocation
        let new_data_bytes = len - padding - std::mem::size_of::<AtomicUsize>();
        let new_data = unsafe { self.sub_data.add(offset) };

        trace!(
            "RofiCAlloc::rt_alloc offset={} len={} padding={} base={:p}",
            offset, len, padding, self.base_data
        );
        let fab = self.increment_fabric_ref_count();
        trace!("RofiCAlloc::rt_alloc incremented fabric_ref_count={}", fab);
        let ref_cnt_offset = offset + new_data_bytes + padding;
        let encoded = encode_ref_count_and_padding(1, padding);

        let allocs = match &self.alloc_table {
            AllocTable::Fabric(at) => at.clone(),
            AllocTable::Runtime(_, _, at) => at.clone(),
        };

        let alloc = RofiCAlloc {
            base_data: self.base_data,
            base_data_num_bytes: self.base_data_num_bytes,
            sub_data: new_data,
            sub_data_num_bytes: new_data_bytes,
            my_pe: self.my_pe,
            num_pes: self.num_pes,
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset, //keep the same ref count offset as the parent allocation if this is actually a rt alloc, it will be updated when converted to a rt_alloc
            alloc_table: AllocTable::Runtime(alloc_table, new_data as usize, allocs),
            wait_flag: self.wait_flag.clone(),
            wait_cnt_cur: self.wait_cnt_cur.clone(),
            wait_cnt_fin: self.wait_cnt_fin.clone(),
            team: self.team.clone(),
            ext_ref_cnt: self.ext_ref_cnt.clone(),
        };
        unsafe {
            AtomicUsize::from_ptr(alloc.base_data.add(alloc.rt_ref_cnt_offset).cast::<usize>())
                .store(encoded, Ordering::SeqCst);
        }
        trace!(target: "rofi", "RofiCAlloc::rt_alloc created rt alloc base={:p} sub={:p} sub_bytes={} rt_ref_offset={}", alloc.base_data, alloc.sub_data, alloc.sub_data_num_bytes, alloc.rt_ref_cnt_offset);
        Ok(alloc)
    }

    pub(crate) fn as_rt_alloc(self, alloc_table: BTreeAlloc) -> AllocResult<Self> {
        let allocs = match &self.alloc_table {
            AllocTable::Fabric(allocs) => allocs.clone(),
            AllocTable::Runtime(_, _, allocs) => allocs.clone(),
        };
        let ref_cnt_offset = ((self.start() - self.base_data as usize) + self.num_bytes())
            - std::mem::size_of::<AtomicUsize>();
        let encoded_ref_count = unsafe {
            AtomicUsize::from_ptr(self.base_data.add(ref_cnt_offset).cast::<usize>())
                .load(Ordering::SeqCst)
        };
        let padding = decode_padding(encoded_ref_count);

        let alloc = RofiCAlloc {
            base_data: self.base_data,
            base_data_num_bytes: self.base_data_num_bytes,
            sub_data: self.sub_data,
            sub_data_num_bytes: self.sub_data_num_bytes
                - padding
                - std::mem::size_of::<AtomicUsize>(),
            my_pe: self.my_pe,
            num_pes: self.num_pes,
            fabric_ref_cnt_offset: self.fabric_ref_cnt_offset,
            rt_ref_cnt_offset: ref_cnt_offset,
            alloc_table: AllocTable::Runtime(alloc_table, self.sub_data as usize, allocs),
            wait_flag: self.wait_flag.clone(),
            wait_cnt_cur: self.wait_cnt_cur.clone(),
            wait_cnt_fin: self.wait_cnt_fin.clone(),
            team: self.team.clone(),
            ext_ref_cnt: self.ext_ref_cnt.clone(),
        };

        trace!(target: "rofi", "RofiCAlloc::as_rt_alloc base={:p} sub={:p} new_sub_bytes={} rt_ref_offset={}", alloc.base_data, alloc.sub_data, alloc.sub_data_num_bytes, alloc.rt_ref_cnt_offset);
        Ok(alloc)
    }

    pub(crate) fn leak(self) -> Option<CommAllocAddr> {
        match self.alloc_table {
            AllocTable::Fabric(_) => None,
            AllocTable::Runtime(_, _, _) => {
                let fab = self.increment_fabric_ref_count();
                let rt = self.increment_rt_ref_count();
                trace!(target: "rofi", "RofiCAlloc::leak fabric_ref_count={} rt_ref_count={} addr={:x}", fab, rt, self.start());
                Some(CommAllocAddr(self.start()))
            }
        }
    }

    /// The fabric reference count: in the memory right after the data for memory ROFI allocated, or the shared counter of an
    /// allocation over memory the caller owns.
    fn fabric_ref_cnt(&self) -> &AtomicUsize {
        match &self.ext_ref_cnt {
            Some(cnt) => cnt,
            // SAFETY: ROFI-allocated memory holds an `AtomicUsize` at `fabric_ref_cnt_offset` (written by `new`), valid for as
            // long as any clone of this allocation exists.
            None => unsafe {
                AtomicUsize::from_ptr(
                    self.base_data
                        .add(self.fabric_ref_cnt_offset)
                        .cast::<usize>(),
                )
            },
        }
    }

    pub(crate) fn increment_fabric_ref_count(&self) -> usize {
        increment_ref_count(self.fabric_ref_cnt())
    }

    pub(crate) fn decrement_fabric_ref_count(&self) -> usize {
        decrement_ref_count(self.fabric_ref_cnt())
    }

    pub(crate) fn increment_rt_ref_count(&self) -> usize {
        let ref_count = unsafe {
            AtomicUsize::from_ptr(self.base_data.add(self.rt_ref_cnt_offset).cast::<usize>())
        };
        increment_ref_count(ref_count)
    }

    pub(crate) fn decrement_rt_ref_count(&self) -> usize {
        let ref_count = unsafe {
            AtomicUsize::from_ptr(self.base_data.add(self.rt_ref_cnt_offset).cast::<usize>())
        };
        decrement_ref_count(ref_count)
    }

    pub(crate) fn wait(&self) -> RdmaResult {
        let my_cnt = self.wait_cnt_cur.fetch_add(1, Ordering::SeqCst);
        while let Err(_) =
            self.wait_flag
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        {
            std::thread::yield_now();
        }
        if my_cnt > self.wait_cnt_fin.load(Ordering::SeqCst) {
            let ret = crate::lamellae::rofi_c_lamellae::rofi::rofi_c_wait();
            if ret != 0 {
                panic!("rofi_c_wait failed with error code: {}", ret);
            }
            self.wait_cnt_fin.fetch_max(my_cnt, Ordering::SeqCst);
        }
        self.wait_flag.store(false, Ordering::SeqCst);
        Ok(())
    }

    // KNOWN LIMITATION (revised for the bundled ROFI's R18/R19 waits): this ticket scheme lets many gets be issued
    // concurrently at the Rust level, but in rofi-sys/rofi/src/transport.c the get issue paths
    // (rofi_transport_get_small/_large) and the counter wait (rofi_transport_wait_on_cntr) take the same `rofi->lock`,
    // and a wait holds it until the counts it waits for are reached (ROFI-LOCK1, kept on purpose: nothing can be
    // posted during a wait, so its entry-time target stays correct). So while one thread is inside rofi_c_wait(),
    // other threads' get issue still waits for that mutex. What changed: the wait no longer sleeps in
    // fi_cntr_wait(..., -1); on verbs and other non-CXI providers it polls fi_cntr_read/fi_cntr_readerr and the CQ
    // under the lock (R18; CXI keeps a bounded 10 ms fi_cntr_wait), so a waiter busy-polls until the operations
    // counted when it started have completed, and a wait with nothing outstanding returns without taking the lock
    // (R19). A ROFI built
    // from crates.io rofisys 0.5.2 (or an older ROFI_DIR) still has the old sleeping wait. Releasing the lock between
    // polls is a C ROFI concurrency change (ROFI-LOCK1, not merged); a trylock in rofi_flush is ROFI-FLUSH1.
    pub(crate) fn try_wait(&self, my_cnt_val: &mut Option<usize>) {
        let my_cnt = match my_cnt_val {
            Some(cnt) => *cnt,
            None => self.wait_cnt_cur.fetch_add(1, Ordering::SeqCst),
        };
        if let Err(_) =
            self.wait_flag
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        {
            *my_cnt_val = Some(my_cnt);
        } else {
            if my_cnt > self.wait_cnt_fin.load(Ordering::SeqCst) {
                // println!("RofiCAlloc::try_wait calling rofi_c_wait for alloc {:p}-{:p} bytes={}", self.sub_data, self.sub_data.wrapping_add(self.sub_data_num_bytes), self.sub_data_num_bytes);
                let ret = crate::lamellae::rofi_c_lamellae::rofi::rofi_c_wait();
                if ret != 0 {
                    panic!("rofi_c_wait failed with error code: {}", ret);
                }
                self.wait_cnt_fin.fetch_max(my_cnt, Ordering::SeqCst);
            }
            *my_cnt_val = None;
            self.wait_flag.store(false, Ordering::SeqCst);
        }
    }

    #[expect(dead_code)]
    pub(crate) unsafe fn zeroize_bytes(&self) {
        // SAFETY: sub_data points to sub_data_num_bytes bytes owned by this allocation; the fn contract requires no concurrent access to them.
        let u8_slice =
            unsafe { std::slice::from_raw_parts_mut(self.sub_data, self.sub_data_num_bytes) };
        u8_slice.fill(0);
    }
}

impl Drop for RofiCAlloc {
    fn drop(&mut self) {
        trace!(target: "drop", "drop RofiCAlloc base={:p} sub={:p} bytes={}",
            self.base_data,
            self.sub_data,
            self.sub_data_num_bytes
        );
        let fabric_ref_count = self.decrement_fabric_ref_count();
        trace!(
            "RofiCAlloc::drop after decrement fabric_ref_count={}",
            fabric_ref_count
        );
        match &self.alloc_table {
            AllocTable::Fabric(allocs) => {
                if fabric_ref_count == 2 {
                    trace!(
                        "RofiCAlloc::drop freeing fabric alloc base={:p}",
                        self.base_data
                    );
                    let mut allocs = allocs.lock().unwrap();
                    let len = allocs.len();
                    allocs.retain(|a| a.base_data != self.base_data);
                    if len == allocs.len() {
                        error!("RofiCAlloc::drop failed to free alloc: {:?}", self);
                        panic!("failed to free alloc: {:?}", self);
                    }
                    crate::lamellae::rofi_c_lamellae::rofi::rofi_c_release(self.base_data as usize);
                }
            }
            AllocTable::Runtime(rt_alloc_table, addr, allocs) => {
                let rt_ref_count = self.decrement_rt_ref_count();
                trace!(
                    "RofiCAlloc::drop after decrement rt_ref_count={}",
                    rt_ref_count
                );
                if rt_ref_count == 1 {
                    trace!("RofiCAlloc::drop freeing runtime alloc addr={:x}", addr);
                    rt_alloc_table.free(*addr).expect(&format!(
                        "[{:?}] Error removing from runtime alloc table {:x}",
                        std::thread::current().id(),
                        addr
                    ));
                }
                if fabric_ref_count == 2 {
                    trace!(
                        "RofiCAlloc::drop freeing fabric alloc (runtime) base={:p}",
                        self.base_data
                    );
                    let mut allocs = allocs.lock().unwrap();
                    let len = allocs.len();
                    allocs.retain(|a| a.base_data != self.base_data);
                    if len == allocs.len() {
                        error!("RofiCAlloc::drop failed to free alloc: {:?}", self);
                        panic!("failed to free alloc: {:?}", self);
                    }
                }
            }
        }
        trace!(target: "drop", "end drop RofiCAlloc");
    }
}

impl From<RofiCAlloc> for CommAlloc {
    fn from(alloc: RofiCAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::RofiCAlloc(alloc)),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OneSidedRofiCAlloc {
    pub(crate) alloc: RofiCAlloc,
}

impl OneSidedRofiCAlloc {
    pub(crate) fn start(&self) -> usize {
        self.alloc.start()
    }
    pub(crate) fn num_bytes(&self) -> usize {
        self.alloc.num_bytes()
    }
    pub(crate) fn sub_alloc(&self, offset: usize, size: usize) -> Option<OneSidedRofiCAlloc> {
        self.alloc
            .sub_alloc(offset, size)
            .ok()
            .map(|a| OneSidedRofiCAlloc { alloc: a })
    }
    #[expect(dead_code)]
    pub(crate) fn wait(&self) {
        self.alloc.wait().expect("rofi-c wait failed");
    }
    #[expect(dead_code)]
    pub(crate) fn try_wait(&self, my_cnt: &mut Option<usize>) {
        self.alloc.try_wait(my_cnt);
    }
}

impl From<OneSidedRofiCAlloc> for CommAlloc {
    fn from(alloc: OneSidedRofiCAlloc) -> Self {
        CommAlloc {
            inner_alloc: Arc::new(CommAllocInner::OneSidedRofiCAlloc(alloc)),
        }
    }
}
