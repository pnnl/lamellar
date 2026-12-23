use std::{
    ffi::c_void,
    mem::MaybeUninit,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use super::{Shard, UcxAlloc, UcxBarrier, context::Context, endpoint::Endpoint, error::Error};
use crate::lamellae::comm::error::{AllocError, AllocResult};
use crate::lamellae::ucx_common::{RKeyBuffer, push_token, split_slot};
use lamellar_ucx_sys::*;
use pmi::pmi::Pmi;

use tracing::{debug, trace};

#[derive(Debug, Clone)]
pub(crate) struct RemoteAddressInfo {
    pub(crate) addr: usize,
    /// One unpacked rkey per shard (an rkey is bound to the endpoint it was unpacked against),
    /// behind a single `Arc` so cloning a peer's entry -- done per PE for every runtime
    /// sub-allocation, i.e. on every active message -- costs one atomic, as before sharding.
    pub(crate) rkeys: Arc<Vec<RKey>>,
}

impl RemoteAddressInfo {
    #[inline]
    pub(crate) fn rkey_for(&self, shard: usize) -> &RKey {
        &self.rkeys[shard]
    }
}

fn unpack_all(
    endpoints: &[Arc<Endpoint>],
    extra: &[Shard],
    pe: usize,
    buf: &[u8],
) -> Arc<Vec<RKey>> {
    let mut v = Vec::with_capacity(1 + extra.len());
    v.push(RKey::unpack(&endpoints[pe], buf));
    v.extend(extra.iter().map(|s| RKey::unpack(&s.endpoints[pe], buf)));
    Arc::new(v)
}

/// Copies the `len`-byte record at byte `offset` of `buf`'s local range.
fn exchange_slot(buf: &UcxAlloc, offset: usize, len: usize) -> Vec<u8> {
    let (base, total) = buf.local_range_ptr();
    assert!(
        offset.checked_add(len).is_some_and(|end| end <= total),
        "key-exchange record {offset}..{offset}+{len} exceeds the {total}-byte exchange buffer"
    );
    let mut out = vec![0u8; len];
    // SAFETY: `offset + len <= total` (checked above), so the offset stays inside the live registered range.
    let src = unsafe { base.add(offset) };
    // SAFETY: `src..src + len` is inside the registered range. The callers read only after the barrier that follows
    // every peer's put, so nothing writes the record during the copy; `out` is a separate buffer.
    unsafe { std::ptr::copy_nonoverlapping(src.cast_const(), out.as_mut_ptr(), len) };
    out
}

/// Zeroes `buf`'s local range after a key exchange.
fn clear_exchange_buffer(buf: &UcxAlloc) {
    let (base, total) = buf.local_range_ptr();
    // SAFETY: the live registered range; the callers clear it after reading every record and before the barrier that
    // lets peers start the next exchange, so no peer writes it meanwhile and no reference to it is held.
    unsafe { std::ptr::write_bytes(base, 0, total) };
}

#[derive(Debug, Clone)]
pub(crate) struct MemoryHandle {
    pub(crate) inner: Arc<MemoryHandleInner>,
    pub(crate) addr: usize,
    pub(crate) size: usize,
}

static MEMREGION_CNT: AtomicUsize = AtomicUsize::new(0);

impl MemoryHandle {
    /// The handle's bytes as a `&[T]` (length rounded down to whole `T`s).
    ///
    /// # Safety
    /// The memory is registered for remote access, so peers (and this PE's own one-sided operations) may write it at any
    /// time; a shared slice over it is sound only while the caller knows no such write is in flight for the elements it
    /// reads (e.g. after the barrier or flush that ordered them). `addr` must also be aligned for `T`. (UCX-HARD2)
    #[inline]
    pub(crate) unsafe fn as_slice<T>(&self) -> &[T] {
        // SAFETY: `addr..addr + size` lies inside the registered allocation that `inner` keeps mapped for as long as `self` lives, and the length is rounded down to whole `T`s. Alignment and aliasing with remote writes are the caller's contract (above).
        unsafe {
            std::slice::from_raw_parts(self.addr as *const T, self.size / std::mem::size_of::<T>())
        }
    }

    pub(crate) fn sub_alloc(&self, offset: usize, size: usize) -> Self {
        assert!(offset + size <= self.size);
        MemoryHandle {
            inner: self.inner.clone(),
            addr: self.addr + offset,
            size,
        }
    }
}

/// A memory region allocated through UCP library,
/// which is optimized for remote memory access operations.
#[derive(Debug)]
pub(crate) struct MemoryHandleInner {
    handle: ucp_mem_h,
    pub(crate) addr: usize,
    context: Arc<Context>,
    /// Set only for externally owned memory (see `register_external`): the allocation ref counts
    /// live here instead of past the end of the registered range, so nothing is written outside
    /// memory the caller owns. `[fabric, runtime]`.
    ext_ref_cnts: Option<[AtomicUsize; 2]>,
}

// SAFETY: the handle is an opaque UCP memory handle; UCP is initialised with `UCS_THREAD_MODE_MULTI` workers and `mt_workers_shared`, so it may be used and unmapped from any thread, and the ref counts are atomics.
unsafe impl Send for MemoryHandleInner {}
// SAFETY: as for `Send` above.
unsafe impl Sync for MemoryHandleInner {}

impl PartialEq for MemoryHandleInner {
    fn eq(&self, other: &Self) -> bool {
        self.context.handle == other.context.handle
            && self.addr == other.addr
            && self.handle == other.handle
    }
}

impl Eq for MemoryHandleInner {}
impl std::hash::Hash for MemoryHandleInner {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.context.handle.hash(state);
        self.addr.hash(state);
        self.handle.hash(state);
    }
}

impl MemoryHandleInner {
    #[inline]
    pub(crate) fn as_ptr(&self) -> *const u8 {
        self.addr as *const u8
    }

    /// Address of the allocation ref count: `idx` 0 is the fabric count, 1 the runtime count.
    /// Owned memory keeps them `offset` bytes into the allocation; external memory keeps them in
    /// this struct.
    pub(crate) fn ref_cnt_ptr(&self, offset: usize, idx: usize) -> *const AtomicUsize {
        match &self.ext_ref_cnts {
            Some(cnts) => &raw const cnts[idx],
            // SAFETY: `offset` is the ref-count offset the allocation was laid out with (`calc_alloc_padding_size_align` puts it after the data, padded to `AtomicUsize` alignment), so it lies inside the mapping, which `self` keeps alive.
            None => unsafe { self.as_ptr().add(offset).cast::<AtomicUsize>() },
        }
    }

    /// Register `size` bytes of memory the caller already owns (e.g. its `.data`/`.bss`) with UCP so
    /// peers can target it. Nothing is allocated or freed: dropping the handle only unmaps the
    /// registration. The base address is the one passed in, not the one `ucp_mem_query` reports
    /// (UCX's registration cache may round a region out to page boundaries).
    ///
    /// Returns [`AllocError::RegistrationFailed`] when `ucp_mem_map` refuses the range (REG-ERR1: the caller then takes
    /// part in the key exchange with the failed-entry marker, so every PE returns an error).
    pub(crate) fn register_external(
        context: &Arc<Context>,
        addr: *mut c_void,
        size: usize,
    ) -> AllocResult<Arc<Self>> {
        let params = ucp_mem_map_params_t {
            field_mask: (ucp_mem_map_params_field::UCP_MEM_MAP_PARAM_FIELD_ADDRESS
                | ucp_mem_map_params_field::UCP_MEM_MAP_PARAM_FIELD_LENGTH
                | ucp_mem_map_params_field::UCP_MEM_MAP_PARAM_FIELD_FLAGS)
                .0 as u64,
            address: addr,
            length: size as _,
            flags: 0, // no UCP_MEM_MAP_ALLOCATE / FIXED: register the existing range
            prot: 0,
            memory_type: ucs_memory_type::UCS_MEMORY_TYPE_HOST,
            exported_memh_buffer: std::ptr::null_mut(),
        };
        let mut handle = MaybeUninit::uninit();
        // SAFETY: `params` describes a range the caller owns and keeps alive for the registration (this fn's contract), and `handle` is a valid out-pointer.
        let status = unsafe { ucp_mem_map(context.handle, &raw const params, handle.as_mut_ptr()) };
        if status != ucs_status_t::UCS_OK {
            return Err(AllocError::RegistrationFailed(format!(
                "ucp_mem_map could not register {size} bytes at {addr:p} (status {status:?})"
            )));
        }
        Ok(Arc::new(MemoryHandleInner {
            // SAFETY: `ucp_mem_map` returned `UCS_OK` (checked above), so it initialised `handle`.
            handle: unsafe { handle.assume_init() },
            addr: addr as usize,
            context: context.clone(),
            ext_ref_cnts: Some([AtomicUsize::new(0), AtomicUsize::new(0)]),
        }))
    }

    #[cfg(feature = "enable-on-node-shmem")]
    pub(crate) fn map_existing(
        context: &Arc<Context>,
        addr: *mut c_void,
        size: usize,
    ) -> AllocResult<Arc<Self>> {
        let params = ucp_mem_map_params_t {
            field_mask: (ucp_mem_map_params_field::UCP_MEM_MAP_PARAM_FIELD_ADDRESS
                | ucp_mem_map_params_field::UCP_MEM_MAP_PARAM_FIELD_LENGTH
                | ucp_mem_map_params_field::UCP_MEM_MAP_PARAM_FIELD_FLAGS)
                .0 as u64,
            address: addr,
            length: size as _,
            flags: 0,
            prot: 0,
            memory_type: ucs_memory_type::UCS_MEMORY_TYPE_HOST,
            exported_memh_buffer: std::ptr::null_mut(),
        };
        let mut handle = MaybeUninit::uninit();
        // SAFETY: `params` describes the caller's existing mapping of `size` bytes, and `handle` is a valid out-pointer.
        let status = unsafe { ucp_mem_map(context.handle, &raw const params, handle.as_mut_ptr()) };
        if status != ucs_status_t::UCS_OK {
            return Err(AllocError::RegistrationFailed(format!(
                "ucp_mem_map of {size} bytes failed (status {status:?})"
            )));
        }
        // SAFETY: `ucp_mem_map` returned `UCS_OK` (checked above), so it initialised `handle`.
        Self::queried(context, unsafe { handle.assume_init() }, size)
    }
    // removed mem_handle method, no longer needed
    /// UCP allocates and registers `size` bytes. Returns [`AllocError::RegistrationFailed`] if it cannot (REG-ERR1).
    pub(crate) fn alloc(context: &Arc<Context>, size: usize) -> AllocResult<Arc<Self>> {
        let params = ucp_mem_map_params_t {
            field_mask: (ucp_mem_map_params_field::UCP_MEM_MAP_PARAM_FIELD_LENGTH
                | ucp_mem_map_params_field::UCP_MEM_MAP_PARAM_FIELD_FLAGS)
                .0 as u64,
            address: std::ptr::null_mut(),
            length: (size) as _,
            flags: UCP_MEM_MAP_ALLOCATE as _,
            prot: 0,
            memory_type: ucs_memory_type::UCS_MEMORY_TYPE_HOST,
            exported_memh_buffer: std::ptr::null_mut(),
        };
        let mut handle = MaybeUninit::uninit();
        // SAFETY: `params` asks UCP to allocate `size` bytes itself (`UCP_MEM_MAP_ALLOCATE`, no address), and `handle` is a valid out-pointer.
        let status = unsafe { ucp_mem_map(context.handle, &raw const params, handle.as_mut_ptr()) };
        if status != ucs_status_t::UCS_OK {
            return Err(AllocError::RegistrationFailed(format!(
                "ucp_mem_map of {size} bytes failed (status {status:?})"
            )));
        }
        // SAFETY: `ucp_mem_map` returned `UCS_OK` (checked above), so it initialised `handle`.
        Self::queried(context, unsafe { handle.assume_init() }, size)
    }

    /// Wraps a freshly mapped `handle` of `size` bytes, taking its base address from `ucp_mem_query`. On a query failure
    /// the handle is unmapped (by the drop of the wrapper) and the error returned.
    fn queried(context: &Arc<Context>, handle: ucp_mem_h, size: usize) -> AllocResult<Arc<Self>> {
        let mut inner = MemoryHandleInner {
            handle,
            addr: 0,
            context: context.clone(),
            ext_ref_cnts: None,
        };
        let mut attr = ucp_mem_attr_t {
            field_mask: (ucp_mem_attr_field::UCP_MEM_ATTR_FIELD_ADDRESS
                | ucp_mem_attr_field::UCP_MEM_ATTR_FIELD_LENGTH)
                .0 as u64,
            length: size as _,
            address: std::ptr::null_mut(),
            mem_type: ucs_memory_type::UCS_MEMORY_TYPE_HOST,
        };
        // SAFETY: `handle` is the live memory handle the caller just mapped and `attr` is a valid, initialised out-struct.
        let status = unsafe { ucp_mem_query(handle, &raw mut attr) };
        if status != ucs_status_t::UCS_OK {
            return Err(AllocError::RegistrationFailed(format!(
                "ucp_mem_query of a {size}-byte mapping failed (status {status:?})"
            )));
        }
        inner.addr = attr.address as _;
        Ok(Arc::new(inner))
    }

    /// Packs into the buffer a remote access key (RKEY) object.
    pub(crate) fn pack(&self) -> RKeyBuffer {
        self.try_pack()
            .unwrap_or_else(|status| panic!("ucp_rkey_pack failed (status {status:?})"))
    }

    /// [`Self::pack`], returning the status on failure.
    pub(crate) fn try_pack(&self) -> Result<RKeyBuffer, ucs_status_t> {
        let mut buf = MaybeUninit::uninit();
        let mut len = MaybeUninit::uninit();
        // SAFETY: `self.handle` is this region's live memory handle on `self.context`, and `buf`/`len` are valid out-pointers.
        let status = unsafe {
            ucp_rkey_pack(
                self.context.handle,
                self.handle,
                buf.as_mut_ptr(),
                len.as_mut_ptr(),
            )
        };
        if status != ucs_status_t::UCS_OK {
            return Err(status);
        }
        Ok(RKeyBuffer {
            // SAFETY: `ucp_rkey_pack` returned `UCS_OK` (checked above), so it initialised `buf` and `len`.
            buf: unsafe { buf.assume_init() },
            len: unsafe { len.assume_init() },
        })
    }

    /// This PE's record for a collective key exchange: `[addr][packed rkey][token]`. The token is present only when
    /// `token` is `Some` and with `enable-on-node-shmem` (world allocations carry it, sub-team allocations do not). Fails if the key cannot be packed or the record does not fit the exchange buffer's
    /// per-PE slot (see [`exchange_slot_stride`]); the caller then contributes the failed-entry marker instead.
    pub(crate) fn exchange_record(
        &self,
        exchange_buffer: &UcxAlloc,
        token: Option<u64>,
    ) -> AllocResult<Vec<u8>> {
        let rkey = self.try_pack().map_err(|status| {
            AllocError::RegistrationFailed(format!("ucp_rkey_pack failed (status {status:?})"))
        })?;
        let mut record = self.addr.to_ne_bytes().to_vec();
        record.extend_from_slice(rkey.as_ref());
        if let Some(token) = token {
            push_token(&mut record, token);
        }
        let stride = exchange_slot_stride(exchange_buffer);
        if record.len() > stride {
            return Err(AllocError::RegistrationFailed(format!(
                "the {}-byte key record is larger than the {stride}-byte slot of the key-exchange buffer",
                record.len()
            )));
        }
        Ok(record)
    }

    //TODO create an exchange that uses a single registered memory region

    pub(crate) fn exchange_key_pmi(
        &self,
        endpoints: &[Arc<Endpoint>],
        extra: &[Shard],
        pmi: &Arc<dyn Pmi>,
        token: u64,
    ) -> Result<(Vec<Option<RemoteAddressInfo>>, Vec<u64>), Error> {
        let rkey = self.pack();
        let mut address_and_key = self.addr.to_ne_bytes().to_vec();
        // println!("[exchange_key] address: {:x?}", address_and_key);
        // println!("[exchange_key] key: {:x?}", rkey.as_ref());
        address_and_key.extend_from_slice(rkey.as_ref());
        push_token(&mut address_and_key, token);
        // println!("[exchange_key] address_and_key: {:x?}", address_and_key);
        let id = format!(
            "mem_region_address_{}",
            MEMREGION_CNT.fetch_add(1, Ordering::SeqCst)
        );
        // println!("[exchange_key_pmi] len: {}", address_and_key.len());
        pmi.put(&id, &address_and_key).unwrap();
        pmi.exchange().unwrap();

        let mut all_rkeys = vec![None; pmi.ranks().len()];
        let mut tokens = vec![0u64; pmi.ranks().len()];
        for pe in 0..pmi.ranks().len() {
            let res = pmi.get(&id, &pe).unwrap();
            // println!("[exchange_key] {pe}: remote address_and_key {:x?}", res);
            let remote_address = usize::from_ne_bytes(res[0..8].try_into().unwrap());
            // println!("[exchange_key] {pe}: remote_address: {:x}", remote_address);
            let (key, tok) = split_slot(&res);
            let rkeys = unpack_all(endpoints, extra, pe, key);
            tokens[pe] = tok;
            all_rkeys[pe] = Some(RemoteAddressInfo {
                addr: remote_address,
                rkeys,
            });
        }
        Ok((all_rkeys, tokens))
    }
}

/// The byte stride between the per-PE records of `exchange_buffer`: its data size split evenly over every PE. The buffer
/// is sized at start-up to one record of a `ucp_mem_map`-allocated region per PE, and every PE computes the same stride,
/// so a PE whose own record could not be built (REG-ERR1) still knows where its slot is.
pub(crate) fn exchange_slot_stride(exchange_buffer: &UcxAlloc) -> usize {
    exchange_buffer.num_bytes() / exchange_buffer.num_pes
}

/// The failed-entry marker (REG-ERR1): a record whose address word is 0. No registered region starts at address 0.
const FAILED_ENTRY: [u8; 8] = [0u8; 8];

/// Puts `record` (or, for a PE that failed, the failed-entry marker) into this PE's slot of every PE in `pes` and waits
/// for the puts to complete.
fn put_record(exchange_buffer: &UcxAlloc, pes: impl Iterator<Item = usize>, record: Option<&[u8]>) {
    let data = record.unwrap_or(&FAILED_ENTRY);
    let offset = exchange_buffer.my_pe * exchange_slot_stride(exchange_buffer);
    for pe in pes {
        // SAFETY: `data` outlives the put: the `wait_rma` below completes every put before it is dropped, and the
        // destination is this PE's own slot of the exchange buffer (`data.len() <= stride`, see `exchange_record`).
        unsafe { exchange_buffer.put_inner(pe, offset, data, false, false) };
    }
    exchange_buffer.wait_rma();
}

/// Reads every record of `pes` after the exchange: the remote keys (indexed by world PE), the tokens, and the
/// lowest-numbered PE that sent the failed-entry marker, if any. With a failure the keys unpacked so far are dropped.
/// `record_len` is this PE's own record length, which every successful PE shares; `with_token` says whether the records
/// end with a token.
fn read_records(
    exchange_buffer: &UcxAlloc,
    endpoints: &[Arc<Endpoint>],
    extra: &[Shard],
    pes: impl Iterator<Item = usize>,
    record_len: usize,
    with_token: bool,
) -> Result<(Vec<Option<RemoteAddressInfo>>, Vec<u64>), usize> {
    let stride = exchange_slot_stride(exchange_buffer);
    let mut all_rkeys = vec![None; exchange_buffer.num_pes];
    let mut tokens = vec![0u64; exchange_buffer.num_pes];
    let mut failed = None;
    for pe in pes {
        let res = exchange_slot(exchange_buffer, pe * stride, record_len);
        trace!(target: "ucx", "[exchange_key] {pe}: remote address_and_key {:x?}", res);
        let remote_address = usize::from_ne_bytes(res[0..8].try_into().unwrap());
        if remote_address == 0 {
            // the failed-entry marker
            failed = Some(failed.map_or(pe, |f: usize| f.min(pe)));
            continue;
        }
        if failed.is_some() {
            continue;
        }
        let (key, tok) = if with_token {
            split_slot(&res)
        } else {
            (&res[8..], 0)
        };
        tokens[pe] = tok;
        let rkeys = unpack_all(endpoints, extra, pe, key);
        all_rkeys[pe] = Some(RemoteAddressInfo {
            addr: remote_address,
            rkeys,
        });
    }
    match failed {
        Some(pe) => Err(pe),
        None => Ok((all_rkeys, tokens)),
    }
}

/// Collective over `pes` (a sub-team): exchange this PE's `record` (from [`MemoryHandleInner::exchange_record`]) with
/// every other PE of `pes`. A PE that could not register its memory passes `None`, which sends the failed-entry marker
/// (REG-ERR1); then every PE, that one included, returns `Err` with the lowest failed PE, and no PE waits forever.
pub(crate) fn exchange_key_sub_alloc(
    record: Option<&[u8]>,
    endpoints: &[Arc<Endpoint>],
    extra: &[Shard],
    pes: &[usize],
    barrier: &UcxBarrier,
    exchange_buffer: &UcxAlloc,
) -> Result<Vec<Option<RemoteAddressInfo>>, usize> {
    barrier.sub_barrier(pes);
    put_record(exchange_buffer, pes.iter().copied(), record);
    barrier.sub_barrier(pes);
    // Records are copied out through a bounds-checked pointer (`exchange_slot`): no reference over the buffer, which
    // peers write by RDMA. `exchange_buffer` is always allocated against the *global* PE count (see
    // UcxWorld::initial_alloc), even though `pes` here is a subset, so the flat table is sized to the global count to
    // keep raw PE ids valid indices.
    let res = match record {
        Some(record) => read_records(
            exchange_buffer,
            endpoints,
            extra,
            pes.iter().copied(),
            record.len(),
            false,
        )
        .map(|(keys, _)| keys),
        None => Err(exchange_buffer.my_pe),
    };
    clear_exchange_buffer(exchange_buffer);
    barrier.sub_barrier(pes);
    res
}

/// Collective over every PE: as [`exchange_key_sub_alloc`], for a world allocation or registration. Also returns
/// each PE's token (the on-node segment id, 0 when unused).
pub(crate) fn exchange_key_alloc(
    record: Option<&[u8]>,
    endpoints: &[Arc<Endpoint>],
    extra: &[Shard],
    barrier: &UcxBarrier,
    exchange_buffer: &UcxAlloc,
) -> Result<(Vec<Option<RemoteAddressInfo>>, Vec<u64>), usize> {
    trace!(target: "ucx", "[exchange_key_alloc] len: {:?}", record.map(<[u8]>::len));
    barrier.barrier();
    put_record(exchange_buffer, 0..exchange_buffer.num_pes, record);
    barrier.barrier();
    let res = match record {
        Some(record) => read_records(
            exchange_buffer,
            endpoints,
            extra,
            0..exchange_buffer.num_pes,
            record.len(),
            true,
        ),
        None => Err(exchange_buffer.my_pe),
    };
    // the next exchange starts with a barrier, which no PE passes before it has cleared its buffer here
    clear_exchange_buffer(exchange_buffer);
    res
}

impl Drop for MemoryHandleInner {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop MemoryHandleInner");
        debug!("Dropping MemoryHandleInner {:x}", self.addr);
        // println!("dropping MemoryHandleInner {:x}", self.addr);
        // SAFETY: `self.handle` was mapped on `self.context`, which this struct keeps alive, and it is unmapped exactly once, here.
        unsafe { ucp_mem_unmap(self.context.handle, self.handle) };
        trace!(target: "drop", "end drop MemoryHandleInner");
    }
}

/// Remote access key.
#[derive(Debug)]
pub(crate) struct RKey {
    pub(crate) handle: ucp_rkey_h,
}

// SAFETY: an unpacked rkey is read-only once created and UCP is initialised for multi-threaded use (`UCS_THREAD_MODE_MULTI`).
unsafe impl Send for RKey {}
// SAFETY: as for `Send` above.
unsafe impl Sync for RKey {}

impl RKey {
    /// Create remote access key from packed buffer.
    pub(crate) fn unpack(endpoint: &Endpoint, rkey_buffer: &[u8]) -> Self {
        let mut handle = MaybeUninit::uninit();
        // SAFETY: `endpoint.handle` is a live endpoint, `rkey_buffer` is a packed key received from the peer, and `handle` is a valid out-pointer.
        let status = unsafe {
            ucp_ep_rkey_unpack(
                endpoint.handle,
                rkey_buffer.as_ptr().cast(),
                handle.as_mut_ptr(),
            )
        };
        assert_eq!(status, ucs_status_t::UCS_OK);
        // println!("unpacked rkey: {:?}", unsafe { handle.assume_init() });
        RKey {
            // SAFETY: `ucp_ep_rkey_unpack` returned `UCS_OK` (asserted above), so it initialised `handle`.
            handle: unsafe { handle.assume_init() },
        }
    }
}

impl Drop for RKey {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop RKey");
        // SAFETY: `self.handle` was unpacked once in `unpack` and is destroyed exactly once, here.
        unsafe { ucp_rkey_destroy(self.handle) }
        trace!(target: "drop", "end drop RKey");
    }
}
