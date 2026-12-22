use std::{
    ffi::c_void,
    mem::MaybeUninit,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use super::{Shard, UcxAlloc, UcxBarrier, context::Context, endpoint::Endpoint, error::Error};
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
    pub(crate) fn register_external(
        context: &Arc<Context>,
        addr: *mut c_void,
        size: usize,
    ) -> Arc<Self> {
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
        assert_eq!(
            status,
            ucs_status_t::UCS_OK,
            "ucp_mem_map could not register {size} bytes at {addr:p} (status {status:?})"
        );
        Arc::new(MemoryHandleInner {
            // SAFETY: `ucp_mem_map` returned `UCS_OK` (asserted above), so it initialised `handle`.
            handle: unsafe { handle.assume_init() },
            addr: addr as usize,
            context: context.clone(),
            ext_ref_cnts: Some([AtomicUsize::new(0), AtomicUsize::new(0)]),
        })
    }

    #[cfg(feature = "enable-on-node-shmem")]
    pub(crate) fn map_existing(
        context: &Arc<Context>,
        addr: *mut c_void,
        size: usize,
    ) -> Arc<Self> {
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
        assert_eq!(status, ucs_status_t::UCS_OK);
        // SAFETY: `ucp_mem_map` returned `UCS_OK` (asserted above), so it initialised `handle`.
        let handle = unsafe { handle.assume_init() };
        let mut attr = ucp_mem_attr_t {
            field_mask: (ucp_mem_attr_field::UCP_MEM_ATTR_FIELD_ADDRESS
                | ucp_mem_attr_field::UCP_MEM_ATTR_FIELD_LENGTH)
                .0 as u64,
            length: size as _,
            address: std::ptr::null_mut(),
            mem_type: ucs_memory_type::UCS_MEMORY_TYPE_HOST,
        };
        // SAFETY: `handle` is the live memory handle mapped above and `attr` is a valid, initialised out-struct.
        let status = unsafe { ucp_mem_query(handle, &raw mut attr) };
        assert_eq!(status, ucs_status_t::UCS_OK);

        Arc::new(MemoryHandleInner {
            handle,
            addr: attr.address as _,
            context: context.clone(),
            ext_ref_cnts: None,
        })
    }
    // removed mem_handle method, no longer needed
    pub(crate) fn alloc(context: &Arc<Context>, size: usize) -> Arc<Self> {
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
        assert_eq!(status, ucs_status_t::UCS_OK);
        // SAFETY: `ucp_mem_map` returned `UCS_OK` (asserted above), so it initialised `handle`.
        let handle = unsafe { handle.assume_init() };
        let mut attr = ucp_mem_attr_t {
            field_mask: (ucp_mem_attr_field::UCP_MEM_ATTR_FIELD_ADDRESS
                | ucp_mem_attr_field::UCP_MEM_ATTR_FIELD_LENGTH)
                .0 as u64,
            length: size as _,
            address: std::ptr::null_mut(),
            mem_type: ucs_memory_type::UCS_MEMORY_TYPE_HOST,
        };
        // SAFETY: `handle` is the live memory handle mapped above and `attr` is a valid, initialised out-struct.
        let status = unsafe { ucp_mem_query(handle, &raw mut attr) };
        assert_eq!(status, ucs_status_t::UCS_OK);

        Arc::new(MemoryHandleInner {
            handle,
            addr: attr.address as _,
            context: context.clone(),
            ext_ref_cnts: None,
        })
    }

    /// Packs into the buffer a remote access key (RKEY) object.
    pub(crate) fn pack(&self) -> RKeyBuffer {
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
        assert_eq!(status, ucs_status_t::UCS_OK);
        RKeyBuffer {
            // SAFETY: `ucp_rkey_pack` returned `UCS_OK` (asserted above), so it initialised `buf` and `len`.
            buf: unsafe { buf.assume_init() },
            len: unsafe { len.assume_init() },
        }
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

    pub(crate) fn exchange_key_sub_alloc(
        &self,
        endpoints: &[Arc<Endpoint>],
        extra: &[Shard],
        pes: &[usize],
        barrier: &UcxBarrier,
        exchange_buffer: &UcxAlloc,
    ) -> Result<Vec<Option<RemoteAddressInfo>>, Error> {
        // println!("PE {}: Starting exchange_key_sub_alloc with pes: {:?}", exchange_buffer.my_pe, pes);
        let rkey = self.pack();
        let mut address_and_key = self.addr.to_ne_bytes().to_vec();
        // println!("[exchange_key] address: {:x?}", address_and_key);
        // println!("[exchange_key] key: {:x?}", rkey.as_ref());
        address_and_key.extend_from_slice(rkey.as_ref());
        trace!(target: "ucx", "[exchange_key] address_and_key: {:x?}", address_and_key);

        // println!("[exchange_key_alloc] ex_buff  {:?}", exchange_buffer.as_mut_slice::<u8>());

        barrier.sub_barrier(pes);

        for pe in pes {
            // println!("PE {}: Putting to PE {} in exchange_key_sub_alloc", exchange_buffer.my_pe, pe);
            // SAFETY: `address_and_key` outlives the put: the `wait_rma` below completes every put before it is dropped, and the destination slot is this PE's own slot of the exchange buffer.
            unsafe {
                exchange_buffer.put_inner(
                    *pe,
                    exchange_buffer.my_pe * address_and_key.len(),
                    &address_and_key,
                    false,
                    false,
                )
            };
        }

        exchange_buffer.wait_rma();
        // println!("[exchange_key_alloc] ex_buff  {:?}", exchange_buffer.as_mut_slice::<u8>());

        barrier.sub_barrier(pes);
        // Records are copied out through a bounds-checked pointer (`exchange_slot`): no reference over the buffer, which
        // peers write by RDMA.
        // println!("[exchange_key_alloc] ex_buff size: {} {:?}", ex_buff_slice.len(), ex_buff_slice);
        // `exchange_buffer` is always allocated against the *global* PE count
        // (see UcxWorld::initial_alloc), even though `pes` here is a subset,
        // so size the flat table to the global count to keep raw PE ids valid indices.
        let mut all_rkeys = vec![None; exchange_buffer.num_pes];
        for pe in pes {
            let res = exchange_slot(
                exchange_buffer,
                pe * address_and_key.len(),
                address_and_key.len(),
            );
            trace!(target: "ucx", "[exchange_sub_key] {pe}: remote address_and_key {:x?}", res);
            let remote_address = usize::from_ne_bytes(res[0..8].try_into().unwrap());
            // println!("[exchange_sub_key] {pe}: remote_address: {:x}", remote_address);
            let rkeys = unpack_all(endpoints, extra, *pe, &res[8..]);
            all_rkeys[*pe] = Some(RemoteAddressInfo {
                addr: remote_address,
                rkeys,
            });
        }
        clear_exchange_buffer(exchange_buffer);
        barrier.sub_barrier(pes);
        Ok(all_rkeys)
    }

    pub(crate) fn exchange_key_alloc(
        &self,
        endpoints: &[Arc<Endpoint>],
        extra: &[Shard],
        // pmi: &Arc<PmiX>,
        barrier: &UcxBarrier,
        exchange_buffer: &UcxAlloc,
        token: u64,
    ) -> Result<(Vec<Option<RemoteAddressInfo>>, Vec<u64>), Error> {
        let rkey = self.pack();
        let mut address_and_key = self.addr.to_ne_bytes().to_vec();
        address_and_key.extend_from_slice(rkey.as_ref());
        push_token(&mut address_and_key, token);
        // let id = format!(
        //     "mem_region_address_{}",
        //     MEMREGION_CNT.fetch_add(1, Ordering::SeqCst)
        // );
        trace!(target: "ucx", "[exchange_key_alloc] len: {}", address_and_key.len());

        // pmi.barrier(false).expect("PMI Barrier failed");
        barrier.barrier();
        for pe in 0..exchange_buffer.num_pes {
            // SAFETY: `address_and_key` outlives the put: the `wait_rma` below completes every put before it is dropped, and the destination slot is this PE's own slot of the exchange buffer.
            unsafe {
                exchange_buffer.put_inner(
                    pe,
                    exchange_buffer.my_pe * address_and_key.len(),
                    &address_and_key,
                    false,
                    false,
                )
            };
        }

        exchange_buffer.wait_rma();
        barrier.barrier();
        // Records are copied out through a bounds-checked pointer (`exchange_slot`): no reference over the buffer, which
        // peers write by RDMA.
        // trace!(target: "ucx", "[exchange_key_alloc] ex_buff size: {}", ex_buff_slice.len());
        let mut all_rkeys = vec![None; exchange_buffer.num_pes];
        let mut tokens = vec![0u64; exchange_buffer.num_pes];
        for pe in 0..exchange_buffer.num_pes {
            let res = exchange_slot(
                exchange_buffer,
                pe * address_and_key.len(),
                address_and_key.len(),
            );
            trace!(target: "ucx", "[exchange_key] {pe}: remote address_and_key {:x?}", res);
            let remote_address = usize::from_ne_bytes(res[0..8].try_into().unwrap());
            // println!("[exchange_key] {pe}: remote_address: {:x}", remote_address);
            let (key, tok) = split_slot(&res);
            tokens[pe] = tok;
            let rkeys = unpack_all(endpoints, extra, pe, key);
            if remote_address == 0 || rkeys[0].handle.is_null() {
                panic!(
                    "PE {}: Received remote address 0 or null rkey handle, indicating an error in key exchange",
                    pe
                );
            }
            all_rkeys[pe] = Some(RemoteAddressInfo {
                addr: remote_address,
                rkeys,
            });
        }
        clear_exchange_buffer(exchange_buffer);
        Ok((all_rkeys, tokens))
    }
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
