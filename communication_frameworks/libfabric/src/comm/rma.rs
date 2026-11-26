#![deny(unsafe_op_in_unsafe_fn)]

use crate::Context;
use crate::FI_ADDR_UNSPEC;
use crate::RemoteMemAddrSlice;
use crate::RemoteMemAddrSliceMut;
use crate::RemoteMemoryAddress;
use crate::conn_ep::ConnectedEp;
use crate::connless_ep::ConnlessEp;
use crate::cq::ReadCq;
use crate::enums::ReadMsgOptions;
use crate::enums::WriteMsgOptions;
use crate::ep::Connected;
use crate::ep::Connectionless;
use crate::ep::EndpointBase;
use crate::ep::EndpointImplBase;
use crate::ep::EpState;
use crate::eq::ReadEq;
use crate::fid::AsRawTypedFid;
use crate::fid::AsTypedFid;
use crate::fid::EpRawFid;
use crate::infocapsoptions::ReadMod;
use crate::infocapsoptions::RmaCap;
use crate::infocapsoptions::WriteMod;
use crate::mr::MappedMemoryRegionKey;
use crate::mr::MemoryRegionDesc;
use crate::mr::MemoryRegionSlice;
use crate::mr::MemoryRegionSliceMut;
use crate::trigger::TriggeredContext;
use crate::utils::Either;
use crate::utils::check_error;
use crate::xcontext::TxContextBase;
use crate::xcontext::TxContextImplBase;

use super::message::extract_raw_addr_and_ctx;

#[cfg(test)]
mod posting_shape_tests {
    use super::*;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    struct Probe(crate::fid::OwnedTypedFid<EpRawFid>);
    impl AsTypedFid<EpRawFid> for Probe {
        fn as_typed_fid(&self) -> crate::fid::BorrowedTypedFid<'_, EpRawFid> {
            self.0.as_typed_fid()
        }
        fn as_typed_fid_mut(&self) -> crate::fid::MutBorrowedTypedFid<'_, EpRawFid> {
            self.0.as_typed_fid_mut()
        }
    }
    impl ReadEpImpl for Probe {}
    impl WriteEpImpl for Probe {}
    unsafe extern "C" fn close(_fid: *mut libfabric_sys::fid) -> i32 {
        0
    }
    unsafe extern "C" fn read_vector(
        _ep: EpRawFid,
        iov: *const libfabric_sys::iovec,
        desc: *mut *mut c_void,
        count: usize,
        dest: u64,
        addr: u64,
        key: u64,
        context: *mut c_void,
    ) -> isize {
        // SAFETY: the test supplies live disjoint destination vectors to this synchronous fake provider.
        unsafe {
            if count != 2
                || desc.is_null()
                || *desc != 0x10usize as *mut c_void
                || dest != FI_ADDR_UNSPEC
                || addr != 0x1008
                || key != 7
                || context.is_null()
            {
                return -22;
            }
            let vectors = std::slice::from_raw_parts(iov, count);
            if vectors[0].iov_len != 16 || vectors[1].iov_len != 8 {
                return -22;
            }
            std::slice::from_raw_parts_mut(vectors[0].iov_base.cast::<u64>(), 2)
                .copy_from_slice(&[3, 5]);
            std::slice::from_raw_parts_mut(vectors[1].iov_base.cast::<u64>(), 1)
                .copy_from_slice(&[7]);
        }
        CALLS.fetch_add(1, Ordering::SeqCst);
        0
    }
    unsafe extern "C" fn write_message(
        _ep: EpRawFid,
        msg: *const libfabric_sys::fi_msg_rma,
        flags: u64,
    ) -> isize {
        // SAFETY: the test retains the real native message and all referenced metadata for this callback.
        unsafe {
            let msg = &*msg;
            if msg.iov_count != 1
                || msg.rma_iov_count != 1
                || msg.desc.is_null()
                || *msg.desc != 0x10usize as *mut c_void
                || msg.context.is_null()
                || msg.data != 0x55
                || msg.addr != FI_ADDR_UNSPEC
                || flags != libfabric_sys::FI_COMPLETION as u64
            {
                return -22;
            }
            let remote = &*msg.rma_iov;
            let local = &*msg.msg_iov;
            if remote.addr != 0x1008 || remote.len != 16 || remote.key != 7 || local.iov_len != 16 {
                return -22;
            }
            if std::slice::from_raw_parts(local.iov_base.cast::<u64>(), 2) != [11, 13] {
                return -22;
            }
        }
        CALLS.fetch_add(1, Ordering::SeqCst);
        -11
    }
    #[test]
    fn production_rma_vector_message_shapes_and_errors() {
        CALLS.store(0, Ordering::SeqCst);
        // SAFETY: all function pointers are nullable and raw pointer fields have valid zero representations.
        let mut rma: libfabric_sys::fi_ops_rma = unsafe { std::mem::zeroed() };
        rma.size = std::mem::size_of_val(&rma);
        rma.readv = Some(read_vector);
        rma.writemsg = Some(write_message);
        let mut ops: libfabric_sys::fi_ops = unsafe { std::mem::zeroed() };
        ops.close = Some(close);
        let mut endpoint: libfabric_sys::fid_ep = unsafe { std::mem::zeroed() };
        endpoint.rma = &mut rma;
        endpoint.fid.ops = &mut ops;
        let probe = Probe(crate::fid::OwnedTypedFid::from(&mut endpoint as EpRawFid));
        let key = MappedMemoryRegionKey::for_atomic_test(7);
        let desc = [MemoryRegionDesc::from_raw(0x10usize as *mut c_void); 2];
        let mut out0 = [0u64; 2];
        let mut out1 = [0u64];
        let vectors = [
            crate::iovec::IoVecMut::from_slice(&mut out0),
            crate::iovec::IoVecMut::from_slice(&mut out1),
        ];
        let mut context_word = 0u64;
        // SAFETY: fake provider completes synchronously with live descriptor/vector/context storage.
        unsafe {
            probe.readv_impl(
                &vectors,
                Some(&desc),
                None,
                RemoteMemoryAddress::from_raw(0x1008usize as *const u8),
                &key,
                Some((&mut context_word as *mut u64).cast()),
            )
        }
        .unwrap();
        assert_eq!(out0, [3, 5]);
        assert_eq!(out1, [7]);
        let input = [11u64, 13];
        let vectors = [crate::iovec::IoVec::from_slice(&input)];
        let mut remote = crate::iovec::RemoteMemAddrVec::new();
        remote.push_raw(
            RemoteMemoryAddress::from_raw(0x1008usize as *const u8),
            16,
            &key,
        );
        let mut context = crate::Context(crate::ContextType::Context1(Box::new(
            crate::Context1::new(9),
        )));
        let message = crate::msg::MsgRmaConnected::from_iov_slice(
            &vectors,
            Some(&desc[..1]),
            &remote,
            Some(0x55),
            &mut context,
        );
        // SAFETY: every referenced input/message/context remains live through synchronous callback completion.
        let error = unsafe {
            probe.writemsg_impl(Either::Right(&message), WriteMsgOptions::new().completion())
        }
        .unwrap_err();
        assert_eq!(error.c_err, 11);
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);
        drop(probe);
    }
}

pub(crate) trait ReadEpImpl: AsTypedFid<EpRawFid> {
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_impl<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        src_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: Option<*mut std::ffi::c_void>,
    ) -> Result<(), crate::error::Error> {
        let (raw_addr, ctx) = extract_raw_addr_and_ctx(src_addr, context);
        // SAFETY: the unsafe caller guarantees the documented range/descriptor/ownership/completion contract;
        // this FFI call preserves its exact pointers, byte counts, address/key, flags and optional context.
        let err = unsafe {
            libfabric_sys::inlined_fi_read(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                buf.as_mut_ptr().cast(),
                std::mem::size_of_val(buf),
                desc.map_or(std::ptr::null_mut(), |d| d.as_raw()),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                ctx,
            )
        };
        check_error(err)
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_impl(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        src_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: Option<*mut std::ffi::c_void>,
    ) -> Result<(), crate::error::Error> {
        let (raw_addr, ctx) = extract_raw_addr_and_ctx(src_addr, context);
        // SAFETY: the unsafe caller guarantees the documented range/descriptor/ownership/completion contract;
        // this FFI call preserves its exact pointers, byte counts, address/key, flags and optional context.
        let err = unsafe {
            libfabric_sys::inlined_fi_readv(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                iov.as_ptr().cast(),
                desc.map_or(std::ptr::null_mut(), |d| std::mem::transmute(d.as_ptr())),
                iov.len(),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                ctx,
            )
        };
        check_error(err)
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readmsg_impl(
        &self,
        msg: Either<&crate::msg::MsgRmaMut, &crate::msg::MsgRmaConnectedMut>,
        options: ReadMsgOptions,
    ) -> Result<(), crate::error::Error> {
        let c_rma_msg = match msg {
            Either::Left(msg) => msg.inner(),
            Either::Right(msg) => msg.inner(),
        };

        // SAFETY: the unsafe caller guarantees the documented range/descriptor/ownership/completion contract;
        // this FFI call preserves its exact pointers, byte counts, address/key, flags and optional context.
        let err = unsafe {
            libfabric_sys::inlined_fi_readmsg(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                c_rma_msg,
                options.as_raw(),
            )
        };
        check_error(err)
    }
}

pub trait ReadEp {
    /// Read data from a remote memory region into local buffer `buf`
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read` without a provided context
    unsafe fn read_from<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [ReadEp::read_from] but with a context argument provided
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read`
    unsafe fn read_from_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error>;
    unsafe fn read_from_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error>;
    /// Similar to [ReadEp::read_from] with a list of buffers `iov` instead of a single buffer to store the data ranges read
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_readv` with no context`
    unsafe fn readv_from(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [ReadEp::readv_from] but providing a context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_readv`
    unsafe fn readv_from_with_context(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error>;
    unsafe fn readv_from_triggered(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error>;
    unsafe fn readmsg_from(
        &self,
        msg: &crate::msg::MsgRmaMut,
        options: ReadMsgOptions,
    ) -> Result<(), crate::error::Error>;
}

pub trait ReadEpMrSlice: ReadEp {
    /// Read data from a remote memory region into local buffer `buf`
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read` without a provided context
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_mr_slice_from<T: Copy, RT: Copy>(
        &self,
        mr_slice: &mut MemoryRegionSliceMut,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.read_from(
                mr_slice.as_mut_slice(),
                Some(desc),
                src_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    /// Similar to [ReadEp::read_from] but with a context argument provided
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_mr_slice_from_with_context<T: Copy, RT: Copy>(
        &self,
        mr_slice: &mut MemoryRegionSliceMut,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.read_from_with_context(
                mr_slice.as_mut_slice(),
                Some(desc),
                src_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_mr_slice_from_triggered<T: Copy, RT: Copy>(
        &self,
        mr_slice: &mut MemoryRegionSliceMut,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.read_from_triggered(
                mr_slice.as_mut_slice(),
                Some(desc),
                src_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }
}

impl<EP: ReadEp> ReadEpMrSlice for EP {}

pub trait ReadRemoteMemAddrSliceEp: ReadEp {
    /// Read data from a remote memory region into local buffer `buf`
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read` without a provided context
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_slice_from<T: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        src_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSlice<T>,
    ) -> Result<(), crate::error::Error> {
        assert!(
            std::mem::size_of_val(buf) == rma_iov.mem_size(),
            "Source and destination slice sizes do not match"
        );
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            ReadEp::read_from(
                self,
                buf,
                desc,
                src_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
            )
        }
    }

    /// Similar to [ReadEp::read_from] but with a context argument provided
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_slice_from_with_context<T: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        src_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSlice<T>,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        assert!(
            std::mem::size_of_val(buf) == rma_iov.mem_size(),
            "Source and destination slice sizes do not match"
        );
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            ReadEp::read_from_with_context(
                self,
                buf,
                desc,
                src_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_slice_from_triggered<T: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        src_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSlice<T>,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        assert!(
            std::mem::size_of_val(buf) == rma_iov.mem_size(),
            "Source and destination slice sizes do not match"
        );
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            ReadEp::read_from_triggered(
                self,
                buf,
                desc,
                src_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// Similar to [ReadEp::read_from] with a list of buffers `iov` instead of a single buffer to store the data ranges read
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_readv` with no context`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_slice_from(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        src_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSlice<u8>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            ReadEp::readv_from(
                self,
                iov,
                desc,
                src_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
            )
        }
    }

    /// Similar to [ReadEp::readv_from] but providing a context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_readv`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_slice_from_with_context(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        src_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSlice<u8>,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            ReadEp::readv_from_with_context(
                self,
                iov,
                desc,
                src_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_slice_from_triggered(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        src_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSlice<u8>,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            ReadEp::readv_from_triggered(
                self,
                iov,
                desc,
                src_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readmsg_slice_from(
        &self,
        msg: &crate::msg::MsgRmaMut,
        options: ReadMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { ReadEp::readmsg_from(self, msg, options) }
    }
}

pub trait ConnectedReadEp {
    /// Similar to [ReadEp::read_from] but without specifying a src network address
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read` with no context and `src_addr` = `FI_ADDR_UNSPEC`
    unsafe fn read<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [ReadEp::read] but providing a context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read` with `src_addr` = `FI_ADDR_UNSPEC`
    unsafe fn read_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error>;
    unsafe fn read_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [ReadEp::readv_from] but without specifying a network address
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_readv` with no context and `src_addr` set to `FI_ADDR_UNSPEC`
    unsafe fn readv(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [ReadEp::readv] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_readv` with `src_addr` set to `FI_ADDR_UNSPEC`
    unsafe fn readv_with_context(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error>;
    unsafe fn readv_triggered(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error>;

    /// Read from remote node with the specifications provided by the `msg` argument
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_readmsg`
    unsafe fn readmsg(
        &self,
        msg: &crate::msg::MsgRmaConnectedMut,
        options: ReadMsgOptions,
    ) -> Result<(), crate::error::Error>;
}

pub trait ConnectedReadEpMrSlice: ConnectedReadEp {
    /// Read data from a remote memory region into local buffer `buf` without specifying a src network address
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read` with no context and `src_addr` = `FI_ADDR_UNSPEC`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_mr_slice<T: Copy, RT: Copy>(
        &self,
        mr_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.read(mr_slice.as_mut_slice(), Some(desc), mem_addr, mapped_key) }
    }

    /// Similar to [ConnectedReadEp::read] but providing a context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read` with `src_addr` = `FI_ADDR_UNSPEC`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_mr_slice_with_context<T: Copy, RT: Copy>(
        &self,
        mr_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.read_with_context(
                mr_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_mr_slice_triggered<T: Copy, RT: Copy>(
        &self,
        mr_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.read_triggered(
                mr_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }
}

impl<EP: ConnectedReadEp> ConnectedReadEpMrSlice for EP {}

pub trait ConnectedReadRemoteMemAddrSliceEp: ConnectedReadEp {
    /// Similar to [ReadEp::read_from] but without specifying a src network address
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read` with no context and `src_addr` = `FI_ADDR_UNSPEC`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_slice<T: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        rma_iov: &RemoteMemAddrSlice<T>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { ConnectedReadEp::read(self, buf, desc, rma_iov.mem_address(), rma_iov.key()) }
    }

    /// Similar to [ReadEp::read] but providing a context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_read` with `src_addr` = `FI_ADDR_UNSPEC`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_slice_with_context<T: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        rma_iov: &RemoteMemAddrSlice<T>,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            ConnectedReadEp::read_with_context(
                self,
                buf,
                desc,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_slice_triggered<T: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        rma_iov: &RemoteMemAddrSlice<T>,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            ConnectedReadEp::read_triggered(
                self,
                buf,
                desc,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// Similar to [ReadEp::readv_from] but without specifying a network address
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_readv` with no context and `src_addr` set to `FI_ADDR_UNSPEC`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_slice(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        rma_iov: &RemoteMemAddrSlice<u8>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { ConnectedReadEp::readv(self, iov, desc, rma_iov.mem_address(), rma_iov.key()) }
    }

    /// Similar to [ReadEp::readv] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_readv` with `src_addr` set to `FI_ADDR_UNSPEC`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_slice_with_context(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        rma_iov: &RemoteMemAddrSlice<u8>,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            ConnectedReadEp::readv_with_context(
                self,
                iov,
                desc,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_slice_triggered(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        rma_iov: &RemoteMemAddrSlice<u8>,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            ConnectedReadEp::readv_triggered(
                self,
                iov,
                desc,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// Read from remote node with the specifications provided by the `msg` argument
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's reading from cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_readmsg`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readmsg_slice(
        &self,
        msg: &crate::msg::MsgRmaConnectedMut,
        options: ReadMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { ConnectedReadEp::readmsg(self, msg, options) }
    }
}

impl<EP: ReadEpImpl + ConnlessEp> ReadEp for EP {
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_from<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.read_impl(buf, desc, Some(src_addr), mem_addr, mapped_key, None) }
    }
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_from_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.read_impl(
                buf,
                desc,
                Some(src_addr),
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_from_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.read_impl(
                buf,
                desc,
                Some(src_addr),
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_from(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<u8>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.readv_impl(iov, desc, Some(src_addr), mem_addr, mapped_key, None) }
    }
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_from_with_context(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<u8>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.readv_impl(
                iov,
                desc,
                Some(src_addr),
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_from_triggered(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        src_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<u8>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.readv_impl(
                iov,
                desc,
                Some(src_addr),
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readmsg_from(
        &self,
        msg: &crate::msg::MsgRmaMut,
        options: ReadMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.readmsg_impl(Either::Left(msg), options) }
    }
}

impl<EP: ReadEp> ReadRemoteMemAddrSliceEp for EP {}

impl<EP: ReadEpImpl + ConnectedEp> ConnectedReadEp for EP {
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.read_impl(buf, desc, None, mem_addr, mapped_key, None) }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.read_impl(
                buf,
                desc,
                None,
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn read_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &mut [T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.read_impl(
                buf,
                desc,
                None,
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<u8>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.readv_impl(iov, desc, None, mem_addr, mapped_key, None) }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_with_context(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<u8>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.readv_impl(
                iov,
                desc,
                None,
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readv_triggered(
        &self,
        iov: &[crate::iovec::IoVecMut],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<u8>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.readv_impl(
                iov,
                desc,
                None,
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and remain readable. Local
    /// destination ranges must be writable, mutually disjoint and exclusive, with matching registration descriptors.
    /// Keep local buffers/registrations, remote ownership, address mapping and context live until read completion.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn readmsg(
        &self,
        msg: &crate::msg::MsgRmaConnectedMut,
        options: ReadMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.readmsg_impl(Either::Right(msg), options) }
    }
}

impl<EP: ConnectedReadEp> ConnectedReadRemoteMemAddrSliceEp for EP {}

impl<EP: RmaCap + ReadMod, EQ: ?Sized + ReadEq, CQ: ?Sized + ReadCq> ReadEpImpl
    for EndpointImplBase<EP, EQ, CQ>
{
}

impl<I: RmaCap + ReadMod, STATE: EpState, CQ: ?Sized + ReadCq> ReadEpImpl
    for TxContextImplBase<I, STATE, CQ>
{
}

impl<I: RmaCap + ReadMod, STATE: EpState, CQ: ?Sized + ReadCq> ReadEpImpl
    for TxContextBase<I, STATE, CQ>
{
}

impl<E: ReadEpImpl> ReadEpImpl for EndpointBase<E, Connected> {}
impl<E: ReadEpImpl> ReadEpImpl for EndpointBase<E, Connectionless> {}

pub(crate) trait WriteEpImpl: AsTypedFid<EpRawFid> {
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_impl<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: Option<*mut std::ffi::c_void>,
    ) -> Result<(), crate::error::Error> {
        let (raw_addr, ctx) = extract_raw_addr_and_ctx(dest_addr, context);
        // SAFETY: the unsafe caller guarantees the documented range/descriptor/ownership/completion contract;
        // this FFI call preserves its exact pointers, byte counts, address/key, flags and optional context.
        let err = unsafe {
            libfabric_sys::inlined_fi_write(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                buf.as_ptr().cast(),
                std::mem::size_of_val(buf),
                desc.map_or(std::ptr::null_mut(), |d| d.as_raw()),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                ctx,
            )
        };
        check_error(err)
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_write_impl<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let raw_addr = if let Some(addr) = dest_addr {
            addr.raw_addr()
        } else {
            FI_ADDR_UNSPEC
        };

        // SAFETY: the unsafe caller guarantees the documented range/descriptor/ownership/completion contract;
        // this FFI call preserves its exact pointers, byte counts, address/key, flags and optional context.
        let err = unsafe {
            libfabric_sys::inlined_fi_inject_write(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                buf.as_ptr().cast(),
                std::mem::size_of_val(buf),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
            )
        };
        check_error(err)
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_impl(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: Option<*mut std::ffi::c_void>,
    ) -> Result<(), crate::error::Error> {
        let (raw_addr, ctx) = extract_raw_addr_and_ctx(dest_addr, context);
        // SAFETY: the unsafe caller guarantees the documented range/descriptor/ownership/completion contract;
        // this FFI call preserves its exact pointers, byte counts, address/key, flags and optional context.
        let err = unsafe {
            libfabric_sys::inlined_fi_writev(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                iov.as_ptr().cast(),
                desc.map_or(std::ptr::null_mut(), |d| std::mem::transmute(d.as_ptr())),
                iov.len(),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                ctx,
            )
        };
        check_error(err)
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_impl<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: Option<*mut std::ffi::c_void>,
    ) -> Result<(), crate::error::Error> {
        let (raw_addr, ctx) = extract_raw_addr_and_ctx(dest_addr, context);
        // SAFETY: the unsafe caller guarantees the documented range/descriptor/ownership/completion contract;
        // this FFI call preserves its exact pointers, byte counts, address/key, flags and optional context.
        let err = unsafe {
            libfabric_sys::inlined_fi_writedata(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                buf.as_ptr().cast(),
                std::mem::size_of_val(buf),
                desc.map_or(std::ptr::null_mut(), |d| d.as_raw()),
                data,
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                ctx,
            )
        };
        check_error(err)
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_writedata_impl<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        data: u64,
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let raw_addr = if let Some(addr) = dest_addr {
            addr.raw_addr()
        } else {
            FI_ADDR_UNSPEC
        };
        // SAFETY: the unsafe caller guarantees the documented range/descriptor/ownership/completion contract;
        // this FFI call preserves its exact pointers, byte counts, address/key, flags and optional context.
        let err = unsafe {
            libfabric_sys::inlined_fi_inject_writedata(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                buf.as_ptr().cast(),
                std::mem::size_of_val(buf),
                data,
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
            )
        };
        check_error(err)
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writemsg_impl(
        &self,
        msg: Either<&crate::msg::MsgRma, &crate::msg::MsgRmaConnected>,
        options: WriteMsgOptions,
    ) -> Result<(), crate::error::Error> {
        let c_msg_rma = match msg {
            Either::Left(msg) => msg.inner(),
            Either::Right(msg) => msg.inner(),
        };
        // SAFETY: the unsafe caller guarantees the documented range/descriptor/ownership/completion contract;
        // this FFI call preserves its exact pointers, byte counts, address/key, flags and optional context.
        let err = unsafe {
            libfabric_sys::inlined_fi_writemsg(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                c_msg_rma,
                options.as_raw(),
            )
        };
        check_error(err)
    }
}

pub trait WriteRemoteMemAddrSliceEp: WriteEp {
    /// Write data to a remote memory region from local buffer `buf` to remote address mem_addr
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write` without a provided context
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_slice_to<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSliceMut<T>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.write_to(buf, desc, dest_addr, rma_iov.mem_address(), rma_iov.key()) }
    }

    /// Similar to [WriteEp::write_to] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_slice_to_with_context<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSliceMut<T>,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.write_to_with_context(
                buf,
                desc,
                dest_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// Similar to [WriteEp::write_to] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_slice_to_triggered<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSliceMut<T>,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.write_to_triggered(
                buf,
                desc,
                dest_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_inject`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_write_slice_to<T: Copy>(
        &self,
        buf: &[T],
        dest_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSliceMut<T>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.inject_write_to(buf, dest_addr, rma_iov.mem_address(), rma_iov.key()) }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_inject_writedata`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_writedata_slice_to<T: Copy>(
        &self,
        buf: &[T],
        data: u64,
        dest_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSliceMut<T>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.inject_writedata_to(buf, data, dest_addr, rma_iov.mem_address(), rma_iov.key())
        }
    }

    /// Similar to [WriteEp::write_to] but with a list of buffers `iov` instead of a single buffer to transfer
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev` without a provided context
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_slice_to(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSliceMut<u8>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writev_to(iov, desc, dest_addr, rma_iov.mem_address(), rma_iov.key()) }
    }

    /// Similar to [WriteEp::writev_to] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_slice_to_with_context(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSliceMut<u8>,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writev_to_with_context(
                iov,
                desc,
                dest_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// Similar to [WriteEp::writev_to] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_slice_to_triggered(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSliceMut<u8>,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writev_to_triggered(
                iov,
                desc,
                dest_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` without providing a context.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_slice_to<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        dest_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSliceMut<T>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_to(
                buf,
                desc,
                data,
                dest_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` .
    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_slice_to_with_context<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        dest_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSliceMut<T>,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_to_with_context(
                buf,
                desc,
                data,
                dest_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` .
    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_slice_to_triggered<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        dest_addr: &crate::MappedAddress,
        rma_iov: &RemoteMemAddrSliceMut<T>,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_to_triggered(
                buf,
                desc,
                data,
                dest_addr,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writemsg_slice_to(
        &self,
        msg: &crate::msg::MsgRma,
        options: WriteMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writemsg_to(msg, options) }
    }
}

pub trait WriteEp {
    /// Write data to a remote memory region from local buffer `buf` to remote address mem_addr
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write` without a provided context
    unsafe fn write_to<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [WriteEp::write_to] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write`.
    unsafe fn write_to_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [WriteEp::write_to] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write`.
    unsafe fn write_to_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error>;

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_inject`.
    unsafe fn inject_write_to<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_inject_writedata`.
    unsafe fn inject_writedata_to<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [WriteEp::write_to] but with a list of buffers `iov` instead of a single buffer to transfer
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev` without a provided context
    unsafe fn writev_to(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [WriteEp::writev_to] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev`.
    unsafe fn writev_to_with_context(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [WriteEp::writev_to] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev`.
    unsafe fn writev_to_triggered(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error>;

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` without providing a context.
    unsafe fn writedata_to<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` .
    #[allow(clippy::too_many_arguments)]
    unsafe fn writedata_to_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error>;

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` .
    #[allow(clippy::too_many_arguments)]
    unsafe fn writedata_to_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error>;

    unsafe fn writemsg_to(
        &self,
        msg: &crate::msg::MsgRma,
        options: WriteMsgOptions,
    ) -> Result<(), crate::error::Error>;
}

pub trait ConnectedWriteEp {
    /// Similar to [WriteEp::write_to] but without specifying a destination network address (e.g., for connected endpoints)
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write` with dest_addr = FI_ADDR_UNSPEC and no context.
    unsafe fn write<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [WriteEp::write] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write` with `dest_addr` = `FI_ADDR_UNSPEC`.
    unsafe fn write_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [WriteEp::write] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write` with `dest_addr` = `FI_ADDR_UNSPEC`.
    unsafe fn write_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error>;

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_inject` with `dest_addr` = `FI_ADDR_UNSPEC`.
    unsafe fn inject_write<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_inject_writedata` with `dest_addr` = `FI_ADDR_UNSPEC`.
    unsafe fn inject_writedata<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [WriteEp::writev_to] but without specifying a network address
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev` with `dest_addr` = `FI_ADDR_UNSPEC` and no contex.
    unsafe fn writev(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [WriteEp::writev] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev` with `dest_addr` = `FI_ADDR_UNSPEC`.
    unsafe fn writev_with_context(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error>;

    /// Similar to [WriteEp::writev] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev` with `dest_addr` = `FI_ADDR_UNSPEC`.
    unsafe fn writev_triggered(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error>;

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` with no context and `dest_addr` = `FI_ADDR_UNSPEC`.
    unsafe fn writedata<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error>;

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` `dest_addr` = `FI_ADDR_UNSPEC`.
    unsafe fn writedata_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error>;

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` `dest_addr` = `FI_ADDR_UNSPEC`.
    unsafe fn writedata_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error>;

    /// Transfer data base on the specifications provided by the `msg`
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writemsg`
    unsafe fn writemsg(
        &self,
        msg: &crate::msg::MsgRmaConnected,
        options: WriteMsgOptions,
    ) -> Result<(), crate::error::Error>;
}

pub trait WriteEpMrSlice: WriteEp {
    /// Write data to a remote memory region from a local MemoryRegionSlice
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_mr_slice_to<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.write_to(
                mr_slice.as_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    /// Similar to [WriteEpMrSlice::write_mr_slice_to] but with a provided context
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_mr_slice_to_with_context<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.write_to_with_context(
                mr_slice.as_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    /// Similar to [WriteEpMrSlice::write_mr_slice_to] but with a provided triggered context
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_mr_slice_to_triggered<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.write_to_triggered(
                mr_slice.as_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_mr_slice_to<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_to(
                mr_slice.as_slice(),
                Some(desc),
                data,
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_mr_slice_to_with_context<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_to_with_context(
                mr_slice.as_slice(),
                Some(desc),
                data,
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_mr_slice_to_triggered<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_to_triggered(
                mr_slice.as_slice(),
                Some(desc),
                data,
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_write_mr_slice_to<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.inject_write_to(mr_slice.as_slice(), dest_addr, mem_addr, mapped_key) }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_writedata_mr_slice_to<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.inject_writedata_to(mr_slice.as_slice(), data, dest_addr, mem_addr, mapped_key)
        }
    }
}

impl<EP: WriteEp> WriteEpMrSlice for EP {}

pub trait ConnectedWriteEpMrSlice: ConnectedWriteEp {
    /// Write data to a remote memory region from a local MemoryRegionSlice, for connected endpoints
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_mr_slice<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.write(mr_slice.as_slice(), Some(desc), mem_addr, mapped_key) }
    }

    /// Similar to [ConnectedWriteEpMrSlice::write_mr_slice] but with a provided context
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_mr_slice_with_context<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.write_with_context(
                mr_slice.as_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    /// Similar to [ConnectedWriteEpMrSlice::write_mr_slice] but with a provided triggered context
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_mr_slice_triggered<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.write_triggered(
                mr_slice.as_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_mr_slice<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writedata(mr_slice.as_slice(), Some(desc), data, mem_addr, mapped_key) }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_mr_slice_with_context<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_with_context(
                mr_slice.as_slice(),
                Some(desc),
                data,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_mr_slice_triggered<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = mr_slice.desc();

        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_triggered(
                mr_slice.as_slice(),
                Some(desc),
                data,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_write_mr_slice<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.inject_write(mr_slice.as_slice(), mem_addr, mapped_key) }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed to be valid
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_writedata_mr_slice<T: Copy, RT: Copy>(
        &self,
        mr_slice: &MemoryRegionSlice,
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.inject_writedata(mr_slice.as_slice(), data, mem_addr, mapped_key) }
    }
}

impl<EP: ConnectedWriteEp> ConnectedWriteEpMrSlice for EP {}

pub trait ConnectedWriteRemoteMemAddrSliceEp: ConnectedWriteEp {
    /// Similar to [WriteEp::write_to] but without specifying a destination network address (e.g., for connected endpoints)
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write` with dest_addr = FI_ADDR_UNSPEC and no context.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_slice<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        rma_iov: &RemoteMemAddrSliceMut<T>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.write(buf, desc, rma_iov.mem_address(), rma_iov.key()) }
    }

    /// Similar to [WriteEp::write] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write` with `dest_addr` = `FI_ADDR_UNSPEC`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_slice_with_context<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        rma_iov: &RemoteMemAddrSliceMut<T>,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.write_with_context(buf, desc, rma_iov.mem_address(), rma_iov.key(), context) }
    }

    /// Similar to [WriteEp::write] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_write` with `dest_addr` = `FI_ADDR_UNSPEC`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_slice_triggered<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        rma_iov: &RemoteMemAddrSliceMut<T>,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.write_triggered(buf, desc, rma_iov.mem_address(), rma_iov.key(), context) }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_inject` with `dest_addr` = `FI_ADDR_UNSPEC`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_write_slice<T: Copy>(
        &self,
        buf: &[T],
        rma_iov: &RemoteMemAddrSliceMut<T>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.inject_write(buf, rma_iov.mem_address(), rma_iov.key()) }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_inject_writedata` with `dest_addr` = `FI_ADDR_UNSPEC`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_writedata_slice<T: Copy>(
        &self,
        buf: &[T],
        data: u64,
        rma_iov: &RemoteMemAddrSliceMut<T>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.inject_writedata(buf, data, rma_iov.mem_address(), rma_iov.key()) }
    }

    /// Similar to [WriteEp::writev_to] but without specifying a network address
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev` with `dest_addr` = `FI_ADDR_UNSPEC` and no contex.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_slice(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        rma_iov: &RemoteMemAddrSliceMut<u8>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writev(iov, desc, rma_iov.mem_address(), rma_iov.key()) }
    }

    /// Similar to [WriteEp::writev] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev` with `dest_addr` = `FI_ADDR_UNSPEC`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_slice_with_context(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        rma_iov: &RemoteMemAddrSliceMut<u8>,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writev_with_context(iov, desc, rma_iov.mem_address(), rma_iov.key(), context)
        }
    }

    /// Similar to [WriteEp::writev] but with a provided context
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writev` with `dest_addr` = `FI_ADDR_UNSPEC`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_slice_triggered(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        rma_iov: &RemoteMemAddrSliceMut<u8>,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writev_triggered(iov, desc, rma_iov.mem_address(), rma_iov.key(), context) }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` with no context and `dest_addr` = `FI_ADDR_UNSPEC`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_slice<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        rma_iov: &RemoteMemAddrSliceMut<T>,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writedata(buf, desc, data, rma_iov.mem_address(), rma_iov.key()) }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` `dest_addr` = `FI_ADDR_UNSPEC`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_slice_with_context<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        rma_iov: &RemoteMemAddrSliceMut<T>,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_with_context(
                buf,
                desc,
                data,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writedata` `dest_addr` = `FI_ADDR_UNSPEC`.
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_slice_triggered<T: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        rma_iov: &RemoteMemAddrSliceMut<T>,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_triggered(
                buf,
                desc,
                data,
                rma_iov.mem_address(),
                rma_iov.key(),
                context,
            )
        }
    }

    /// Transfer data base on the specifications provided by the `msg`
    ///
    /// The operation is only expected to have completed when a respective Completion has been generated
    ///
    /// # Safety
    /// This function is unsafe because the remote memory address that it's writing to cannot be guaranteed
    /// to be valid
    ///  
    /// Equivalent to `fi_writemsg`
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writemsg_slice(
        &self,
        msg: &crate::msg::MsgRmaConnected,
        options: WriteMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writemsg(msg, options) }
    }
}

impl<EP: WriteEpImpl + ConnlessEp> WriteEp for EP {
    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_to<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.write_impl(buf, desc, Some(dest_addr), mem_addr, mapped_key, None) }
    }
    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_to_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.write_impl(
                buf,
                desc,
                Some(dest_addr),
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }
    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_to_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.write_impl(
                buf,
                desc,
                Some(dest_addr),
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_write_to<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.inject_write_impl(buf, Some(dest_addr), mem_addr, mapped_key) }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_to(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writev_impl(iov, desc, Some(dest_addr), mem_addr, mapped_key, None) }
    }
    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_to_with_context(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writev_impl(
                iov,
                desc,
                Some(dest_addr),
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }
    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_to_triggered(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writev_impl(
                iov,
                desc,
                Some(dest_addr),
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_to<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writedata_impl(buf, desc, data, Some(dest_addr), mem_addr, mapped_key, None) }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_to_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_impl(
                buf,
                desc,
                data,
                Some(dest_addr),
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_to_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_impl(
                buf,
                desc,
                data,
                Some(dest_addr),
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_writedata_to<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        data: u64,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.inject_writedata_impl(buf, data, Some(dest_addr), mem_addr, mapped_key) }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writemsg_to(
        &self,
        msg: &crate::msg::MsgRma,
        options: WriteMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writemsg_impl(Either::Left(msg), options) }
    }
}

impl<EP: WriteEp> WriteRemoteMemAddrSliceEp for EP {}

impl<EP: WriteEpImpl + ConnectedEp> ConnectedWriteEp for EP {
    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.write_impl(buf, desc, None, mem_addr, mapped_key, None) }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.write_impl(
                buf,
                desc,
                None,
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn write_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.write_impl(
                buf,
                desc,
                None,
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_write<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.inject_write_impl(buf, None, mem_addr, mapped_key) }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writev_impl(iov, desc, None, mem_addr, mapped_key, None) }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_with_context(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writev_impl(
                iov,
                desc,
                None,
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writev_triggered(
        &self,
        iov: &[crate::iovec::IoVec],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writev_impl(
                iov,
                desc,
                None,
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writedata_impl(buf, desc, data, None, mem_addr, mapped_key, None) }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_with_context<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_impl(
                buf,
                desc,
                data,
                None,
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// The trigger/context and referenced buffers additionally remain valid through deferred execution/completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writedata_triggered<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe {
            self.writedata_impl(
                buf,
                desc,
                data,
                None,
                mem_addr,
                mapped_key,
                Some(context.inner_mut()),
            )
        }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Inject copies local operands before returning, but remote completion/visibility still requires synchronization.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn inject_writedata<T: Copy, RT: Copy>(
        &self,
        buf: &[T],
        data: u64,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.inject_writedata_impl(buf, data, None, mem_addr, mapped_key) }
    }

    #[inline]
    /// # Safety
    /// The remote registered range/key/address must cover the transferred byte count and permit writes. Local
    /// input and registration descriptors must match and remain readable; exclude conflicting target accesses.
    /// Retain buffers/registrations, remote ownership, address mapping and context until the required completion.
    /// Local completion permits source reuse only; do not infer remote visibility or delivery completion from posting.
    /// Vector descriptor arrays must cover every entry; local and remote byte totals and message flags must agree.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn writemsg(
        &self,
        msg: &crate::msg::MsgRmaConnected,
        options: WriteMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: the caller upholds the underlying operation contract; this adapter preserves the
        // existing buffers/descriptors/remote range/context and performs no asynchronous lifetime tracking.
        unsafe { self.writemsg_impl(Either::Right(msg), options) }
    }
}

impl<EP: ConnectedWriteEp> ConnectedWriteRemoteMemAddrSliceEp for EP {}

impl<EP: RmaCap + WriteMod, EQ: ?Sized + ReadEq, CQ: ?Sized + ReadCq> WriteEpImpl
    for EndpointImplBase<EP, EQ, CQ>
{
}

impl<I: RmaCap + WriteMod, STATE: EpState, CQ: ?Sized + ReadCq> WriteEpImpl
    for TxContextImplBase<I, STATE, CQ>
{
}

impl<I: RmaCap + WriteMod, STATE: EpState, CQ: ?Sized + ReadCq> WriteEpImpl
    for TxContextBase<I, STATE, CQ>
{
}

impl<E: WriteEpImpl> WriteEpImpl for EndpointBase<E, Connected> {}
impl<E: WriteEpImpl> WriteEpImpl for EndpointBase<E, Connectionless> {}

pub trait ReadWriteEp: ReadEp + WriteEp {}
impl<EP: ReadEp + WriteEp> ReadWriteEp for EP {}
