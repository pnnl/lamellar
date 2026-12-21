pub(crate) mod comm;
pub(crate) mod command_queues;
pub(crate) mod command_queues_batched;
pub(crate) mod command_queues_get_eager;
pub(crate) mod command_queues_get_slots;
pub(crate) mod command_queues_put;
pub(crate) mod command_queues_put_eager;
pub(crate) mod command_queues_put_slots;
pub(crate) mod fi_provider;
pub(crate) mod local_lamellae;
pub(crate) mod shm_job_token;
pub(crate) mod shm_sweep;
pub(crate) mod shmem_dist_emu_lamellae;
pub(crate) mod shmem_lamellae;

// not every build uses every helper (xpmem, the same-node peers): the module is shared by all the shared-memory lamellae
#[allow(dead_code)]
pub(crate) mod shmem_utils;

#[cfg(feature = "enable-libfabric-basic")]
use crate::lamellae::libfabric_basic_lamellae::LibfabricBasic;
#[cfg(feature = "enable-libfabric")]
use crate::lamellae::libfabric_lamellae::Libfabric;
use crate::{active_messaging::Msg, config, lamellar_arch::LamellarArchRT, scheduler::Scheduler};
pub(crate) use comm::*;

pub use comm::atomic::{AtomicCompareExchangeOpHandle, AtomicFetchOpHandle, AtomicOpHandle};
pub use comm::rdma::RdmaHandle;
use local_lamellae::{Local, LocalBuilder};
use shmem_dist_emu_lamellae::{ShmemDistEmu, ShmemDistEmuBuilder};
use shmem_lamellae::{Shmem, ShmemBuilder};

#[cfg(feature = "enable-rofi-c")]
pub(crate) mod rofi_c_lamellae;
#[cfg(feature = "enable-rofi-c")]
use rofi_c_lamellae::{RofiC, RofiCBuilder};

#[cfg(feature = "enable-libfabric-safe-basic")]
pub(crate) mod libfabric_safe_basic_lamellae;

#[cfg(feature = "enable-libfabric-basic")]
pub(crate) mod libfabric_basic_lamellae;
#[cfg(feature = "enable-libfabric")]
pub(crate) mod libfabric_lamellae;
#[cfg(any(feature = "enable-ucx-basic", feature = "enable-ucx"))]
pub(crate) mod ucc;
#[cfg(feature = "enable-ucx-basic")]
pub(crate) mod ucx_basic_lamellae;
#[cfg(any(feature = "enable-ucx-basic", feature = "enable-ucx"))]
pub(crate) mod ucx_common;
#[cfg(feature = "enable-ucx")]
pub(crate) mod ucx_lamellae;

#[cfg(feature = "enable-libfabric-basic")]
use crate::lamellae::libfabric_basic_lamellae::LibfabricBasicBuilder;
#[cfg(feature = "enable-libfabric")]
use crate::lamellae::libfabric_lamellae::LibfabricBuilder;
#[cfg(feature = "enable-libfabric-safe-basic")]
use libfabric_safe_basic_lamellae::{LibfabricSafeBasic, LibfabricSafeBasicBuilder};
#[cfg(feature = "enable-ucx-basic")]
use ucx_basic_lamellae::{UcxBasic, UcxBasicBuilder};
#[cfg(feature = "enable-ucx")]
use ucx_lamellae::{Ucx, UcxBuilder};

use enum_dispatch::enum_dispatch;
use std::sync::Arc;
use zerocopy::TryFromBytes;

pub(crate) const SERIALIZE_HEADER_LEN: usize = std::mem::size_of::<SerializeHeader>();

/// The list of available lamellae backends, used to specify how data is transferred between PEs
#[derive(
    serde::Serialize, serde::Deserialize, Debug, PartialEq, Eq, Ord, PartialOrd, Hash, Clone, Copy,
)]
pub enum Backend {
    #[cfg(feature = "enable-rofi-c")]
    #[cfg_attr(docsrs, doc(cfg(feature = "enable-rofi-c")))]
    /// The RofiC backend for communication
    RofiC,
    #[cfg(feature = "enable-libfabric-basic")]
    #[cfg_attr(docsrs, doc(cfg(feature = "enable-libfabric-basic")))]
    /// The basic (no staging pool) libfabric backend on the raw bindings (the 0.8 `libfabric-sys` backend).
    ///
    /// **Deprecated since 0.9.2, removed in 0.10:** it is slower than `Backend::Libfabric` on every measured
    /// workload. Use `Backend::Libfabric` (`LAMELLAR_BACKEND=libfabric`, feature `enable-libfabric`) instead. It still
    /// works as before in 0.9.x; selecting it prints a one-time `[LAMELLAR WARNING]`.
    #[deprecated(
        since = "0.9.2",
        note = "slower than `Libfabric` (`LAMELLAR_BACKEND=libfabric`, feature `enable-libfabric`) on every measured workload; use `Libfabric` instead. Will be removed in 0.10"
    )]
    LibfabricBasic,
    #[cfg(feature = "enable-libfabric")]
    #[cfg_attr(docsrs, doc(cfg(feature = "enable-libfabric")))]
    /// The optimized, verbs-only libfabric backend on the raw bindings
    Libfabric,
    #[cfg(feature = "enable-libfabric-safe-basic")]
    #[cfg_attr(docsrs, doc(cfg(feature = "enable-libfabric-safe-basic")))]
    /// The basic libfabric backend on the safe `lamellar-libfabric` wrapper (the 0.8 `libfabric` backend).
    ///
    /// **Deprecated since 0.9.2, removed in 0.10:** it is slower than `Backend::Libfabric` on every measured
    /// workload. Use `Backend::Libfabric` (`LAMELLAR_BACKEND=libfabric`, feature `enable-libfabric`) instead. It still
    /// works as before in 0.9.x; selecting it prints a one-time `[LAMELLAR WARNING]`.
    #[deprecated(
        since = "0.9.2",
        note = "slower than `Libfabric` (`LAMELLAR_BACKEND=libfabric`, feature `enable-libfabric`) on every measured workload; use `Libfabric` instead. Will be removed in 0.10"
    )]
    LibfabricSafeBasic,
    #[cfg(feature = "enable-ucx-basic")]
    #[cfg_attr(docsrs, doc(cfg(feature = "enable-ucx-basic")))]
    /// The basic (single-worker) UCX backend for communication
    UcxBasic,
    #[cfg(feature = "enable-ucx")]
    #[cfg_attr(docsrs, doc(cfg(feature = "enable-ucx")))]
    /// The optimized UCX backend for communication
    Ucx,
    /// The Local backend -- intended for single process environments
    Local,
    /// The ShmemDistEmu backend -- single node, multi process; uses the same command-queue active message path as the network backends so it can emulate a distributed run
    ShmemDistEmu,
    /// The Shmem backend -- single node, multi process, universal-address shared heap
    Shmem,
}

#[derive(Debug, Clone)]
pub(crate) enum AllocationType {
    Local,
    Global,
    Sub(Vec<usize>),
}

impl Default for Backend {
    // the deprecated libfabric-basic / libfabric-safe-basic stay selectable by name until 0.10
    #[allow(deprecated)]
    fn default() -> Self {
        // println!("default backend: {}", config().backend);
        match config().backend.as_str() {
            "rofi_c" => {
                cfg_select! {
                    feature = "enable-rofi-c" => { Backend::RofiC }
                    _ => { panic!("unable to set rofi C backend, recompile with 'enable-rofi-c' feature") }
                }
            }
            "libfabric-basic" => {
                cfg_select! {
                    feature = "enable-libfabric-basic" => { Backend::LibfabricBasic }
                    _ => { panic!("unable to set libfabric-basic backend, recompile with 'enable-libfabric-basic' feature") }
                }
            }
            "libfabric" => {
                cfg_select! {
                    feature = "enable-libfabric" => { Backend::Libfabric }
                    _ => { panic!("unable to set libfabric backend, recompile with 'enable-libfabric' feature") }
                }
            }
            "libfabric-safe-basic" => {
                cfg_select! {
                    feature = "enable-libfabric-safe-basic" => { Backend::LibfabricSafeBasic }
                    _ => { panic!("unable to set libfabric-safe-basic backend, recompile with 'enable-libfabric-safe-basic' feature") }
                }
            }

            "ucx-basic" => {
                cfg_select! {
                    feature = "enable-ucx-basic" => { Backend::UcxBasic }
                    _ => { panic!("unable to set ucx-basic backend, recompile with 'enable-ucx-basic' feature") }
                }
            }
            "ucx" => {
                cfg_select! {
                    feature = "enable-ucx" => { Backend::Ucx }
                    _ => { panic!("unable to set ucx backend, recompile with 'enable-ucx' feature") }
                }
            }
            "shmem-dist-emu" => Backend::ShmemDistEmu,
            "shmem" => Backend::Shmem,
            "local" => Backend::Local,
            _ => {
                panic!("unknown backend: {}", config().backend);
            }
        }
    }
}

// Fixed-size wire header: zerocopy raw-byte layout, not (de)serialized via
// crate::serialize/deserialize -- its length must be a true compile-time
// constant, independent of field values (see SERIALIZE_HEADER_LEN above).
#[repr(C)]
#[derive(
    serde::Serialize,
    serde::Deserialize,
    Clone,
    Copy,
    Debug,
    Default,
    zerocopy::IntoBytes,
    zerocopy::TryFromBytes,
    zerocopy::KnownLayout,
    zerocopy::Immutable,
)]
pub(crate) struct SerializeHeader {
    pub(crate) msg: Msg,
}

// #[derive(Debug)]
#[derive(Clone)]
pub(crate) struct SerializedData {
    pub(crate) alloc: CommAlloc,
    pub(crate) ser_data_bytes: CommSlice<u8>,
    pub(crate) header_bytes: CommSlice<u8>,
    pub(crate) payload_bytes: CommSlice<u8>,
}

// No hand-written Send/Sync: the fields are a CommAlloc and CommSlices, which are Send + Sync on their own (auto traits
// over Arc-held allocation handles), so the old `unsafe impl`s added nothing. The buffer is allocated out of fabric memory
// and is not moved, reallocated or freed until every reference is dropped. Checked here (all backends):
const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<SerializedData>();
};

#[lamellar_prof::prof]
impl SerializedData {
    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn new(comm: Arc<Comm>, size: usize) -> Result<Self, anyhow::Error> {
        let alloc_size = size; //+ ser_data_size_size;
        // header and payload are always fully written before the buffer is sent
        let alloc = comm.rt_alloc_uninit(alloc_size, std::mem::align_of::<usize>())?;

        let ser_data_bytes = alloc.comm_slice_at_byte_offset(0, size);
        let header_bytes = ser_data_bytes.sub_slice(0..SERIALIZE_HEADER_LEN);
        let payload_bytes = ser_data_bytes.sub_slice(SERIALIZE_HEADER_LEN..size);

        // println!(
        //     "[{:?}, {:?}] creating new serialized data {:?} {:?} {:?} {:?}",
        //     std::time::Instant::now(),
        //     std::thread::current().id(),
        //     alloc,
        //     ser_data_bytes,
        //     header_bytes,
        //     payload_bytes
        // );

        Ok(SerializedData {
            alloc,
            ser_data_bytes,
            header_bytes,
            payload_bytes,
        })
    }
}

#[lamellar_prof::prof]
impl SerializedData {
    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn header_as_bytes(&self) -> CommSlice<u8> {
        self.header_bytes.clone()
    }
    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn header_as_bytes_mut(&mut self) -> CommSlice<u8> {
        self.header_bytes.clone()
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn data_as_bytes(&self) -> CommSlice<u8> {
        self.payload_bytes.clone()
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn data_as_bytes_mut(&mut self) -> CommSlice<u8> {
        self.payload_bytes.clone()
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn data_len(&self) -> usize {
        self.payload_bytes.len()
    }
    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn header_and_data_as_bytes_mut(&mut self) -> CommSlice<u8> {
        self.ser_data_bytes.clone()
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn len(&self) -> usize {
        self.ser_data_bytes.len()
    }

    pub(crate) fn leak_alloc(self) -> CommAlloc {
        // println!("Leaking allocation");
        self.alloc
    }
}

impl std::fmt::Debug for SerializedData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SeralizedData addr: {:x} relative addr {:?} len {:?} data {:?} data_len {:?} alloc_size {:?}",
            self.alloc.comm_addr(),
            self.ser_data_bytes.as_ptr(),
            self.ser_data_bytes.len(),
            self.payload_bytes.as_ptr(),
            self.payload_bytes.len(),
            self.alloc.num_bytes()
        )
    }
}

#[lamellar_prof::prof]
impl Des for SerializedData {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn deserialize_header(&self) -> SerializeHeader {
        SerializeHeader::try_read_from_bytes(&self.header_as_bytes())
            .expect("SERIALIZE_HEADER_LEN-sized slice must parse as SerializeHeader")
    }
}

#[lamellar_prof::prof]
impl SerializedData {
    pub(crate) fn drop_payload_bytes(&mut self, num_bytes: usize) -> SerializedData {
        SerializedData {
            alloc: self.alloc.clone(),
            ser_data_bytes: self.ser_data_bytes.clone(),
            header_bytes: self.header_bytes.clone(),
            payload_bytes: self
                .payload_bytes
                .sub_slice(0..self.payload_bytes.len() - num_bytes),
        }
    }
}

#[enum_dispatch]
pub(crate) trait Des {
    fn deserialize_header(&self) -> SerializeHeader;
}

#[enum_dispatch(LamellaeInit)]
pub(crate) enum LamellaeBuilder {
    #[cfg(feature = "enable-rofi-c")]
    RofiCBuilder,
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasicBuilder,
    #[cfg(feature = "enable-libfabric")]
    LibfabricBuilder,
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasicBuilder,
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasicBuilder,
    #[cfg(feature = "enable-ucx")]
    UcxBuilder,
    ShmemDistEmuBuilder,
    ShmemBuilder,
    LocalBuilder,
}

#[enum_dispatch]
pub(crate) trait LamellaeInit {
    fn init_fabric(&mut self) -> (usize, usize); //(my_pe,num_pes)
    fn init_lamellae(&mut self, scheduler: Arc<Scheduler>) -> Arc<Lamellae>;
}

#[enum_dispatch]
pub(crate) trait LamellaeShutdown {
    fn shutdown(&self);
    fn force_shutdown(&self);
    fn force_deinit(&self);
}

// #[async_trait]
#[enum_dispatch]
pub(crate) trait Ser {
    fn serialize_header(
        &self,
        header: SerializeHeader,
        serialized_size: usize,
    ) -> Result<SerializedData, anyhow::Error>;
}

#[enum_dispatch(Ser, LamellaeShutdown)]
#[derive(Debug)]
pub(crate) enum Lamellae {
    #[cfg(feature = "enable-rofi-c")]
    RofiC,
    #[cfg(feature = "enable-libfabric-basic")]
    LibfabricBasic,
    #[cfg(feature = "enable-libfabric")]
    Libfabric,
    #[cfg(feature = "enable-libfabric-safe-basic")]
    LibfabricSafeBasic,
    #[cfg(feature = "enable-ucx-basic")]
    UcxBasic,
    #[cfg(feature = "enable-ucx")]
    Ucx,
    ShmemDistEmu,
    Shmem,
    Local,
}

#[lamellar_prof::prof]
impl Lamellae {
    pub(crate) fn comm(&self) -> &Comm {
        match self {
            #[cfg(feature = "enable-rofi-c")]
            Lamellae::RofiC(rofi_c) => rofi_c.comm(),
            #[cfg(feature = "enable-libfabric-basic")]
            Lamellae::LibfabricBasic(libfabric_sys) => libfabric_sys.comm(),
            #[cfg(feature = "enable-libfabric")]
            Lamellae::Libfabric(libfabric) => libfabric.comm(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            Lamellae::LibfabricSafeBasic(libfabric) => libfabric.comm(),
            #[cfg(feature = "enable-ucx-basic")]
            Lamellae::UcxBasic(ucx) => ucx.comm(),
            #[cfg(feature = "enable-ucx")]
            Lamellae::Ucx(ucx) => ucx.comm(),
            Lamellae::ShmemDistEmu(shmem) => shmem.comm(),
            Lamellae::Shmem(shmem) => shmem.comm(),
            Lamellae::Local(local) => local.comm(),
        }
    }

    pub(crate) fn wait_all_print(&self) {
        match self {
            #[cfg(feature = "enable-rofi-c")]
            Lamellae::RofiC(rofi_c) => rofi_c.wait_all_print(),
            #[cfg(feature = "enable-libfabric-basic")]
            Lamellae::LibfabricBasic(libfabric_sys) => libfabric_sys.wait_all_print(),
            #[cfg(feature = "enable-libfabric")]
            Lamellae::Libfabric(libfabric) => libfabric.wait_all_print(),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            Lamellae::LibfabricSafeBasic(libfabric) => libfabric.wait_all_print(),
            #[cfg(feature = "enable-ucx-basic")]
            Lamellae::UcxBasic(ucx) => ucx.wait_all_print(),
            #[cfg(feature = "enable-ucx")]
            Lamellae::Ucx(ucx) => ucx.wait_all_print(),
            Lamellae::ShmemDistEmu(shmem) => shmem.wait_all_print(),
            Lamellae::Shmem(shmem) => shmem.wait_all_print(),
            Lamellae::Local(local) => local.wait_all_print(),
        }
    }
}

impl Lamellae {
    /// Appends one wire record to this PE's stream to `dst` (see shmem mailbox.rs);
    /// `fill` encodes it in place. Hands `fill` back if the backend has no stream or no
    /// room for it right now.
    #[inline(always)]
    pub(crate) fn stream_write<F: FnOnce(&mut [u8])>(
        &self,
        dst: usize,
        len: usize,
        fill: F,
    ) -> Result<(), F> {
        match self {
            Lamellae::Shmem(shmem) => shmem.stream_write(dst, len, fill),
            _ => {
                let _ = (dst, len);
                Err(fill)
            }
        }
    }
}

pub(crate) trait LamellaeUtil: Send {
    fn send_to_pes_async(
        &self,
        pe: Option<usize>,
        team: Arc<LamellarArchRT>,
        data: SerializedData,
    ) -> impl Future<Output = ()> + Send;

    fn send_vec_to_pe_async(&self, pe: usize, data: Vec<u8>) -> impl Future<Output = ()> + Send;

    // #[allow(dead_code)]
    // async fn send_vec_to_team_pes_async(
    //     &self,
    //     _team: Arc<LamellarArchRT>,
    //     _data: Vec<u8>,
    // ){
    //     unimplemented!()
    // }

    fn request_new_alloc(&self, min_size: usize) -> impl Future<Output = ()> + Send;

    fn available_to_send(&self, pe: usize) -> bool;
}

impl LamellaeUtil for Lamellae {
    async fn send_to_pes_async(
        &self,
        pe: Option<usize>,
        team: Arc<LamellarArchRT>,
        data: SerializedData,
    ) {
        match self {
            #[cfg(feature = "enable-rofi-c")]
            Lamellae::RofiC(l) => LamellaeUtil::send_to_pes_async(l, pe, team, data).await,
            #[cfg(feature = "enable-libfabric-basic")]
            Lamellae::LibfabricBasic(l) => LamellaeUtil::send_to_pes_async(l, pe, team, data).await,
            #[cfg(feature = "enable-libfabric")]
            Lamellae::Libfabric(l) => LamellaeUtil::send_to_pes_async(l, pe, team, data).await,
            #[cfg(feature = "enable-libfabric-safe-basic")]
            Lamellae::LibfabricSafeBasic(l) => {
                LamellaeUtil::send_to_pes_async(l, pe, team, data).await
            }
            #[cfg(feature = "enable-ucx-basic")]
            Lamellae::UcxBasic(l) => LamellaeUtil::send_to_pes_async(l, pe, team, data).await,
            #[cfg(feature = "enable-ucx")]
            Lamellae::Ucx(l) => LamellaeUtil::send_to_pes_async(l, pe, team, data).await,
            Lamellae::ShmemDistEmu(l) => LamellaeUtil::send_to_pes_async(l, pe, team, data).await,
            Lamellae::Shmem(l) => LamellaeUtil::send_to_pes_async(l, pe, team, data).await,
            Lamellae::Local(l) => LamellaeUtil::send_to_pes_async(l, pe, team, data).await,
        }
    }

    async fn send_vec_to_pe_async(&self, pe: usize, data: Vec<u8>) {
        match self {
            #[cfg(feature = "enable-rofi-c")]
            Lamellae::RofiC(l) => LamellaeUtil::send_vec_to_pe_async(l, pe, data).await,
            #[cfg(feature = "enable-libfabric-basic")]
            Lamellae::LibfabricBasic(l) => LamellaeUtil::send_vec_to_pe_async(l, pe, data).await,
            #[cfg(feature = "enable-libfabric")]
            Lamellae::Libfabric(l) => LamellaeUtil::send_vec_to_pe_async(l, pe, data).await,
            #[cfg(feature = "enable-libfabric-safe-basic")]
            Lamellae::LibfabricSafeBasic(l) => {
                LamellaeUtil::send_vec_to_pe_async(l, pe, data).await
            }
            #[cfg(feature = "enable-ucx-basic")]
            Lamellae::UcxBasic(l) => LamellaeUtil::send_vec_to_pe_async(l, pe, data).await,
            #[cfg(feature = "enable-ucx")]
            Lamellae::Ucx(l) => LamellaeUtil::send_vec_to_pe_async(l, pe, data).await,
            Lamellae::ShmemDistEmu(l) => LamellaeUtil::send_vec_to_pe_async(l, pe, data).await,
            Lamellae::Shmem(l) => LamellaeUtil::send_vec_to_pe_async(l, pe, data).await,
            Lamellae::Local(l) => LamellaeUtil::send_vec_to_pe_async(l, pe, data).await,
        }
    }

    async fn request_new_alloc(&self, min_size: usize) {
        match self {
            #[cfg(feature = "enable-rofi-c")]
            Lamellae::RofiC(l) => LamellaeUtil::request_new_alloc(l, min_size).await,
            #[cfg(feature = "enable-libfabric-basic")]
            Lamellae::LibfabricBasic(l) => LamellaeUtil::request_new_alloc(l, min_size).await,
            #[cfg(feature = "enable-libfabric")]
            Lamellae::Libfabric(l) => LamellaeUtil::request_new_alloc(l, min_size).await,
            #[cfg(feature = "enable-libfabric-safe-basic")]
            Lamellae::LibfabricSafeBasic(l) => LamellaeUtil::request_new_alloc(l, min_size).await,
            #[cfg(feature = "enable-ucx-basic")]
            Lamellae::UcxBasic(l) => LamellaeUtil::request_new_alloc(l, min_size).await,
            #[cfg(feature = "enable-ucx")]
            Lamellae::Ucx(l) => LamellaeUtil::request_new_alloc(l, min_size).await,
            Lamellae::ShmemDistEmu(l) => LamellaeUtil::request_new_alloc(l, min_size).await,
            Lamellae::Shmem(l) => LamellaeUtil::request_new_alloc(l, min_size).await,
            Lamellae::Local(l) => LamellaeUtil::request_new_alloc(l, min_size).await,
        }
    }

    fn available_to_send(&self, pe: usize) -> bool {
        match self {
            #[cfg(feature = "enable-rofi-c")]
            Lamellae::RofiC(l) => LamellaeUtil::available_to_send(l, pe),
            #[cfg(feature = "enable-libfabric-basic")]
            Lamellae::LibfabricBasic(l) => LamellaeUtil::available_to_send(l, pe),
            #[cfg(feature = "enable-libfabric")]
            Lamellae::Libfabric(l) => LamellaeUtil::available_to_send(l, pe),
            #[cfg(feature = "enable-libfabric-safe-basic")]
            Lamellae::LibfabricSafeBasic(l) => LamellaeUtil::available_to_send(l, pe),
            #[cfg(feature = "enable-ucx-basic")]
            Lamellae::UcxBasic(l) => LamellaeUtil::available_to_send(l, pe),
            #[cfg(feature = "enable-ucx")]
            Lamellae::Ucx(l) => LamellaeUtil::available_to_send(l, pe),
            Lamellae::ShmemDistEmu(l) => LamellaeUtil::available_to_send(l, pe),
            Lamellae::Shmem(l) => LamellaeUtil::available_to_send(l, pe),
            Lamellae::Local(l) => LamellaeUtil::available_to_send(l, pe),
        }
    }
}

/// The value the get-based command queues put in `CmdMsg::msg_hash`: a per-process sequence number.
///
/// It only has to be some value: it is part of the command's own integrity hash (`cmd_hash`, which catches a
/// torn write of the command), and the receiver does not check the message data against it. The receiver
/// knows the data has arrived because it awaits the GET, which resolves once the bytes are placed in its
/// buffer, and the sender keeps the source until the receiver sends `Free`, which happens after that await.
/// (It used to be a checksum of the message that the receiver spun on before awaiting the GET, from when the
/// GET was fire-and-forget; with an awaited GET that only delayed the await and cost O(length) per poll.)
pub(crate) fn next_msg_hash() -> usize {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    loop {
        let hash = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if hash != 0 {
            return hash;
        }
    }
}

/// One-time `[LAMELLAR WARNING]` when a deprecated backend (`libfabric-basic`, `libfabric-safe-basic`; removed in 0.10)
/// is started, however it was chosen (`LAMELLAR_BACKEND`, the compiled-in default, or `with_lamellae`).
#[cfg(any(
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric-safe-basic"
))]
fn warn_deprecated_backend(name: &str) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| crate::warnings::RuntimeWarning::DeprecatedBackend(name).print());
}

//#[tracing::instrument(skip_all, level = "debug")]
// the deprecated libfabric-basic / libfabric-safe-basic still start as before until 0.10
#[allow(deprecated)]
pub(crate) fn create_lamellae(backend: Backend, _num_threads: usize) -> LamellaeBuilder {
    // before this process creates any name in /dev/shm: remove the provably dead ones of earlier jobs (LAMELLAR_SHM_SWEEP)
    if !matches!(backend, Backend::Local) {
        shm_sweep::sweep_stale_segments();
    }
    match backend {
        #[cfg(feature = "enable-rofi-c")]
        Backend::RofiC => {
            fi_provider::warn_if_off_coll_filtered();
            let provider = config().rofi_provider.clone();
            let domain = config().rofi_domain.clone();
            LamellaeBuilder::RofiCBuilder(RofiCBuilder::new(&provider, &domain))
        }
        #[cfg(feature = "enable-libfabric-basic")]
        Backend::LibfabricBasic => {
            warn_deprecated_backend("libfabric-basic");
            fi_provider::warn_if_off_coll_filtered();
            let provider = config().rofi_provider.clone();
            let domain = config().rofi_domain.clone();
            LamellaeBuilder::LibfabricBasicBuilder(LibfabricBasicBuilder::new(&provider, &domain))
        }
        #[cfg(feature = "enable-libfabric")]
        Backend::Libfabric => {
            fi_provider::warn_if_off_coll_filtered();
            let provider = config().rofi_provider.clone();
            let domain = config().rofi_domain.clone();
            LamellaeBuilder::LibfabricBuilder(LibfabricBuilder::new(&provider, &domain))
        }
        #[cfg(feature = "enable-libfabric-safe-basic")]
        Backend::LibfabricSafeBasic => {
            warn_deprecated_backend("libfabric-safe-basic");
            fi_provider::warn_if_off_coll_filtered();
            let provider = config().rofi_provider.clone();
            let domain = config().rofi_domain.clone();
            LamellaeBuilder::LibfabricSafeBasicBuilder(LibfabricSafeBasicBuilder::new(
                &provider, &domain,
            ))
        }
        #[cfg(feature = "enable-ucx-basic")]
        Backend::UcxBasic => LamellaeBuilder::UcxBasicBuilder(UcxBasicBuilder::new()),
        #[cfg(feature = "enable-ucx")]
        Backend::Ucx => LamellaeBuilder::UcxBuilder(UcxBuilder::new()),
        Backend::ShmemDistEmu => LamellaeBuilder::ShmemDistEmuBuilder(ShmemDistEmuBuilder::new()),
        Backend::Shmem => LamellaeBuilder::ShmemBuilder(ShmemBuilder::new()),
        Backend::Local => LamellaeBuilder::LocalBuilder(LocalBuilder::new()),
    }
}
