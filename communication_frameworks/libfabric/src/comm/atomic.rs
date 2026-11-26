#![deny(unsafe_op_in_unsafe_fn)]

use super::message::extract_raw_addr_and_ctx;
use crate::AsFiOrBoolType;
use crate::AsFiType;
use crate::Context;
use crate::FI_ADDR_UNSPEC;
use crate::RemoteMemAddrSlice;
use crate::RemoteMemAddrSliceMut;
use crate::RemoteMemoryAddress;
use crate::conn_ep::ConnectedEp;
use crate::connless_ep::ConnlessEp;
use crate::cq::ReadCq;
use crate::enums::AtomicFetchMsgOptions;
use crate::enums::AtomicMsgOptions;
use crate::enums::AtomicOp;
use crate::enums::FetchAtomicOp;
use crate::ep::Connected;
use crate::ep::Connectionless;
use crate::ep::EndpointBase;
use crate::ep::EndpointImplBase;
use crate::ep::EpState;
use crate::eq::ReadEq;
use crate::fid::AsRawTypedFid;
use crate::fid::AsTypedFid;
use crate::fid::EpRawFid;
use crate::infocapsoptions::AtomicCap;
use crate::infocapsoptions::ReadMod;
use crate::infocapsoptions::WriteMod;
use crate::mr::MappedMemoryRegionKey;
use crate::mr::MemoryRegionDesc;
use crate::mr::MemoryRegionSlice;
use crate::mr::MemoryRegionSliceMut;
use crate::trigger::TriggeredContext;
use crate::utils::Either;
use crate::utils::check_error;
use crate::xcontext::RxContextBase;
use crate::xcontext::RxContextImplBase;
use crate::xcontext::TxContextBase;
use crate::xcontext::TxContextImplBase;

// Internal posting invariant: these crate-private traits are not reexported, and all calls are made by this
// module's unsafe public/generated operation APIs. Those APIs require the type/count/registration agreement and
// buffer/context lifetime through completion. Helpers only post; they do not establish ownership themselves.
pub(crate) trait AtomicWriteEpImpl: AsTypedFid<EpRawFid> + AtomicValidEp {
    #[allow(clippy::too_many_arguments)]
    fn atomic_impl<T: AsFiOrBoolType, RT: AsFiOrBoolType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: Option<*mut std::ffi::c_void>,
        op: crate::enums::AtomicOp,
    ) -> Result<(), crate::error::Error> {
        let (raw_addr, ctx) = extract_raw_addr_and_ctx(dest_addr, context);
        // SAFETY: the closed set of unsafe posting entry points establishes the module invariant above;
        // this call preserves their pointers/counts/descriptors and provider metadata without extending lifetimes.
        let err = unsafe {
            libfabric_sys::inlined_fi_atomic(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                buf.as_ptr().cast(),
                buf.len(),
                desc.map_or(std::ptr::null_mut(), |d| d.as_raw()),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                T::as_fi_or_bool_datatype(),
                op.as_raw(),
                ctx,
            )
        };
        check_error(err)
    }

    #[allow(clippy::too_many_arguments)]
    fn atomicv_impl<T: AsFiOrBoolType, RT: AsFiOrBoolType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: Option<*mut std::ffi::c_void>,
        op: crate::enums::AtomicOp,
    ) -> Result<(), crate::error::Error> {
        let (raw_addr, ctx) = extract_raw_addr_and_ctx(dest_addr, context);
        // SAFETY: the closed set of unsafe posting entry points establishes the module invariant above;
        // this call preserves their pointers/counts/descriptors and provider metadata without extending lifetimes.
        let err = unsafe {
            libfabric_sys::inlined_fi_atomicv(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                ioc.as_ptr().cast(),
                desc.map_or(std::ptr::null_mut(), |d| std::mem::transmute(d.as_ptr())),
                ioc.len(),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                T::as_fi_or_bool_datatype(),
                op.as_raw(),
                ctx,
            )
        };
        check_error(err)
    }

    fn atomicmsg_impl<T: AsFiType>(
        &self,
        msg: Either<&crate::msg::MsgAtomic<T>, &crate::msg::MsgAtomicConnected<T>>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error> {
        let c_atomic_msg = match msg {
            Either::Left(msg) => msg.inner(),
            Either::Right(msg) => msg.inner(),
        };

        // SAFETY: the closed set of unsafe posting entry points establishes the module invariant above;
        // this call preserves their pointers/counts/descriptors and provider metadata without extending lifetimes.
        let err = unsafe {
            libfabric_sys::inlined_fi_atomicmsg(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                c_atomic_msg,
                options.as_raw(),
            )
        };
        check_error(err)
    }

    #[allow(clippy::too_many_arguments)]
    fn inject_atomic_impl<T: AsFiOrBoolType, RT: AsFiOrBoolType>(
        &self,
        buf: &[T],
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: crate::enums::AtomicOp,
    ) -> Result<(), crate::error::Error> {
        let raw_addr = if let Some(addr) = dest_addr {
            addr.raw_addr()
        } else {
            FI_ADDR_UNSPEC
        };
        // SAFETY: the closed set of unsafe posting entry points establishes the module invariant above;
        // this call preserves their pointers/counts/descriptors and provider metadata without extending lifetimes.
        let err = unsafe {
            libfabric_sys::inlined_fi_inject_atomic(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                buf.as_ptr().cast(),
                buf.len(),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                T::as_fi_or_bool_datatype(),
                op.as_raw(),
            )
        };
        check_error(err)
    }
}

macro_rules! gen_atomic_op_decl_single {
    ($func:ident (< $( $N:ident $(: $b0:ident $(+$b:ident)* )? ),* >),  ($self: ident, $($p: ident : $t: ty),*)) =>
    {
        unsafe fn $func< $( $N $(: $b0 $(+$b)* )? ),* >
        (
            &$self,
            $($p: $t),*
        ) -> Result<(), crate::error::Error>;
    };

    ($func:ident (),  $($p_and_t: tt)*) => {
        gen_atomic_op_decl_single!($func (<>), $($p_and_t),*);
    };
}

macro_rules! gen_atomic_op_decl {
    ($gen: tt, $args: tt, $($func:ident),+) =>
    {
        $(
            gen_atomic_op_decl_single!($func $gen, $args);
        )+
    }
}

macro_rules! gen_compare_atomic_op_def_single {
    ($func:ident (< $( $N:ident $(: $b0:ident $(+$b:ident)* )? ),* >), ($self:ident, $($p:ident : $t:ty),*), $inner:ident ($($vals:expr),*), $op:path) => {
        /// # Safety
        /// The underlying compare-atomic operation's type/count, descriptor, remote address/key/range and
        /// provider requirements apply. Operand/compare buffers stay readable and result buffers exclusive,
        /// with registrations/address mapping/context (and trigger when used) retained until completion.
        #[inline]
        #[deny(unsafe_op_in_unsafe_fn)]
        unsafe fn $func< $( $N $(: $b0 $(+$b)* )? ),* >(&$self, $($p:$t),*) -> Result<(), crate::error::Error> {
            // SAFETY: this unsafe adapter preserves buffers/counts/address/context metadata and operation;
            // its caller upholds all compare-atomic validity, aliasing and asynchronous lifetime requirements.
            unsafe { $self.$inner($($vals,)* $op) }
        }
    };
}

macro_rules! gen_atomic_op_def_single {
    ($func:ident $gen:tt, $args:tt, compare_atomic_impl $vals:tt, $op:path) => {
        gen_compare_atomic_op_def_single!($func $gen, $args, compare_atomic_impl $vals, $op);
    };
    ($func:ident $gen:tt, $args:tt, compare_atomicv_impl $vals:tt, $op:path) => {
        gen_compare_atomic_op_def_single!($func $gen, $args, compare_atomicv_impl $vals, $op);
    };
    ($func:ident $gen:tt, $args:tt, compare_atomicmsg_impl $vals:tt, $op:path) => {
        gen_compare_atomic_op_def_single!($func $gen, $args, compare_atomicmsg_impl $vals, $op);
    };
    ($func:ident (< $( $N:ident $(: $b0:ident $(+$b:ident)* )? ),* >),  ($self: ident, $($p: ident : $t: ty),*), $inner_func:ident ($($vals: expr),*), $op: path) =>
    {
        #[inline]
        unsafe fn $func< $( $N $(: $b0 $(+$b)* )? ),* >
        (
            &$self,
            $($p: $t),*
        ) -> Result<(), crate::error::Error>
        {
            $self.$inner_func($($vals,)* $op)
        }
    };

    ($func:ident (),  $p_and_t: tt, $inner_func:ident $vals: tt, $op: path) => {
        gen_atomic_op_def_single!($func (<>), $p_and_t, $inner_func $vals, $op);
    };
}

macro_rules! gen_atomic_op_def {
    ($gen: tt, $args: tt, $inner_func: ident $vals: tt, $($op: path,)+, $($func:ident),+) =>
    {
        $(
            gen_atomic_op_def_single!($func $gen, $args, $inner_func $vals, $op);
        )+
    }
}

pub trait AtomicWriteEp {
    unsafe fn atomic_to<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    atomic_min_to, atomic_max_to, atomic_sum_to,  atomic_prod_to, atomic_bor_to, atomic_band_to, atomic_bxor_to, atomic_write_to
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
    atomic_lor_to, atomic_land_to, atomic_lxor_to
    );

    unsafe fn atomic_to_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    atomic_min_to_with_context, atomic_max_to_with_context, atomic_sum_to_with_context,  atomic_prod_to_with_context, atomic_bor_to_with_context, atomic_band_to_with_context, atomic_bxor_to_with_context, atomic_write_to_with_context
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    atomic_lor_to_with_context, atomic_land_to_with_context, atomic_lxor_to_with_context
    );

    unsafe fn atomic_to_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    atomic_min_to_triggered, atomic_max_to_triggered, atomic_sum_to_triggered,  atomic_prod_to_triggered, atomic_bor_to_triggered, atomic_band_to_triggered, atomic_bxor_to_triggered, atomic_write_to_triggered
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    atomic_lor_to_triggered, atomic_land_to_triggered, atomic_lxor_to_triggered
    );

    unsafe fn atomicv_to<T: AsFiType, RT: AsFiType>(
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    atomicv_min_to, atomicv_max_to, atomicv_sum_to,  atomicv_prod_to, atomicv_bor_to, atomicv_band_to, atomicv_bxor_to, atomicv_write_to
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
    atomicv_lor_to, atomicv_land_to, atomicv_lxor_to
    );

    unsafe fn atomicv_to_with_context<T: AsFiType, RT: AsFiType>(
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    atomicv_min_to_with_context, atomicv_max_to_with_context, atomicv_sum_to_with_context,  atomicv_prod_to_with_context, atomicv_bor_to_with_context, atomicv_band_to_with_context, atomicv_bxor_to_with_context, atomicv_write_to_with_context
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    atomicv_lor_to_with_context, atomicv_land_to_with_context, atomicv_lxor_to_with_context
    );

    unsafe fn atomicv_to_triggered<T: AsFiType, RT: AsFiType>(
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    atomicv_min_to_triggered, atomicv_max_to_triggered, atomicv_sum_to_triggered,  atomicv_prod_to_triggered, atomicv_bor_to_triggered, atomicv_band_to_triggered, atomicv_bxor_to_triggered, atomicv_write_to_triggered
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    atomicv_lor_to_triggered, atomicv_land_to_triggered, atomicv_lxor_to_triggered
    );

    unsafe fn atomicmsg_to<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgAtomic<T>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error>;

    unsafe fn atomic_inject_to<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: crate::enums::AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    atomic_inject_min_to, atomic_inject_max_to, atomic_inject_sum_to,  atomic_inject_prod_to, atomic_inject_bor_to, atomic_inject_band_to, atomic_inject_bxor_to, atomic_inject_write_to
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
    atomic_inject_lor_to, atomic_inject_land_to, atomic_inject_lxor_to
    );
}

macro_rules! gen_atomic_mr_op_def_single {
    ($func:ident (< $( $N:ident $(: $b0:ident $(+$b:ident)* )? ),* >),  ($self: ident, $($p: ident : $t: ty),*), ($($vals: expr),*), $base_func: ident) =>
    {
        /// # Safety
        /// The underlying atomic operation's requirements apply: the endpoint/provider must support the type,
        /// operation and count; remote address/key/range and all local descriptors must match those buffers.
        /// Keep buffers, registrations, address mapping and any context alive and appropriately unaliased until
        /// completion (or operand-copy completion for inject); triggered operations must also retain their trigger.
        /// Slice wrappers do not by themselves validate cross-type counts or asynchronous buffer lifetimes.
        #[deny(unsafe_op_in_unsafe_fn)]
        unsafe fn $func< $( $N $(: $b0 $(+$b)* )? ),* >
        (
            &$self,
            $($p: $t),*
        ) -> Result<(), crate::error::Error>
        {
            // SAFETY: this unsafe adapter forwards the same buffers/registration/address/context metadata;
            // the caller upholds the underlying operation's type, count, access and completion-lifetime contract.
            unsafe { $self.$base_func($($vals,)*) }
        }
    };

    ($func:ident (),  $p_and_t: tt, $vals: tt, $base_func: ident) => {
        gen_atomic_mr_op_def_single!($func (<>), $p_and_t, $vals, $base_func);
    };
}

macro_rules! gen_atomic_mr_op_def {
    ($gen: tt, $args: tt, $vals: tt, $($base_func: ident,)+, $($func:ident),+) =>
    {
        $(
            gen_atomic_mr_op_def_single!($func $gen, $args, $vals, $base_func);
        )+
    }
}

// TODO: Enable support for boolean operations
pub trait AtomicWriteEpMrSlice: AtomicWriteEp {
    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        mr_slice: &MemoryRegionSlice,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        (mr_slice.as_slice(), Some(mr_slice.desc()), dest_addr, mem_addr, mapped_key),
        atomic_min_to, atomic_max_to, atomic_sum_to,  atomic_prod_to, atomic_bor_to, atomic_band_to, atomic_bxor_to,, atomic_mr_min_to, atomic_mr_max_to, atomic_mr_sum_to,  atomic_mr_prod_to, atomic_mr_bor_to, atomic_mr_band_to, atomic_mr_bxor_to
    );

    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        mr_slice: &MemoryRegionSlice,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        (mr_slice.as_slice(), Some(mr_slice.desc()), dest_addr, mem_addr, mapped_key, context),
        atomic_min_to_with_context, atomic_max_to_with_context, atomic_sum_to_with_context,  atomic_prod_to_with_context, atomic_bor_to_with_context, atomic_band_to_with_context, atomic_bxor_to_with_context,, atomic_mr_min_to_with_context, atomic_mr_max_to_with_context, atomic_mr_sum_to_with_context,  atomic_mr_prod_to_with_context, atomic_mr_bor_to_with_context, atomic_mr_band_to_with_context, atomic_mr_bxor_to_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        mr_slice: &MemoryRegionSlice,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        (mr_slice.as_slice(), Some(mr_slice.desc()), dest_addr, mem_addr, mapped_key, context),
        atomic_min_to_triggered, atomic_max_to_triggered, atomic_sum_to_triggered,  atomic_prod_to_triggered, atomic_bor_to_triggered, atomic_band_to_triggered, atomic_bxor_to_triggered,, atomic_mr_min_to_triggered, atomic_mr_max_to_triggered, atomic_mr_sum_to_triggered,  atomic_mr_prod_to_triggered, atomic_mr_bor_to_triggered, atomic_mr_band_to_triggered, atomic_mr_bxor_to_triggered
    );

    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        mr_slice: &MemoryRegionSlice,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        (mr_slice.as_slice(), dest_addr, mem_addr, mapped_key),
        atomic_inject_min_to, atomic_inject_max_to, atomic_inject_sum_to,  atomic_inject_prod_to, atomic_inject_bor_to, atomic_inject_band_to, atomic_inject_bxor_to,, atomic_mr_inject_min_to, atomic_mr_inject_max_to, atomic_mr_inject_sum_to,  atomic_mr_inject_prod_to, atomic_mr_inject_bor_to, atomic_mr_inject_band_to, atomic_mr_inject_bxor_to
    );
}

impl<EP: AtomicWriteEp> AtomicWriteEpMrSlice for EP {}

pub trait ConnectedAtomicWriteEp {
    unsafe fn atomic_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        ctx: &mut Context,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    atomic_min_with_context, atomic_max_with_context, atomic_sum_with_context, atomic_prod_with_context, atomic_bor_with_context, atomic_band_with_context, atomic_bxor_with_context, atomic_write_with_context
    );
    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    atomic_lor_with_context, atomic_land_with_context, atomic_lxor_with_context
    );

    unsafe fn atomic<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),atomic_min, atomic_max, atomic_sum, atomic_prod, atomic_bor, atomic_band, atomic_bxor, atomic_write
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
    atomic_lor, atomic_land, atomic_lxor
    );

    unsafe fn atomic_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    atomic_min_triggered, atomic_max_triggered, atomic_sum_triggered, atomic_prod_triggered, atomic_bor_triggered, atomic_band_triggered, atomic_bxor_triggered, atomic_write_triggered
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    atomic_lor_triggered, atomic_land_triggered, atomic_lxor_triggered
    );

    unsafe fn atomicv<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    atomicv_min, atomicv_max, atomicv_sum, atomicv_prod, atomicv_bor, atomicv_band, atomicv_bxor, atomicv_write
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
    atomicv_lor, atomicv_land, atomicv_lxor
    );

    unsafe fn atomicv_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    atomicv_min_with_context, atomicv_max_with_context, atomicv_sum_with_context, atomicv_prod_with_context, atomicv_bor_with_context, atomicv_band_with_context, atomicv_bxor_with_context, atomicv_write_with_context
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    atomicv_lor_with_context, atomicv_land_with_context, atomicv_lxor_with_context
    );

    unsafe fn atomicv_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    atomicv_min_triggered, atomicv_max_triggered, atomicv_sum_triggered, atomicv_prod_triggered, atomicv_bor_triggered, atomicv_band_triggered, atomicv_bxor_triggered, atomicv_write_triggered
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    atomicv_lor_triggered, atomicv_land_triggered, atomicv_lxor_triggered
    );

    unsafe fn atomicmsg<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgAtomicConnected<T>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error>;

    unsafe fn atomic_inject<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    atomic_inject_min, atomic_inject_max, atomic_inject_sum, atomic_inject_prod, atomic_inject_bor, atomic_inject_band, atomic_inject_bxor, atomic_inject_write
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
    atomic_inject_lor, atomic_inject_land, atomic_inject_lxor
    );
}

pub trait ConnectedAtomicWriteEpMrSlice: ConnectedAtomicWriteEp {
    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        mr_slice: &MemoryRegionSlice,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        (mr_slice.as_slice(), Some(mr_slice.desc()), mem_addr, mapped_key),
        atomic_min, atomic_max, atomic_sum,  atomic_prod, atomic_bor, atomic_band, atomic_bxor, atomic_write,, atomic_mr_min, atomic_mr_max, atomic_mr_sum,  atomic_mr_prod, atomic_mr_bor, atomic_mr_band, atomic_mr_bxor, atomic_mr_write
    );

    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        mr_slice: &MemoryRegionSlice,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        (mr_slice.as_slice(), Some(mr_slice.desc()), mem_addr, mapped_key, context),
        atomic_min_with_context, atomic_max_with_context, atomic_sum_with_context,  atomic_prod_with_context, atomic_bor_with_context, atomic_band_with_context, atomic_bxor_with_context, atomic_write_with_context,, atomic_mr_min_with_context, atomic_mr_max_with_context, atomic_mr_sum_with_context,  atomic_mr_prod_with_context, atomic_mr_bor_with_context, atomic_mr_band_with_context, atomic_mr_bxor_with_context, atomic_mr_write_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        mr_slice: &MemoryRegionSlice,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        (mr_slice.as_slice(), Some(mr_slice.desc()), mem_addr, mapped_key, context),
        atomic_min_triggered, atomic_max_triggered, atomic_sum_triggered,  atomic_prod_triggered, atomic_bor_triggered, atomic_band_triggered, atomic_bxor_triggered, atomic_write_triggered,, atomic_mr_min_triggered, atomic_mr_max_triggered, atomic_mr_sum_triggered,  atomic_mr_prod_triggered, atomic_mr_bor_triggered, atomic_mr_band_triggered, atomic_mr_bxor_triggered, atomic_mr_write_triggered
    );

    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        mr_slice: &MemoryRegionSlice,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        (mr_slice.as_slice(), mem_addr, mapped_key),
        atomic_inject_min, atomic_inject_max, atomic_inject_sum,  atomic_inject_prod, atomic_inject_bor, atomic_inject_band, atomic_inject_bxor,, atomic_mr_inject_min, atomic_mr_inject_max, atomic_mr_inject_sum,  atomic_mr_inject_prod, atomic_mr_inject_bor, atomic_mr_inject_band, atomic_mr_inject_bxor
    );
}

impl<EP: ConnectedAtomicWriteEp> ConnectedAtomicWriteEpMrSlice for EP {}

#[cfg(test)]
mod mr_forwarding_macro_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Probe(AtomicUsize);

    impl Probe {
        unsafe fn generic_base<T: Copy>(
            &self,
            input: &[T],
            output: &mut [T],
        ) -> Result<(), crate::error::Error> {
            output.copy_from_slice(input);
            self.0.fetch_add(input.len(), Ordering::Relaxed);
            Ok(())
        }

        unsafe fn bool_base(
            &self,
            input: &[bool],
            output: &mut [bool],
        ) -> Result<(), crate::error::Error> {
            output.copy_from_slice(input);
            self.0.fetch_add(input.len(), Ordering::Relaxed);
            Ok(())
        }

        gen_atomic_mr_op_def_single!(forward_generic(<T: Copy>),
            (self, input: &[T], output: &mut [T]), (input, output), generic_base);
        gen_atomic_mr_op_def_single!(forward_bool(),
            (self, input: &[bool], output: &mut [bool]), (input, output), bool_base);
    }

    #[test]
    fn generic_adapter_forwards_each_buffer_once() {
        let probe = Probe(AtomicUsize::new(0));
        let input = [3u64, 5, 7];
        let mut output = [0u64; 3];
        // SAFETY: the probe copies between live disjoint same-length slices synchronously.
        unsafe { probe.forward_generic(&input, &mut output) }.unwrap();
        assert_eq!(output, input);
        assert_eq!(probe.0.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn non_generic_adapter_and_empty_buffers_are_preserved() {
        let probe = Probe(AtomicUsize::new(0));
        let mut output = [false; 2];
        // SAFETY: live disjoint matching slices, and this probe completes synchronously.
        unsafe { probe.forward_bool(&[true, false], &mut output) }.unwrap();
        assert_eq!(output, [true, false]);
        unsafe { probe.forward_bool(&[], &mut []) }.unwrap();
        assert_eq!(probe.0.load(Ordering::Relaxed), 2);
    }
}

pub trait AtomicWriteRemoteMemAddrSliceEp: AtomicWriteEp {
    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>
    ),
        (
            buf,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomic_min_to, atomic_max_to, atomic_sum_to,  atomic_prod_to, atomic_bor_to, atomic_band_to, atomic_bxor_to, atomic_write_to,, atomic_min_mr_slice_to, atomic_max_mr_slice_to, atomic_sum_mr_slice_to,  atomic_prod_mr_slice_to, atomic_bor_mr_slice_to, atomic_band_mr_slice_to, atomic_bxor_mr_slice_to, atomic_write_mr_slice_to
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<bool>
    ),
        (
            buf,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomic_lor_to, atomic_land_to, atomic_lxor_to,, atomic_lor_mr_slice_to, atomic_land_mr_slice_to, atomic_lxor_mr_slice_to
    );
    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut Context
    ),
        (
            buf,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomic_min_to_with_context, atomic_max_to_with_context, atomic_sum_to_with_context,  atomic_prod_to_with_context, atomic_bor_to_with_context, atomic_band_to_with_context, atomic_bxor_to_with_context, atomic_write_to_with_context,, atomic_min_mr_slice_to_with_context, atomic_max_mr_slice_to_with_context, atomic_sum_mr_slice_to_with_context,  atomic_prod_mr_slice_to_with_context, atomic_bor_mr_slice_to_with_context, atomic_band_mr_slice_to_with_context, atomic_bxor_mr_slice_to_with_context, atomic_write_mr_slice_to_with_context
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<bool>,
        context: &mut Context
    ),
        (
            buf,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomic_lor_to_with_context, atomic_land_to_with_context, atomic_lxor_to_with_context,, atomic_lor_mr_slice_to_with_context, atomic_land_mr_slice_to_with_context, atomic_lxor_mr_slice_to_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut TriggeredContext
    ),
        (
            buf,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomic_min_to_triggered, atomic_max_to_triggered, atomic_sum_to_triggered,  atomic_prod_to_triggered, atomic_bor_to_triggered, atomic_band_to_triggered, atomic_bxor_to_triggered, atomic_write_to_triggered,, atomic_min_mr_slice_to_triggered, atomic_max_mr_slice_to_triggered, atomic_sum_mr_slice_to_triggered,  atomic_prod_mr_slice_to_triggered, atomic_bor_mr_slice_to_triggered, atomic_band_mr_slice_to_triggered, atomic_bxor_mr_slice_to_triggered, atomic_write_mr_slice_to_triggered
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<bool>,
        context: &mut TriggeredContext
    ),
        (
            buf,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomic_lor_to_triggered, atomic_land_to_triggered, atomic_lxor_to_triggered,, atomic_lor_mr_slice_to_triggered, atomic_land_mr_slice_to_triggered, atomic_lxor_mr_slice_to_triggered
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>
    ),
        (
            ioc,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomicv_min_to, atomicv_max_to, atomicv_sum_to,  atomicv_prod_to, atomicv_bor_to, atomicv_band_to, atomicv_bxor_to, atomicv_write_to,, atomicv_min_mr_slice_to, atomicv_max_mr_slice_to, atomicv_sum_mr_slice_to,  atomicv_prod_mr_slice_to, atomicv_bor_mr_slice_to, atomicv_band_mr_slice_to, atomicv_bxor_mr_slice_to, atomicv_write_mr_slice_to
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<bool>
    ),
        (
            ioc,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomicv_lor_to, atomicv_land_to, atomicv_lxor_to,, atomicv_lor_mr_slice_to, atomicv_land_mr_slice_to, atomicv_lxor_mr_slice_to
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut Context
    ),
        (
            ioc,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomicv_min_to_with_context, atomicv_max_to_with_context, atomicv_sum_to_with_context,  atomicv_prod_to_with_context, atomicv_bor_to_with_context, atomicv_band_to_with_context, atomicv_bxor_to_with_context, atomicv_write_to_with_context,, atomicv_min_mr_slice_to_with_context, atomicv_max_mr_slice_to_with_context, atomicv_sum_mr_slice_to_with_context,  atomicv_prod_mr_slice_to_with_context, atomicv_bor_mr_slice_to_with_context, atomicv_band_mr_slice_to_with_context, atomicv_bxor_mr_slice_to_with_context, atomicv_write_mr_slice_to_with_context
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<bool>,
        context: &mut Context
    ),
        (
            ioc,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomicv_lor_to_with_context, atomicv_land_to_with_context, atomicv_lxor_to_with_context,, atomicv_lor_mr_slice_to_with_context, atomicv_land_mr_slice_to_with_context, atomicv_lxor_mr_slice_to_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut TriggeredContext
    ),
        (
            ioc,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomicv_min_to_triggered, atomicv_max_to_triggered, atomicv_sum_to_triggered,  atomicv_prod_to_triggered, atomicv_bor_to_triggered, atomicv_band_to_triggered, atomicv_bxor_to_triggered, atomicv_write_to_triggered,, atomicv_min_mr_slice_to_triggered, atomicv_max_mr_slice_to_triggered, atomicv_sum_mr_slice_to_triggered,  atomicv_prod_mr_slice_to_triggered, atomicv_bor_mr_slice_to_triggered, atomicv_band_mr_slice_to_triggered, atomicv_bxor_mr_slice_to_triggered, atomicv_write_mr_slice_to_triggered
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<bool>,
        context: &mut TriggeredContext
    ),
        (
            ioc,
            desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomicv_lor_to_triggered, atomicv_land_to_triggered, atomicv_lxor_to_triggered,, atomicv_lor_mr_slice_to_triggered, atomicv_land_mr_slice_to_triggered, atomicv_lxor_mr_slice_to_triggered
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomicmsg_slice_to<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgAtomic<T>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // assert!(msg.slice().mem_len() == std::mem::size_of_val(msg.buf()));
        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe { self.atomicmsg_to(msg, options) }
    }

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>
    ),
        (
            buf,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomic_inject_min_to, atomic_inject_max_to, atomic_inject_sum_to,  atomic_inject_prod_to, atomic_inject_bor_to, atomic_inject_band_to, atomic_inject_bxor_to, atomic_inject_write_to,, atomic_inject_min_mr_slice_to, atomic_inject_max_mr_slice_to, atomic_inject_sum_mr_slice_to,  atomic_inject_prod_mr_slice_to, atomic_inject_bor_mr_slice_to, atomic_inject_band_mr_slice_to, atomic_inject_bxor_mr_slice_to, atomic_inject_write_mr_slice_to
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<bool>
    ),
        (
            buf,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomic_inject_lor_to, atomic_inject_land_to, atomic_inject_lxor_to,, atomic_inject_lor_mr_slice_to, atomic_inject_land_mr_slice_to, atomic_inject_lxor_mr_slice_to
    );
}

pub trait ConnectedAtomicWriteRemoteMemAddrSliceEp: ConnectedAtomicWriteEp {
    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_slice: &RemoteMemAddrSliceMut<RT>
    ),
        (
            buf,
            desc,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomic_min, atomic_max, atomic_sum,  atomic_prod, atomic_bor, atomic_band, atomic_bxor, atomic_write,, atomic_min_mr_slice, atomic_max_mr_slice, atomic_sum_mr_slice,  atomic_prod_mr_slice, atomic_bor_mr_slice, atomic_band_mr_slice, atomic_bxor_mr_slice, atomic_write_mr_slice
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_slice: &RemoteMemAddrSliceMut<bool>
    ),
        (
            buf,
            desc,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomic_lor, atomic_land, atomic_lxor,, atomic_lor_mr_slice, atomic_land_mr_slice, atomic_lxor_mr_slice
    );
    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_slice: &RemoteMemAddrSliceMut<RT>,
        context: &mut Context
    ),
        (
            buf,
            desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomic_min_with_context, atomic_max_with_context, atomic_sum_with_context,  atomic_prod_with_context, atomic_bor_with_context, atomic_band_with_context, atomic_bxor_with_context, atomic_write_with_context,, atomic_min_mr_slice_with_context, atomic_max_mr_slice_with_context, atomic_sum_mr_slice_with_context,  atomic_prod_mr_slice_with_context, atomic_bor_mr_slice_with_context, atomic_band_mr_slice_with_context, atomic_bxor_mr_slice_with_context, atomic_write_mr_slice_with_context
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_slice: &RemoteMemAddrSliceMut<bool>,
        context: &mut Context
    ),
        (
            buf,
            desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomic_lor_with_context, atomic_land_with_context, atomic_lxor_with_context,, atomic_lor_mr_slice_with_context, atomic_land_mr_slice_with_context, atomic_lxor_mr_slice_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_slice: &RemoteMemAddrSliceMut<RT>,
        context: &mut TriggeredContext
    ),
        (
            buf,
            desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomic_min_triggered, atomic_max_triggered, atomic_sum_triggered,  atomic_prod_triggered, atomic_bor_triggered, atomic_band_triggered, atomic_bxor_triggered, atomic_write_triggered,, atomic_min_mr_slice_triggered, atomic_max_mr_slice_triggered, atomic_sum_mr_slice_triggered,  atomic_prod_mr_slice_triggered, atomic_bor_mr_slice_triggered, atomic_band_mr_slice_triggered, atomic_bxor_mr_slice_triggered, atomic_write_mr_slice_triggered
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_slice: &RemoteMemAddrSliceMut<bool>,
        context: &mut TriggeredContext
    ),
        (
            buf,
            desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomic_lor_triggered, atomic_land_triggered, atomic_lxor_triggered,, atomic_lor_mr_slice_triggered, atomic_land_mr_slice_triggered, atomic_lxor_mr_slice_triggered
    );

    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_slice: &RemoteMemAddrSliceMut<RT>
    ),
        (
            ioc,
            desc,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomicv_min, atomicv_max, atomicv_sum,  atomicv_prod, atomicv_bor, atomicv_band, atomicv_bxor, atomicv_write,, atomicv_min_mr_slice, atomicv_max_mr_slice, atomicv_sum_mr_slice,  atomicv_prod_mr_slice, atomicv_bor_mr_slice, atomicv_band_mr_slice, atomicv_bxor_mr_slice, atomicv_write_mr_slice
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_slice: &RemoteMemAddrSliceMut<bool>
    ),
        (
            ioc,
            desc,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomicv_lor, atomicv_land, atomicv_lxor,, atomicv_lor_mr_slice, atomicv_land_mr_slice, atomicv_lxor_mr_slice
    );

    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_slice: &RemoteMemAddrSliceMut<RT>,
        context: &mut Context
    ),
        (
            ioc,
            desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomicv_min_with_context, atomicv_max_with_context, atomicv_sum_with_context,  atomicv_prod_with_context, atomicv_bor_with_context, atomicv_band_with_context, atomicv_bxor_with_context, atomicv_write_with_context,, atomicv_min_mr_slice_with_context, atomicv_max_mr_slice_with_context, atomicv_sum_mr_slice_with_context,  atomicv_prod_mr_slice_with_context, atomicv_bor_mr_slice_with_context, atomicv_band_mr_slice_with_context, atomicv_bxor_mr_slice_with_context, atomicv_write_mr_slice_with_context
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_slice: &RemoteMemAddrSliceMut<bool>,
        context: &mut Context
    ),
        (
            ioc,
            desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomicv_lor_with_context, atomicv_land_with_context, atomicv_lxor_with_context,, atomicv_lor_mr_slice_with_context, atomicv_land_mr_slice_with_context, atomicv_lxor_mr_slice_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_slice: &RemoteMemAddrSliceMut<RT>,
        context: &mut TriggeredContext
    ),
        (
            ioc,
            desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomicv_min_triggered, atomicv_max_triggered, atomicv_sum_triggered,  atomicv_prod_triggered, atomicv_bor_triggered, atomicv_band_triggered, atomicv_bxor_triggered, atomicv_write_triggered,, atomicv_min_tmr_slice_riggered, atomicv_max_tmr_slice_riggered, atomicv_sum_tmr_slice_riggered,  atomicv_prod_mr_slice_triggered, atomicv_bor_tmr_slice_riggered, atomicv_band_mr_slice_triggered, atomicv_bxor_mr_slice_triggered, atomicv_write_mr_slice_triggered
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_slice: &RemoteMemAddrSliceMut<bool>,
        context: &mut TriggeredContext
    ),
        (
            ioc,
            desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        atomicv_lor_triggered, atomicv_land_triggered, atomicv_lxor_triggered,, atomicv_lor_tmr_slice_riggered, atomicv_land_mr_slice_triggered, atomicv_lxor_mr_slice_triggered
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomicmsg_slice<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgAtomicConnected<T>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // assert!(msg.slice().mem_len() == std::mem::size_of_val(msg.buf()));
        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe { self.atomicmsg(msg, options) }
    }

    gen_atomic_mr_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        dest_slice: &RemoteMemAddrSliceMut<RT>
    ),
        (
            buf,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomic_inject_min, atomic_inject_max, atomic_inject_sum,  atomic_inject_prod, atomic_inject_bor, atomic_inject_band, atomic_inject_bxor, atomic_inject_write,, atomic_inject_min_mr_slice, atomic_inject_max_mr_slice, atomic_inject_sum_mr_slice,  atomic_inject_prod_mr_slice, atomic_inject_bor_mr_slice, atomic_inject_band_mr_slice, atomic_inject_bxor_mr_slice, atomic_inject_write_mr_slice
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        dest_slice: &RemoteMemAddrSliceMut<bool>
    ),
        (
            buf,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        atomic_inject_lor, atomic_inject_land, atomic_inject_lxor,, atomic_inject_lor_mr_slice, atomic_inject_land_mr_slice, atomic_inject_lxor_mr_slice
    );
}

impl<EP: AtomicWriteEp> AtomicWriteRemoteMemAddrSliceEp for EP {}

impl<EP: AtomicWriteEpImpl + ConnlessEp> AtomicWriteEp for EP {
    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomic_to<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomic_impl(buf, desc, Some(dest_addr), mem_addr, mapped_key, None, op)
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        atomic_impl(buf, desc, Some(dest_addr), mem_addr, mapped_key, None), AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomic_min_to, atomic_max_to, atomic_sum_to, atomic_prod_to, atomic_bor_to, atomic_band_to, atomic_bxor_to, atomic_write_to
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
        atomic_impl(buf, desc, Some(dest_addr), mem_addr, mapped_key, None), AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomic_lor_to, atomic_land_to, atomic_lxor_to
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomic_to_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomic_impl(
            buf,
            desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        atomic_impl(buf, desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())), AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomic_min_to_with_context, atomic_max_to_with_context, atomic_sum_to_with_context, atomic_prod_to_with_context, atomic_bor_to_with_context, atomic_band_to_with_context, atomic_bxor_to_with_context, atomic_write_to_with_context
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        atomic_impl(buf, desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())), AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomic_lor_to_with_context, atomic_land_to_with_context, atomic_lxor_to_with_context
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomic_to_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomic_impl(
            buf,
            desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        atomic_impl(buf, desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())),  AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomic_min_to_triggered, atomic_max_to_triggered, atomic_sum_to_triggered, atomic_prod_to_triggered, atomic_bor_to_triggered, atomic_band_to_triggered, atomic_bxor_to_triggered, atomic_write_to_triggered
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        atomic_impl(buf, desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())),  AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomic_lor_to_triggered, atomic_land_to_triggered, atomic_lxor_to_triggered
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomicv_to<T: AsFiType, RT: AsFiType>(
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomicv_impl(ioc, desc, Some(dest_addr), mem_addr, mapped_key, None, op)
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        atomicv_impl(ioc, desc, Some(dest_addr), mem_addr, mapped_key, None), AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomicv_min_to, atomicv_max_to, atomicv_sum_to, atomicv_prod_to, atomicv_bor_to, atomicv_band_to, atomicv_bxor_to, atomicv_write_to
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
        atomicv_impl(ioc, desc, Some(dest_addr), mem_addr, mapped_key, None), AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomicv_lor_to, atomicv_land_to, atomicv_lxor_to
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomicv_to_with_context<T: AsFiType, RT: AsFiType>(
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        ctx: &mut Context,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomicv_impl(
            ioc,
            desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(ctx.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        ctx: &mut Context
    ),
        atomicv_impl(ioc, desc, Some(dest_addr), mem_addr, mapped_key, Some(ctx.inner_mut())), AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomicv_min_to_with_context, atomicv_max_to_with_context, atomicv_sum_to_with_context, atomicv_prod_to_with_context, atomicv_bor_to_with_context, atomicv_band_to_with_context, atomicv_bxor_to_with_context, atomicv_write_to_with_context
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        ctx: &mut Context
    ),
        atomicv_impl(ioc, desc, Some(dest_addr), mem_addr, mapped_key, Some(ctx.inner_mut())), AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomicv_lor_to_with_context, atomicv_land_to_with_context, atomicv_lxor_to_with_context
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomicv_to_triggered<T: AsFiType, RT: AsFiType>(
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        ctx: &mut TriggeredContext,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomicv_impl(
            ioc,
            desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(ctx.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        ctx: &mut TriggeredContext
    ),
        atomicv_impl(ioc, desc, Some(dest_addr), mem_addr, mapped_key, Some(ctx.inner_mut())), AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite ,,
        atomicv_min_to_triggered, atomicv_max_to_triggered, atomicv_sum_to_triggered, atomicv_prod_to_triggered, atomicv_bor_to_triggered, atomicv_band_to_triggered, atomicv_bxor_to_triggered, atomicv_write_to_triggered
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        ctx: &mut TriggeredContext
    ),
        atomicv_impl(ioc, desc, Some(dest_addr), mem_addr, mapped_key, Some(ctx.inner_mut())), AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomicv_lor_to_triggered, atomicv_land_to_triggered, atomicv_lxor_to_triggered
    );

    #[inline]
    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomicmsg_to<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgAtomic<T>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error> {
        self.atomicmsg_impl(Either::Left(msg), options)
    }

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomic_inject_to<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.inject_atomic_impl(buf, Some(dest_addr), mem_addr, mapped_key, op)
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        inject_atomic_impl(buf, Some(dest_addr), mem_addr, mapped_key), AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomic_inject_min_to, atomic_inject_max_to, atomic_inject_sum_to, atomic_inject_prod_to, atomic_inject_bor_to, atomic_inject_band_to, atomic_inject_bxor_to, atomic_inject_write_to
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
        inject_atomic_impl(buf, Some(dest_addr), mem_addr, mapped_key), AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomic_inject_lor_to, atomic_inject_land_to, atomic_inject_lxor_to
    );
}

impl<EP: AtomicWriteEpImpl + ConnectedEp> ConnectedAtomicWriteEp for EP {
    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomic<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomic_impl(buf, desc, None, mem_addr, mapped_key, None, op)
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        atomic_impl(buf, desc, None, mem_addr, mapped_key, None), AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomic_min, atomic_max, atomic_sum, atomic_prod, atomic_bor, atomic_band, atomic_bxor, atomic_write
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
        atomic_impl(buf, desc, None, mem_addr, mapped_key, None), AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomic_lor, atomic_land, atomic_lxor
    );

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        atomic_impl(buf, desc, None, mem_addr, mapped_key, Some(context.inner_mut())), AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomic_min_with_context, atomic_max_with_context, atomic_sum_with_context, atomic_prod_with_context, atomic_bor_with_context, atomic_band_with_context, atomic_bxor_with_context, atomic_write_with_context
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomic_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        ctx: &mut Context,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomic_impl(
            buf,
            desc,
            None,
            mem_addr,
            mapped_key,
            Some(ctx.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        atomic_impl(buf, desc, None, mem_addr, mapped_key, Some(context.inner_mut())), AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomic_lor_with_context, atomic_land_with_context, atomic_lxor_with_context
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomic_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        ctx: &mut TriggeredContext,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomic_impl(
            buf,
            desc,
            None,
            mem_addr,
            mapped_key,
            Some(ctx.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        atomic_impl(
            buf,
            desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut())
        ),
        AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomic_min_triggered, atomic_max_triggered, atomic_sum_triggered, atomic_prod_triggered, atomic_bor_triggered, atomic_band_triggered, atomic_bxor_triggered, atomic_write_triggered
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        atomic_impl(
            buf,
            desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut())
        ),
        AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomic_lor_triggered, atomic_land_triggered, atomic_lxor_triggered
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomicv<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomicv_impl(ioc, desc, None, mem_addr, mapped_key, None, op)
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        atomicv_impl(ioc, desc, None, mem_addr, mapped_key, None),
        AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomicv_min, atomicv_max, atomicv_sum, atomicv_prod, atomicv_bor, atomicv_band, atomicv_bxor, atomicv_write
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
        atomicv_impl(ioc, desc, None, mem_addr, mapped_key, None),
        AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomicv_lor, atomicv_land, atomicv_lxor
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomicv_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomicv_impl(
            ioc,
            desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        atomicv_impl(ioc, desc, None, mem_addr, mapped_key, Some(context.inner_mut())),
        AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomicv_min_with_context, atomicv_max_with_context, atomicv_sum_with_context, atomicv_prod_with_context, atomicv_bor_with_context, atomicv_band_with_context, atomicv_bxor_with_context, atomicv_write_with_context
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        atomicv_impl(ioc, desc, None, mem_addr, mapped_key, Some(context.inner_mut())),
        AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomicv_lor_with_context, atomicv_land_with_context, atomicv_lxor_with_context
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomicv_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.atomicv_impl(
            ioc,
            desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        atomicv_impl(ioc, desc, None, mem_addr, mapped_key, Some(context.inner_mut())),
        AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomicv_min_triggered, atomicv_max_triggered, atomicv_sum_triggered, atomicv_prod_triggered, atomicv_bor_triggered, atomicv_band_triggered, atomicv_bxor_triggered, atomicv_write_triggered
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        atomicv_impl(ioc, desc, None, mem_addr, mapped_key, Some(context.inner_mut())),
        AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomicv_lor_triggered, atomicv_land_triggered, atomicv_lxor_triggered
    );

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomicmsg<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgAtomicConnected<T>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error> {
        self.atomicmsg_impl(Either::Right(msg), options)
    }

    /// # Safety
    /// The write operation requires a supported datatype/count, valid remote address/key/range and matching
    /// descriptors. Retain readable operand storage, registrations and address mapping through local completion;
    /// inject releases operand storage after copying, not necessarily after remote completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomic_inject<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: AtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.inject_atomic_impl(buf, None, mem_addr, mapped_key, op)
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        inject_atomic_impl(buf, None, mem_addr, mapped_key),
        AtomicOp::Min, AtomicOp::Max, AtomicOp::Sum, AtomicOp::Prod, AtomicOp::Bor, AtomicOp::Band, AtomicOp::Bxor, AtomicOp::AtomicWrite,,
        atomic_inject_min, atomic_inject_max, atomic_inject_sum, atomic_inject_prod, atomic_inject_bor, atomic_inject_band, atomic_inject_bxor, atomic_inject_write
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
        inject_atomic_impl(buf, None, mem_addr, mapped_key),
        AtomicOp::Lor, AtomicOp::Land, AtomicOp::Lxor,,
        atomic_inject_lor, atomic_inject_land, atomic_inject_lxor
    );
}

impl<EP: ConnectedAtomicWriteEp> ConnectedAtomicWriteRemoteMemAddrSliceEp for EP {}

// impl<E: AtomicCap+ WriteMod, EQ: ?Sized + ReadEq, CQ: ?Sized + ReadCq> EndpointBase<E> {
impl<EP: AtomicCap + WriteMod, EQ: ?Sized + ReadEq, CQ: ?Sized + ReadCq> AtomicWriteEpImpl
    for EndpointImplBase<EP, EQ, CQ>
{
}

impl<I: AtomicCap + WriteMod, STATE: EpState, CQ: ?Sized + ReadCq> AtomicWriteEpImpl
    for TxContextImplBase<I, STATE, CQ>
{
}

impl<I: AtomicCap + WriteMod, STATE: EpState, CQ: ?Sized + ReadCq> AtomicWriteEpImpl
    for TxContextBase<I, STATE, CQ>
{
}

impl<E: AtomicWriteEpImpl> AtomicWriteEpImpl for EndpointBase<E, Connected> {}
impl<E: AtomicWriteEpImpl> AtomicWriteEpImpl for EndpointBase<E, Connectionless> {}

// Internal posting invariant: these crate-private traits are not reexported, and all calls are made by this
// module's unsafe public/generated operation APIs. Those APIs require the type/count/registration agreement and
// buffer/context lifetime through completion. Helpers only post; they do not establish ownership themselves.
pub(crate) trait AtomicFetchEpImpl: AsTypedFid<EpRawFid> + AtomicValidEp {
    #[allow(clippy::too_many_arguments)]
    fn fetch_atomic_impl<T: AsFiOrBoolType, RT: AsFiOrBoolType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: Option<*mut std::ffi::c_void>,
        op: crate::enums::FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        let (raw_addr, ctx) = extract_raw_addr_and_ctx(dest_addr, context);
        // SAFETY: the closed set of unsafe posting entry points establishes the module invariant above;
        // this call preserves their pointers/counts/descriptors and provider metadata without extending lifetimes.
        let err = unsafe {
            libfabric_sys::inlined_fi_fetch_atomic(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                buf.as_ptr().cast(),
                buf.len(),
                desc.map_or(std::ptr::null_mut(), |d| d.as_raw()),
                res.as_mut_ptr().cast(),
                res_desc.map_or(std::ptr::null_mut(), |d| d.as_raw()),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                T::as_fi_or_bool_datatype(),
                op.as_raw(),
                ctx,
            )
        };
        check_error(err)
    }

    #[allow(clippy::too_many_arguments)]
    fn fetch_atomicv_impl<T: AsFiOrBoolType, RT: AsFiOrBoolType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: Option<*mut std::ffi::c_void>,
        op: crate::enums::FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        let (raw_addr, ctx) = extract_raw_addr_and_ctx(dest_addr, context);
        // SAFETY: the closed set of unsafe posting entry points establishes the module invariant above;
        // this call preserves their pointers/counts/descriptors and provider metadata without extending lifetimes.
        let err = unsafe {
            libfabric_sys::inlined_fi_fetch_atomicv(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                ioc.as_ptr().cast(),
                desc.map_or(std::ptr::null_mut(), |d| std::mem::transmute(d.as_ptr())),
                ioc.len(),
                resultv.as_mut_ptr().cast(),
                res_desc.map_or(std::ptr::null_mut(), |d| std::mem::transmute(d.as_ptr())),
                resultv.len(),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                T::as_fi_or_bool_datatype(),
                op.as_raw(),
                ctx,
            )
        };
        check_error(err)
    }

    fn fetch_atomicmsg_impl<T: AsFiType>(
        &self,
        msg: Either<&crate::msg::MsgFetchAtomic<T>, &crate::msg::MsgFetchAtomicConnected<T>>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicFetchMsgOptions,
    ) -> Result<(), crate::error::Error> {
        let c_atomic_msg = match msg {
            Either::Left(msg) => msg.inner(),
            Either::Right(msg) => msg.inner(),
        };

        // SAFETY: the closed set of unsafe posting entry points establishes the module invariant above;
        // this call preserves their pointers/counts/descriptors and provider metadata without extending lifetimes.
        let err = unsafe {
            libfabric_sys::inlined_fi_fetch_atomicmsg(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                c_atomic_msg,
                resultv.as_mut_ptr().cast(),
                res_desc.map_or(std::ptr::null_mut(), |d| std::mem::transmute(d.as_ptr())),
                resultv.len(),
                options.as_raw(),
            )
        };
        check_error(err)
    }
}

pub trait AtomicFetchEp {
    unsafe fn fetch_atomic_from<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    fetch_atomic_min_from, fetch_atomic_max_from, fetch_atomic_sum_from, fetch_atomic_prod_from, fetch_atomic_bor_from, fetch_atomic_band_from, fetch_atomic_bxor_from, fetch_atomic_write_from, fetch_atomic_read_from
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
    fetch_atomic_lor_from, fetch_atomic_land_from, fetch_atomic_lxor_from
    );

    unsafe fn fetch_atomic_from_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    fetch_atomic_min_from_with_context, fetch_atomic_max_from_with_context, fetch_atomic_sum_from_with_context, fetch_atomic_prod_from_with_context, fetch_atomic_bor_from_with_context, fetch_atomic_band_from_with_context, fetch_atomic_bxor_from_with_context, fetch_atomic_write_from_with_context, fetch_atomic_read_from_with_context
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    fetch_atomic_lor_from_with_context, fetch_atomic_land_from_with_context, fetch_atomic_lxor_from_with_context
    );

    unsafe fn fetch_atomic_from_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    fetch_atomic_min_from_triggered, fetch_atomic_max_from_triggered, fetch_atomic_sum_from_triggered, fetch_atomic_prod_from_triggered, fetch_atomic_bor_from_triggered, fetch_atomic_band_from_triggered, fetch_atomic_bxor_from_triggered, fetch_atomic_write_from_triggered, fetch_atomic_read_from_triggered
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    fetch_atomic_lor_from_triggered, fetch_atomic_land_from_triggered, fetch_atomic_lxor_from_triggered
    );

    unsafe fn fetch_atomicv_from<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    fetch_atomicv_min_from, fetch_atomicv_max_from, fetch_atomicv_sum_from, fetch_atomicv_prod_from, fetch_atomicv_bor_from, fetch_atomicv_band_from, fetch_atomicv_bxor_from, fetch_atomicv_write_from, fetch_atomicv_read_from
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
    fetch_atomicv_lor_from, fetch_atomicv_land_from, fetch_atomicv_lxor_from
    );

    unsafe fn fetch_atomicv_from_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    fetch_atomicv_min_from_with_context, fetch_atomicv_max_from_with_context, fetch_atomicv_sum_from_with_context, fetch_atomicv_prod_from_with_context, fetch_atomicv_bor_from_with_context, fetch_atomicv_band_from_with_context, fetch_atomicv_bxor_from_with_context, fetch_atomicv_write_from_with_context, fetch_atomicv_read_from_with_context
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    fetch_atomicv_lor_from_with_context, fetch_atomicv_land_from_with_context, fetch_atomicv_lxor_from_with_context
    );

    unsafe fn fetch_atomicv_from_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    fetch_atomicv_min_from_triggered, fetch_atomicv_max_from_triggered, fetch_atomicv_sum_from_triggered, fetch_atomicv_prod_from_triggered, fetch_atomicv_bor_from_triggered, fetch_atomicv_band_from_triggered, fetch_atomicv_bxor_from_triggered, fetch_atomicv_write_from_triggered, fetch_atomicv_read_from_triggered
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    fetch_atomicv_lor_from_triggered, fetch_atomicv_land_from_triggered, fetch_atomicv_lxor_from_triggered
    );

    unsafe fn fetch_atomicmsg_from<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgFetchAtomic<T>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicFetchMsgOptions,
    ) -> Result<(), crate::error::Error>;
}

pub trait ConnectedAtomicFetchEp {
    unsafe fn fetch_atomic<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    fetch_atomic_min, fetch_atomic_max, fetch_atomic_sum, fetch_atomic_prod, fetch_atomic_bor, fetch_atomic_band, fetch_atomic_bxor, fetch_atomic_write, fetch_atomic_read
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
    fetch_atomic_lor, fetch_atomic_land, fetch_atomic_lxor
    );

    unsafe fn fetch_atomic_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    fetch_atomic_min_with_context, fetch_atomic_max_with_context, fetch_atomic_sum_with_context, fetch_atomic_prod_with_context, fetch_atomic_bor_with_context, fetch_atomic_band_with_context, fetch_atomic_bxor_with_context, fetch_atomic_write_with_context, fetch_atomic_read_with_context
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    fetch_atomic_lor_with_context, fetch_atomic_land_with_context, fetch_atomic_lxor_with_context
    );

    unsafe fn fetch_atomic_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    fetch_atomic_min_triggered, fetch_atomic_max_triggered, fetch_atomic_sum_triggered, fetch_atomic_prod_triggered, fetch_atomic_bor_triggered, fetch_atomic_band_triggered, fetch_atomic_bxor_triggered, fetch_atomic_write_triggered, fetch_atomic_read_triggered
    );

    gen_atomic_op_decl!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    fetch_atomic_lor_triggered, fetch_atomic_land_triggered, fetch_atomic_lxor_triggered
    );

    unsafe fn fetch_atomicv<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    fetch_atomicv_min, fetch_atomicv_max, fetch_atomicv_sum, fetch_atomicv_prod, fetch_atomicv_bor, fetch_atomicv_band, fetch_atomicv_bxor, fetch_atomicv_write, fetch_atomicv_read
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
    fetch_atomicv_lor, fetch_atomicv_land, fetch_atomicv_lxor
    );

    unsafe fn fetch_atomicv_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    fetch_atomicv_min_with_context, fetch_atomicv_max_with_context, fetch_atomicv_sum_with_context, fetch_atomicv_prod_with_context, fetch_atomicv_bor_with_context, fetch_atomicv_band_with_context, fetch_atomicv_bxor_with_context, fetch_atomicv_write_with_context, fetch_atomicv_read_with_context
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    fetch_atomicv_lor_with_context, fetch_atomicv_land_with_context, fetch_atomicv_lxor_with_context
    );

    unsafe fn fetch_atomicv_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error>;

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    fetch_atomicv_min_triggered, fetch_atomicv_max_triggered, fetch_atomicv_sum_triggered, fetch_atomicv_prod_triggered, fetch_atomicv_bor_triggered, fetch_atomicv_band_triggered, fetch_atomicv_bxor_triggered, fetch_atomicv_write_triggered, fetch_atomicv_read_triggered
    );

    gen_atomic_op_decl!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    fetch_atomicv_lor_triggered, fetch_atomicv_land_triggered, fetch_atomicv_lxor_triggered
    );

    unsafe fn fetch_atomicmsg<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgFetchAtomicConnected<T>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicFetchMsgOptions,
    ) -> Result<(), crate::error::Error>;
}

// Implementations for the new per-op trait methods
impl<EP: AtomicFetchEpImpl + ConnlessEp> AtomicFetchEp for EP {
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_from<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomic_impl(
            buf,
            desc,
            res,
            res_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            None,
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, Some(dest_addr), mem_addr, mapped_key, None), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomic_min_from, fetch_atomic_max_from, fetch_atomic_sum_from, fetch_atomic_prod_from, fetch_atomic_bor_from, fetch_atomic_band_from, fetch_atomic_bxor_from, fetch_atomic_write_from, fetch_atomic_read_from
    );
    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, Some(dest_addr), mem_addr, mapped_key, None), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Lxor, crate::enums::FetchAtomicOp::Land,,
        fetch_atomic_lor_from, fetch_atomic_land_from, fetch_atomic_lxor_from
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_from_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomic_impl(
            buf,
            desc,
            res,
            res_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomic_min_from_with_context, fetch_atomic_max_from_with_context, fetch_atomic_sum_from_with_context, fetch_atomic_prod_from_with_context, fetch_atomic_bor_from_with_context, fetch_atomic_band_from_with_context, fetch_atomic_bxor_from_with_context, fetch_atomic_write_from_with_context, fetch_atomic_read_from_with_context
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Lxor, crate::enums::FetchAtomicOp::Land,,
        fetch_atomic_lor_from_with_context, fetch_atomic_land_from_with_context, fetch_atomic_lxor_from_with_context
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_from_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomic_impl(
            buf,
            desc,
            res,
            res_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomic_min_from_triggered, fetch_atomic_max_from_triggered, fetch_atomic_sum_from_triggered, fetch_atomic_prod_from_triggered, fetch_atomic_bor_from_triggered, fetch_atomic_band_from_triggered, fetch_atomic_bxor_from_triggered, fetch_atomic_write_from_triggered, fetch_atomic_read_from_triggered
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Land, crate::enums::FetchAtomicOp::Lxor,,
        fetch_atomic_lor_from_triggered, fetch_atomic_land_from_triggered, fetch_atomic_lxor_from_triggered
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomicv_from<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomicv_impl(
            ioc,
            desc,
            resultv,
            res_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            None,
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, Some(dest_addr), mem_addr, mapped_key, None), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomicv_min_from, fetch_atomicv_max_from, fetch_atomicv_sum_from, fetch_atomicv_prod_from, fetch_atomicv_bor_from, fetch_atomicv_band_from, fetch_atomicv_bxor_from, fetch_atomicv_write_from, fetch_atomicv_read_from
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, Some(dest_addr), mem_addr, mapped_key, None), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Land, crate::enums::FetchAtomicOp::Lxor,,
        fetch_atomicv_lor_from, fetch_atomicv_land_from, fetch_atomicv_lxor_from
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomicv_from_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomicv_impl(
            ioc,
            desc,
            resultv,
            res_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomicv_min_from_with_context, fetch_atomicv_max_from_with_context, fetch_atomicv_sum_from_with_context, fetch_atomicv_prod_from_with_context, fetch_atomicv_bor_from_with_context, fetch_atomicv_band_from_with_context, fetch_atomicv_bxor_from_with_context, fetch_atomicv_write_from_with_context, fetch_atomicv_read_from_with_context
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Land, crate::enums::FetchAtomicOp::Lxor,,
        fetch_atomicv_lor_from_with_context, fetch_atomicv_land_from_with_context, fetch_atomicv_lxor_from_with_context
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomicv_from_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomicv_impl(
            ioc,
            desc,
            resultv,
            res_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomicv_min_from_triggered, fetch_atomicv_max_from_triggered, fetch_atomicv_sum_from_triggered, fetch_atomicv_prod_from_triggered, fetch_atomicv_bor_from_triggered, fetch_atomicv_band_from_triggered, fetch_atomicv_bxor_from_triggered, fetch_atomicv_write_from_triggered, fetch_atomicv_read_from_triggered
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, Some(dest_addr), mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Land, crate::enums::FetchAtomicOp::Lxor,,
        fetch_atomicv_lor_from_triggered, fetch_atomicv_land_from_triggered, fetch_atomicv_lxor_from_triggered
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomicmsg_from<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgFetchAtomic<T>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicFetchMsgOptions,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomicmsg_impl(Either::Left(msg), resultv, res_desc, options)
    }
}

impl<EP: AtomicFetchEpImpl + ConnectedEp> ConnectedAtomicFetchEp for EP {
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomic_impl(
            buf, desc, res, res_desc, None, mem_addr, mapped_key, None, op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, None, mem_addr, mapped_key, None), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomic_min, fetch_atomic_max, fetch_atomic_sum, fetch_atomic_prod, fetch_atomic_bor, fetch_atomic_band, fetch_atomic_bxor, fetch_atomic_write, fetch_atomic_read
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, None, mem_addr, mapped_key, None), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Land, crate::enums::FetchAtomicOp::Lxor,,
        fetch_atomic_lor, fetch_atomic_land, fetch_atomic_lxor
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomic_impl(
            buf,
            desc,
            res,
            res_desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, None, mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomic_min_with_context, fetch_atomic_max_with_context, fetch_atomic_sum_with_context, fetch_atomic_prod_with_context, fetch_atomic_bor_with_context, fetch_atomic_band_with_context, fetch_atomic_bxor_with_context, fetch_atomic_write_with_context, fetch_atomic_read_with_context
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, None, mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Land, crate::enums::FetchAtomicOp::Lxor,,
        fetch_atomic_lor_with_context, fetch_atomic_land_with_context, fetch_atomic_lxor_with_context
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomic_impl(
            buf,
            desc,
            res,
            res_desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, None, mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomic_min_triggered, fetch_atomic_max_triggered, fetch_atomic_sum_triggered, fetch_atomic_prod_triggered, fetch_atomic_bor_triggered, fetch_atomic_band_triggered, fetch_atomic_bxor_triggered, fetch_atomic_write_triggered, fetch_atomic_read_triggered
    );

    gen_atomic_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        fetch_atomic_impl(buf, desc, res, res_desc, None, mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Land, crate::enums::FetchAtomicOp::Lxor,,
        fetch_atomic_lor_triggered, fetch_atomic_land_triggered, fetch_atomic_lxor_triggered
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomicv<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomicv_impl(
            ioc, desc, resultv, res_desc, None, mem_addr, mapped_key, None, op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, None, mem_addr, mapped_key, None), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomicv_min, fetch_atomicv_max, fetch_atomicv_sum, fetch_atomicv_prod, fetch_atomicv_bor, fetch_atomicv_band, fetch_atomicv_bxor, fetch_atomicv_write, fetch_atomicv_read
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, None, mem_addr, mapped_key, None), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Land, crate::enums::FetchAtomicOp::Lxor,,
        fetch_atomicv_lor, fetch_atomicv_land, fetch_atomicv_lxor
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomicv_with_context<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomicv_impl(
            ioc,
            desc,
            resultv,
            res_desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, None, mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomicv_min_with_context, fetch_atomicv_max_with_context, fetch_atomicv_sum_with_context, fetch_atomicv_prod_with_context, fetch_atomicv_bor_with_context, fetch_atomicv_band_with_context, fetch_atomicv_bxor_with_context, fetch_atomicv_write_with_context, fetch_atomicv_read_with_context
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, None, mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Land, crate::enums::FetchAtomicOp::Lxor,,
        fetch_atomicv_lor_with_context, fetch_atomicv_land_with_context, fetch_atomicv_lxor_with_context
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomicv_triggered<T: AsFiType, RT: AsFiType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
        op: FetchAtomicOp,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomicv_impl(
            ioc,
            desc,
            resultv,
            res_desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut()),
            op,
        )
    }

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, None, mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Min, crate::enums::FetchAtomicOp::Max, crate::enums::FetchAtomicOp::Sum, crate::enums::FetchAtomicOp::Prod, crate::enums::FetchAtomicOp::Bor, crate::enums::FetchAtomicOp::Band, crate::enums::FetchAtomicOp::Bxor, crate::enums::FetchAtomicOp::AtomicWrite, crate::enums::FetchAtomicOp::AtomicRead,,
        fetch_atomicv_min_triggered, fetch_atomicv_max_triggered, fetch_atomicv_sum_triggered, fetch_atomicv_prod_triggered, fetch_atomicv_bor_triggered, fetch_atomicv_band_triggered, fetch_atomicv_bxor_triggered, fetch_atomicv_write_triggered, fetch_atomicv_read_triggered
    );

    gen_atomic_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<bool>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        fetch_atomicv_impl(ioc, desc, resultv, res_desc, None, mem_addr, mapped_key, Some(context.inner_mut())), crate::enums::FetchAtomicOp::Lor, crate::enums::FetchAtomicOp::Land, crate::enums::FetchAtomicOp::Lxor,,
        fetch_atomicv_lor_triggered, fetch_atomicv_land_triggered, fetch_atomicv_lxor_triggered
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomicmsg<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgFetchAtomicConnected<T>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicFetchMsgOptions,
    ) -> Result<(), crate::error::Error> {
        self.fetch_atomicmsg_impl(Either::Right(msg), resultv, res_desc, options)
    }
}

pub trait AtomicFetchEpMrSlice: AtomicFetchEp {
    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_min_mr_slice_from<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_min_from(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_max_mr_slice_from<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_max_from(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_sum_mr_slice_from<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_sum_from(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_prod_mr_slice_from<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_prod_from(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_bor_mr_slice_from<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bor_from(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_band_mr_slice_from<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_band_from(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_bxor_mr_slice_from<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bxor_from(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_write_mr_slice_from<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_write_from(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_read_mr_slice_from<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_read_from(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_min_mr_slice_from_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_min_from_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_max_mr_slice_from_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_max_from_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_sum_mr_slice_from_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_sum_from_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_prod_mr_slice_from_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_prod_from_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_bor_mr_slice_from_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bor_from_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_band_mr_slice_from_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_band_from_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_bxor_mr_slice_from_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bxor_from_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_write_mr_slice_from_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_write_from_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_read_mr_slice_from_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_read_from_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_min_mr_slice_from_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_min_from_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_max_mr_slice_from_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_max_from_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_sum_mr_slice_from_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_sum_from_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_prod_mr_slice_from_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_prod_from_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_bor_mr_slice_from_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bor_from_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_band_mr_slice_from_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_band_from_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_bxor_mr_slice_from_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bxor_from_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_write_mr_slice_from_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_write_from_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_read_mr_slice_from_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_read_from_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }
}

impl<EP: AtomicFetchEp> AtomicFetchEpMrSlice for EP {}

pub trait ConnectedAtomicFetchEpMrSlice: ConnectedAtomicFetchEp {
    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_min<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_min(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_max<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_max(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_sum<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_sum(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_prod<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_prod(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_bor<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bor(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_band<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_band(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_bxor<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bxor(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_write<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_write(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_read<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_read(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_min_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_min_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_max_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_max_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_sum_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_sum_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_prod_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_prod_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_bor_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bor_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_band_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_band_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_bxor_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bxor_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_write_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_write_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_read_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_read_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_min_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_min_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_max_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_max_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_sum_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_sum_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_prod_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_prod_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_bor_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bor_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_band_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_band_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_bxor_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_bxor_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_write_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_write_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomic_mr_read_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        res_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let result_desc = res_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.fetch_atomic_read_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                res_slice.as_mut_slice(),
                Some(result_desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }
}

impl<EP: ConnectedAtomicFetchEp> ConnectedAtomicFetchEpMrSlice for EP {}

pub trait AtomicFetchRemoteMemAddrSliceEp: AtomicFetchEp {
    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<T>
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key()
        ),
        fetch_atomic_min_from, fetch_atomic_max_from, fetch_atomic_sum_from, fetch_atomic_prod_from, fetch_atomic_bor_from, fetch_atomic_band_from, fetch_atomic_bxor_from, fetch_atomic_write_from, fetch_atomic_read_from,,
        fetch_atomic_min_mr_slice_from, fetch_atomic_max_mr_slice_from, fetch_atomic_sum_mr_slice_from, fetch_atomic_prod_mr_slice_from, fetch_atomic_bor_mr_slice_from, fetch_atomic_band_mr_slice_from, fetch_atomic_bxor_mr_slice_from, fetch_atomic_write_mr_slice_from, fetch_atomic_read_mr_slice_from
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<bool>
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key()
        ),
        fetch_atomic_lor_from, fetch_atomic_land_from, fetch_atomic_lxor_from,,
        fetch_atomic_lor_mr_slice_from, fetch_atomic_land_mr_slice_from, fetch_atomic_lxor_mr_slice_from
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<T>,
        context: &mut Context
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomic_min_from_with_context, fetch_atomic_max_from_with_context, fetch_atomic_sum_from_with_context, fetch_atomic_prod_from_with_context, fetch_atomic_bor_from_with_context, fetch_atomic_band_from_with_context, fetch_atomic_bxor_from_with_context, fetch_atomic_write_from_with_context, fetch_atomic_read_from_with_context,,
        fetch_atomic_min_mr_slice_from_with_context, fetch_atomic_max_mr_slice_from_with_context, fetch_atomic_sum_mr_slice_from_with_context, fetch_atomic_prod_mr_slice_from_with_contextd, fetch_atomic_bor_mr_slice_from_with_context, fetch_atomic_band_mr_slice_from_with_context, fetch_atomic_bxor_mr_slice_from_with_context, fetch_atomic_write_mr_slice_from_with_context, fetch_atomic_read_mr_slice_from_with_context
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<bool>,
        context: &mut Context
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key(),
            context

        ),
        fetch_atomic_lor_from_with_context, fetch_atomic_land_from_with_context, fetch_atomic_lxor_from_with_context,,
        fetch_atomic_lor_mr_slice_from_with_context, fetch_atomic_land_mr_slice_from_with_context, fetch_atomic_lxor_mr_slice_from_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<T>,
        context: &mut TriggeredContext
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomic_min_from_triggered, fetch_atomic_max_from_triggered, fetch_atomic_sum_from_triggered, fetch_atomic_prod_from_triggered, fetch_atomic_bor_from_triggered, fetch_atomic_band_from_triggered, fetch_atomic_bxor_from_triggered, fetch_atomic_write_from_triggered, fetch_atomic_read_from_triggered,,
        fetch_atomic_min_mr_slice_from_triggered, fetch_atomic_max_mr_slice_from_triggered, fetch_atomic_sum_mr_slice_from_triggered, fetch_atomic_prod_mr_slice_from_triggered, fetch_atomic_bor_mr_slice_from_triggered, fetch_atomic_band_mr_slice_from_triggered, fetch_atomic_bxor_mr_slice_from_triggered, fetch_atomic_write_mr_slice_from_triggered, fetch_atomic_read_mr_slice_from_triggered
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<bool>,
        context: &mut TriggeredContext
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomic_lor_from_triggered, fetch_atomic_land_from_triggered, fetch_atomic_lxor_from_triggered,,
        fetch_atomic_lor_mr_slice_from_triggered, fetch_atomic_land_mr_slice_from_triggered, fetch_atomic_lxor_mr_slice_from_triggered
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<T>,
        context: &mut TriggeredContext
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomicv_min_from_triggered, fetch_atomicv_max_from_triggered, fetch_atomicv_sum_from_triggered, fetch_atomicv_prod_from_triggered, fetch_atomicv_bor_from_triggered, fetch_atomicv_band_from_triggered, fetch_atomicv_bxor_from_triggered, fetch_atomicv_write_from_triggered, fetch_atomicv_read_from_triggered,,
        fetch_atomicv_min_mr_slice_from_triggered, fetch_atomicv_max_mr_slice_from_triggered, fetch_atomicv_sum_mr_slice_from_triggered, fetch_atomicv_prod_mr_slice_from_triggered, fetch_atomicv_bor_mr_slice_from_triggered, fetch_atomicv_band_mr_slice_from_triggered, fetch_atomicv_bxor_mr_slice_from_triggered, fetch_atomicv_write_mr_slice_from_triggered, fetch_atomicv_read_mr_slice_from_triggered
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<bool>,
        context: &mut TriggeredContext
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomicv_lor_from_triggered, fetch_atomicv_land_from_triggered, fetch_atomicv_lxor_from_triggered,,
        fetch_atomicv_lor_mr_slice_from_triggered, fetch_atomicv_land_mr_slice_from_triggered, fetch_atomicv_lxor_mr_slice_from_triggered
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<T>
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key()
        ),
        fetch_atomicv_min_from, fetch_atomicv_max_from, fetch_atomicv_sum_from, fetch_atomicv_prod_from, fetch_atomicv_bor_from, fetch_atomicv_band_from, fetch_atomicv_bxor_from, fetch_atomicv_write_from, fetch_atomicv_read_from,,
        fetch_atomicv_min_mr_slice_from, fetch_atomicv_max_mr_slice_from, fetch_atomicv_sum_mr_slice_from, fetch_atomicv_prod_mr_slice_from, fetch_atomicv_bor_mr_slice_from, fetch_atomicv_band_mr_slice_from, fetch_atomicv_bxor_mr_slice_from, fetch_atomicv_write_mr_slice_from, fetch_atomicv_read_mr_slice_from
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<bool>
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key()
        ),
        fetch_atomicv_lor_from, fetch_atomicv_land_from, fetch_atomicv_lxor_from,,
        fetch_atomicv_lor_mr_slice_from, fetch_atomicv_land_mr_slice_from, fetch_atomicv_lxor_mr_slice_from
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<T>,
        context: &mut Context
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomicv_min_from_with_context, fetch_atomicv_max_from_with_context, fetch_atomicv_sum_from_with_context, fetch_atomicv_prod_from_with_context, fetch_atomicv_bor_from_with_context, fetch_atomicv_band_from_with_context, fetch_atomicv_bxor_from_with_context, fetch_atomicv_write_from_with_context, fetch_atomicv_read_from_with_context,,
        fetch_atomicv_min_mr_slice_from_with_context, fetch_atomicv_max_mr_slice_from_with_context, fetch_atomicv_sum_mr_slice_from_with_context, fetch_atomicv_prod_mr_slice_from_with_context, fetch_atomicv_bor_mr_slice_from_with_context, fetch_atomicv_band_mr_slice_from_with_context, fetch_atomicv_bxor_mr_slice_from_with_context, fetch_atomicv_write_mr_slice_from_with_context, fetch_atomicv_read_mr_slice_from_with_context
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        src_slice: &RemoteMemAddrSlice<bool>,
        context: &mut Context
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            dest_addr,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomicv_lor_from_with_context, fetch_atomicv_land_from_with_context, fetch_atomicv_lxor_from_with_context,,
        fetch_atomicv_lor_mr_slice_from_with_context, fetch_atomicv_land_mr_slice_from_with_context, fetch_atomicv_lxor_mr_slice_from_with_context
    );

    // #[allow(clippy::too_many_arguments)]
    // unsafe fn fetch_atomicv_slice_from_with_context<T: AsFiType>(
    //     &self,
    //     ioc: &[crate::iovec::Ioc<T>],
    //     desc: Option<&[MemoryRegionDesc<'_>]>,
    //     resultv: &mut [crate::iovec::IocMut<T>],
    //     res_desc: Option<&[MemoryRegionDesc<'_>]>,
    //     dest_addr: &crate::MappedAddress,
    //     src_slice: &RemoteMemAddrSlice<T>,
    //     op: crate::enums::FetchAtomicOp,
    //     context: &mut Context,
    // ) -> Result<(), crate::error::Error> {
    //     self.fetch_atomicv_from_with_context(
    //         ioc,
    //         desc,
    //         resultv,
    //         res_desc,
    //         dest_addr,
    //         src_slice.mem_address(),
    //         src_slice.key(),
    //         op,
    //         context,
    //     )
    // }

    // #[allow(clippy::too_many_arguments)]
    // unsafe fn fetch_atomicv_slice_from_triggered<T: AsFiType>(
    //     &self,
    //     ioc: &[crate::iovec::Ioc<T>],
    //     desc: Option<&[MemoryRegionDesc<'_>]>,
    //     resultv: &mut [crate::iovec::IocMut<T>],
    //     res_desc: Option<&[MemoryRegionDesc<'_>]>,
    //     dest_addr: &crate::MappedAddress,
    //     src_slice: &RemoteMemAddrSlice<T>,
    //     op: crate::enums::FetchAtomicOp,
    //     context: &mut TriggeredContext,
    // ) -> Result<(), crate::error::Error> {
    //     self.fetch_atomicv_from_triggered(
    //         ioc,
    //         desc,
    //         resultv,
    //         res_desc,
    //         dest_addr,
    //         src_slice.mem_address(),
    //         src_slice.key(),
    //         op,
    //         context,
    //     )
    // }

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomicmsg_slice_from<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgFetchAtomic<T>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicFetchMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // Optionally, you can check msg.slice().mem_len() == total resultv size
        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe { self.fetch_atomicmsg_from(msg, resultv, res_desc, options) }
    }
}

impl<EP: AtomicFetchEp> AtomicFetchRemoteMemAddrSliceEp for EP {}

pub trait ConnectedAtomicFetchRemoteMemAddrSliceEp: ConnectedAtomicFetchEp {
    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        src_slice: &RemoteMemAddrSlice<T>
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            src_slice.mem_address(),
            src_slice.key()
        ),
        fetch_atomic_min, fetch_atomic_max, fetch_atomic_sum, fetch_atomic_prod, fetch_atomic_bor, fetch_atomic_band, fetch_atomic_bxor, fetch_atomic_write, fetch_atomic_read,,
        fetch_atomic_min_mr_slice, fetch_atomic_max_mr_slice, fetch_atomic_sum_mr_slice, fetch_atomic_prod_mr_slice, fetch_atomic_bor_mr_slice, fetch_atomic_band_mr_slice, fetch_atomic_bxor_mr_slice, fetch_atomic_write_mr_slice, fetch_atomic_read_mr_slice
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        src_slice: &RemoteMemAddrSlice<bool>
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            src_slice.mem_address(),
            src_slice.key()
        ),
        fetch_atomic_lor, fetch_atomic_land, fetch_atomic_lxor,,
        fetch_atomic_lor_mr_slice, fetch_atomic_land_mr_slice, fetch_atomic_lxor_mr_slice
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        src_slice: &RemoteMemAddrSlice<T>,
        context: &mut Context
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomic_min_with_context, fetch_atomic_max_with_context, fetch_atomic_sum_with_context, fetch_atomic_prod_with_context, fetch_atomic_bor_with_context, fetch_atomic_band_with_context, fetch_atomic_bxor_with_context, fetch_atomic_write_with_context, fetch_atomic_read_with_context,,
        fetch_atomic_min_mr_slice_with_context, fetch_atomic_max_mr_slice_with_context, fetch_atomic_sum_mr_slice_with_context, fetch_atomic_prod_mr_slice_with_context, fetch_atomic_bor_mr_slice_with_context, fetch_atomic_band_mr_slice_with_context, fetch_atomic_bxor_mr_slice_with_context, fetch_atomic_write_mr_slice_with_context, fetch_atomic_read_mr_slice_with_context
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        src_slice: &RemoteMemAddrSlice<bool>,
        context: &mut Context
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomic_lor_with_context, fetch_atomic_land_with_context, fetch_atomic_lxor_with_context,,
        fetch_atomic_lor_mr_slice_with_context, fetch_atomic_land_mr_slice_with_context, fetch_atomic_lxor_mr_slice_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [T],
        res_desc: Option<MemoryRegionDesc<'_>>,
        src_slice: &RemoteMemAddrSlice<T>,
        context: &mut TriggeredContext
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomic_min_triggered, fetch_atomic_max_triggered, fetch_atomic_sum_triggered, fetch_atomic_prod_triggered, fetch_atomic_bor_triggered, fetch_atomic_band_triggered, fetch_atomic_bxor_triggered, fetch_atomic_write_triggered, fetch_atomic_read_triggered,,
        fetch_atomic_min_mr_slice_triggered, fetch_atomic_max_mr_slice_triggered, fetch_atomic_sum_mr_slice_triggered, fetch_atomic_prod_mr_slice_triggered, fetch_atomic_bor_mr_slice_triggered, fetch_atomic_band_mr_slice_triggered, fetch_atomic_bxor_mr_slice_triggered, fetch_atomic_write_mr_slice_triggered, fetch_atomic_read_mr_slice_triggered
    );

    gen_atomic_mr_op_def!((), (
        self,
        buf: &[bool],
        desc: Option<MemoryRegionDesc<'_>>,
        res: &mut [bool],
        res_desc: Option<MemoryRegionDesc<'_>>,
        src_slice: &RemoteMemAddrSlice<bool>,
        context: &mut TriggeredContext
    ),
        (
            buf,
            desc,
            res,
            res_desc,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomic_lor_triggered, fetch_atomic_land_triggered, fetch_atomic_lxor_triggered,,
        fetch_atomic_lor_mr_slice_triggered, fetch_atomic_land_mr_slice_triggered, fetch_atomic_lxor_mr_slice_triggered
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        src_slice: &RemoteMemAddrSlice<T>
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            src_slice.mem_address(),
            src_slice.key()
        ),
        fetch_atomicv_min, fetch_atomicv_max, fetch_atomicv_sum, fetch_atomicv_prod, fetch_atomicv_bor, fetch_atomicv_band, fetch_atomicv_bxor, fetch_atomicv_write, fetch_atomicv_read,,
        fetch_atomicv_min_mr_slice, fetch_atomicv_max_mr_slice, fetch_atomicv_sum_mr_slice, fetch_atomicv_prod_mr_slice, fetch_atomicv_bor_mr_slice, fetch_atomicv_band_mr_slice, fetch_atomicv_bxor_mr_slice, fetch_atomicv_write_mr_slice, fetch_atomicv_read_mr_slice
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        src_slice: &RemoteMemAddrSlice<bool>
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            src_slice.mem_address(),
            src_slice.key()
        ),
        fetch_atomicv_lor, fetch_atomicv_land, fetch_atomicv_lxor,,
        fetch_atomicv_lor_mr_slice, fetch_atomicv_land_mr_slice, fetch_atomicv_lxor_mr_slice
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        src_slice: &RemoteMemAddrSlice<T>,
        context: &mut Context
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomicv_min_with_context, fetch_atomicv_max_with_context, fetch_atomicv_sum_with_context, fetch_atomicv_prod_with_context, fetch_atomicv_bor_with_context, fetch_atomicv_band_with_context, fetch_atomicv_bxor_with_context, fetch_atomicv_write_with_context, fetch_atomicv_read_with_context,,
        fetch_atomicv_min_mr_slice_with_context, fetch_atomicv_max_mr_slice_with_context, fetch_atomicv_sum_mr_slice_with_context, fetch_atomicv_prod_mr_slice_with_context, fetch_atomicv_bor_mr_slice_with_context, fetch_atomicv_band_mr_slice_with_context, fetch_atomicv_bxor_mr_slice_with_context, fetch_atomicv_write_mr_slice_with_context, fetch_atomicv_read_mr_slice_with_context
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        src_slice: &RemoteMemAddrSlice<bool>,
        context: &mut Context
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomicv_lor_with_context, fetch_atomicv_land_with_context, fetch_atomicv_lxor_with_context,,
        fetch_atomicv_lor_mr_slice_with_context, fetch_atomicv_land_mr_slice_with_context, fetch_atomicv_lxor_mr_slice_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        src_slice: &RemoteMemAddrSlice<T>,
        context: &mut TriggeredContext
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomicv_min_triggered, fetch_atomicv_max_triggered, fetch_atomicv_sum_triggered, fetch_atomicv_prod_triggered, fetch_atomicv_bor_triggered, fetch_atomicv_band_triggered, fetch_atomicv_bxor_triggered, fetch_atomicv_write_triggered, fetch_atomicv_read_triggered,,
        fetch_atomicv_min_mr_slice_triggered, fetch_atomicv_max_mr_slice_triggered, fetch_atomicv_sum_mr_slice_triggered, fetch_atomicv_prod_mr_slice_triggered, fetch_atomicv_bor_mr_slice_triggered, fetch_atomicv_band_mr_slice_triggered, fetch_atomicv_bxor_mr_slice_triggered, fetch_atomicv_write_mr_slice_triggered, fetch_atomicv_read_mr_slice_triggered
    );

    gen_atomic_mr_op_def!((), (
        self,
        ioc: &[crate::iovec::Ioc<bool>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<bool>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        src_slice: &RemoteMemAddrSlice<bool>,
        context: &mut TriggeredContext
    ),
        (
            ioc,
            desc,
            resultv,
            res_desc,
            src_slice.mem_address(),
            src_slice.key(),
            context
        ),
        fetch_atomicv_lor_triggered, fetch_atomicv_land_triggered, fetch_atomicv_lxor_triggered,,
        fetch_atomicv_lor_mr_slice_triggered, fetch_atomicv_land_mr_slice_triggered, fetch_atomicv_lxor_mr_slice_triggered
    );

    /// # Safety
    /// The fetch operation requires compatible operand/result counts, datatype and provider support, valid
    /// remote address/key/range and matching local descriptors. Retain readable inputs, exclusive/disjoint results,
    /// registrations, address mapping and context until completion; byte MR slices do not validate typed extents.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomicmsg_slice<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgFetchAtomicConnected<T>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicFetchMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // Optionally, you can check msg.slice().mem_len() == total resultv size
        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe { self.fetch_atomicmsg(msg, resultv, res_desc, options) }
    }
}

impl<EP: ConnectedAtomicFetchEp> ConnectedAtomicFetchRemoteMemAddrSliceEp for EP {}

impl<EP: AtomicCap + ReadMod, EQ: ?Sized + ReadEq, CQ: ?Sized + ReadCq> AtomicFetchEpImpl
    for EndpointImplBase<EP, EQ, CQ>
{
}

impl<I: AtomicCap + ReadMod, STATE: EpState, CQ: ?Sized + ReadCq> AtomicFetchEpImpl
    for TxContextImplBase<I, STATE, CQ>
{
}

impl<I: AtomicCap + ReadMod, STATE: EpState, CQ: ?Sized + ReadCq> AtomicFetchEpImpl
    for TxContextBase<I, STATE, CQ>
{
}

impl<E: AtomicFetchEpImpl> AtomicFetchEpImpl for EndpointBase<E, Connected> {}
impl<E: AtomicFetchEpImpl> AtomicFetchEpImpl for EndpointBase<E, Connectionless> {}

pub(crate) trait AtomicCASImpl: AsTypedFid<EpRawFid> + AtomicValidEp {
    /// # Safety
    /// Provider/endpoint must support this datatype, operation and count. Local operand/compare/result extents
    /// must cover buf.len() T elements, descriptors must match their registrations, and remote key/address/type
    /// must name the corresponding writable range. Keep inputs readable, results exclusive and all registrations,
    /// mappings and context alive until completion; posting does not complete the asynchronous operation.
    #[allow(clippy::too_many_arguments)]
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_impl<T: AsFiOrBoolType, RT: AsFiOrBoolType>(
        &self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: Option<*mut std::ffi::c_void>,
        op: crate::enums::CompareAtomicOp,
    ) -> Result<(), crate::error::Error> {
        let (raw_addr, ctx) = extract_raw_addr_and_ctx(dest_addr, context);
        // SAFETY: self supplies a live endpoint handle and slice pointers/count. The unsafe caller guarantees
        // supported matching types, complete compare/result extents, descriptors/key/address and completion lifetime.
        let err = unsafe {
            libfabric_sys::inlined_fi_compare_atomic(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                buf.as_ptr().cast(),
                buf.len(),
                desc.map_or(std::ptr::null_mut(), |d| d.as_raw()),
                compare.as_ptr().cast(),
                compare_desc.map_or(std::ptr::null_mut(), |d| d.as_raw()),
                result.as_mut_ptr().cast(),
                result_desc.map_or(std::ptr::null_mut(), |d| d.as_raw()),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                T::as_fi_or_bool_datatype(),
                op.as_raw(),
                ctx,
            )
        };
        check_error(err)
    }

    /// # Safety
    /// Vector element totals and datatype must agree across operands/compare/results and fit provider limits.
    /// Every non-null descriptor array must cover its vector and match registered storage; remote key/address
    /// must identify the target range. Retain all referenced storage/registrations/mapping/context until completion,
    /// with operands readable and result ranges exclusive/disjoint from inputs and other results.
    #[allow(clippy::too_many_arguments)]
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomicv_impl<T: AsFiOrBoolType, RT: AsFiOrBoolType>(
        &self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: Option<&crate::MappedAddress>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: Option<*mut std::ffi::c_void>,
        op: crate::enums::CompareAtomicOp,
    ) -> Result<(), crate::error::Error> {
        let (raw_addr, ctx) = extract_raw_addr_and_ctx(dest_addr, context);
        // SAFETY: the caller supplies consistent vector totals and descriptor lengths, valid target metadata
        // and asynchronous access/lifetime guarantees. Raw vectors/descriptors are passed without changing counts.
        let err = unsafe {
            libfabric_sys::inlined_fi_compare_atomicv(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                ioc.as_ptr().cast(),
                desc.map_or(std::ptr::null_mut(), |d| std::mem::transmute(d.as_ptr())),
                ioc.len(),
                comparetv.as_ptr().cast(),
                compare_desc.map_or(std::ptr::null_mut(), |d| std::mem::transmute(d.as_ptr())),
                comparetv.len(),
                resultv.as_mut_ptr().cast(),
                res_desc.map_or(std::ptr::null_mut(), |d| std::mem::transmute(d.as_ptr())),
                resultv.len(),
                raw_addr,
                mem_addr.into(),
                mapped_key.key(),
                T::as_fi_or_bool_datatype(),
                op.as_raw(),
                ctx,
            )
        };
        check_error(err)
    }

    /// # Safety
    /// Message and compare/result vectors must describe matching supported datatype/operation/counts and valid
    /// remote registrations. Descriptor lengths/registrations must match each vector; result ranges must be
    /// exclusive and disjoint from input. Retain all referenced buffers, registrations, address mapping and any
    /// message context/trigger until the operation completes, honoring the selected completion flags.
    #[allow(clippy::too_many_arguments)]
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomicmsg_impl<T: AsFiType>(
        &self,
        msg: Either<&crate::msg::MsgCompareAtomic<T>, &crate::msg::MsgCompareAtomicConnected<T>>,
        comparev: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error> {
        let c_atomic_msg = match msg {
            Either::Left(msg) => msg.inner(),
            Either::Right(msg) => msg.inner(),
        };

        // SAFETY: message construction supplies its native layout; the unsafe caller guarantees matching valid
        // operand/compare/result metadata, descriptor coverage, access exclusion and asynchronous lifetimes.
        let err: isize = unsafe {
            libfabric_sys::inlined_fi_compare_atomicmsg(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                c_atomic_msg,
                comparev.as_ptr().cast(),
                compare_desc.map_or(std::ptr::null_mut(), |d| std::mem::transmute(d.as_ptr())),
                comparev.len(),
                resultv.as_mut_ptr().cast(),
                res_desc.map_or(std::ptr::null_mut(), |d| std::mem::transmute(d.as_ptr())),
                resultv.len(),
                options.as_raw(),
            )
        };

        check_error(err)
    }
}

#[cfg(test)]
mod compare_forwarding_macro_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    enum Op {
        Swap,
    }
    struct Probe(AtomicUsize);
    impl Probe {
        unsafe fn compare_atomic_impl<T: Copy + PartialEq>(
            &self,
            current: &mut T,
            compare: T,
            desired: T,
            op: Op,
        ) -> Result<T, crate::error::Error> {
            let old = *current;
            match op {
                Op::Swap if old == compare => *current = desired,
                _ => {}
            }
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(old)
        }
        fn safe_inner<T: Copy>(&self, value: T, _op: Op) -> Result<T, crate::error::Error> {
            Ok(value)
        }
    }
    // Real generated APIs return Result<(), Error>; this probe records old values in an explicit output.
    impl Probe {
        unsafe fn compare_atomicv_impl<T: Copy + PartialEq>(
            &self,
            current: &mut T,
            compare: T,
            desired: T,
            result: &mut T,
            op: Op,
        ) -> Result<(), crate::error::Error> {
            // SAFETY: this synchronous probe has live disjoint arguments and forwards the same operation.
            *result = unsafe { self.compare_atomic_impl(current, compare, desired, op) }?;
            Ok(())
        }
        fn safe_void(&self, flag: &mut bool, _op: Op) -> Result<(), crate::error::Error> {
            *flag = true;
            Ok(())
        }
        gen_atomic_op_def_single!(compare_probe(<T: Copy + PartialEq>),
            (self, current: &mut T, compare: T, desired: T, result: &mut T),
            compare_atomicv_impl(current, compare, desired, result), Op::Swap);
        gen_atomic_op_def_single!(safe_probe(<T: Copy>),
            (self, flag: &mut bool, unused: T), safe_void(flag), Op::Swap);
    }
    #[test]
    fn compare_specialization_preserves_success_failure_and_old_value() {
        let p = Probe(AtomicUsize::new(0));
        let mut current = 5u64;
        let mut result = 0;
        // SAFETY: synchronous live disjoint probe state/result; no provider or deferred references involved.
        unsafe { p.compare_probe(&mut current, 5, 7, &mut result) }.unwrap();
        assert_eq!((current, result), (7, 5));
        unsafe { p.compare_probe(&mut current, 5, 9, &mut result) }.unwrap();
        assert_eq!((current, result), (7, 7));
        assert_eq!(p.0.load(Ordering::Relaxed), 2);
    }
    #[test]
    fn safe_inner_macro_branch_stays_free_of_unsafe_blocks() {
        let p = Probe(AtomicUsize::new(0));
        let mut flag = false;
        // SAFETY: the public generated wrapper is unsafe, but the delegated inner call remains safe.
        unsafe { p.safe_probe(&mut flag, 0u8) }.unwrap();
        assert!(flag);
    }
}

pub trait AtomicCASEp {
    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    compare_atomic_swap_to, compare_atomic_swap_ne_to, compare_atomic_swap_le_to, compare_atomic_swap_lt_to, compare_atomic_swap_ge_to, compare_atomic_swap_gt_to, compare_atomic_mswap_to
    );

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    compare_atomic_swap_to_with_context, compare_atomic_swap_ne_to_with_context, compare_atomic_swap_le_to_with_context, compare_atomic_swap_lt_to_with_context, compare_atomic_swap_ge_to_with_context, compare_atomic_swap_gt_to_with_context, compare_atomic_mswap_to_with_context
    );

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    compare_atomic_swap_to_triggered, compare_atomic_swap_ne_to_triggered, compare_atomic_swap_le_to_triggered, compare_atomic_swap_lt_to_triggered, compare_atomic_swap_ge_to_triggered, compare_atomic_swap_gt_to_triggered, compare_atomic_mswap_to_triggered
    );

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    compare_atomicv_swap_to, compare_atomicv_swap_ne_to, compare_atomicv_swap_le_to, compare_atomicv_swap_lt_to, compare_atomicv_swap_ge_to, compare_atomicv_swap_gt_to, compare_atomicv_mswap_to
    );

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    compare_atomicv_swap_to_with_context, compare_atomicv_swap_ne_to_with_context, compare_atomicv_swap_le_to_with_context, compare_atomicv_swap_lt_to_with_context, compare_atomicv_swap_ge_to_with_context, compare_atomicv_swap_gt_to_with_context, compare_atomicv_mswap_to_with_context
    );

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    compare_atomicv_swap_to_triggered, compare_atomicv_swap_ne_to_triggered, compare_atomicv_swap_le_to_triggered, compare_atomicv_swap_lt_to_triggered, compare_atomicv_swap_ge_to_triggered, compare_atomicv_swap_gt_to_triggered, compare_atomicv_mswap_to_triggered
    );

    #[allow(clippy::too_many_arguments)]
    unsafe fn compare_atomicmsg_to<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgCompareAtomic<T>,
        comparev: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error>;
}

pub trait AtomicCASEpMrSlice: AtomicCASEp {
    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_mr_to<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_to(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ne_mr_to<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ne_to(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_le_mr_to<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_le_to(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_lt_mr_to<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_lt_to(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ge_mr_to<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ge_to(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_gt_mr_to<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_gt_to(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_mswap_mr_to<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_mswap_to(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_mr_to_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_to_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ne_mr_to_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ne_to_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_le_mr_to_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_le_to_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_lt_mr_to_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_lt_to_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ge_mr_to_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ge_to_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_gt_mr_to_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_gt_to_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_mswap_mr_to_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_mswap_to_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_mr_to_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_to_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ne_mr_to_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ne_to_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_le_mr_to_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_le_to_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_lt_mr_to_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_lt_to_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ge_mr_to_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ge_to_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_gt_mr_to_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_gt_to_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_mswap_mr_to_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_mswap_to_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                dest_addr,
                mem_addr,
                mapped_key,
                context,
            )
        }
    }
}

impl<EP: AtomicCASEp> AtomicCASEpMrSlice for EP {}

pub trait ConnectedAtomicCASEpMrSlice: ConnectedAtomicCASEp {
    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_mr<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ne_mr<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,

        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ne(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_le_mr<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_le(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_lt_mr<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_lt(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ge_mr<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ge(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_gt_mr<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_gt(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_mswap_mr<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_mswap(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_mr_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ne_mr_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ne_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_le_mr_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_le_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_lt_mr_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_lt_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ge_mr_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ge_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_gt_mr_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_gt_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_mswap_mr_with_context<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_mswap_with_context(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_mr_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ne_mr_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ne_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_le_mr_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_le_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_lt_mr_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_lt_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_ge_mr_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_ge_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_swap_gt_mr_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_swap_gt_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Triggered operations additionally retain the trigger/context and referenced storage until execution completes.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomic_mswap_mr_triggered<T: AsFiType>(
        &self,
        mr_slice: &MemoryRegionSlice,
        compare_slice: &MemoryRegionSlice,
        result_slice: &mut MemoryRegionSliceMut,
        mem_addr: RemoteMemoryAddress<T>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext,
    ) -> Result<(), crate::error::Error> {
        let desc = result_slice.desc();

        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomic_mswap_triggered(
                mr_slice.as_slice(),
                Some(mr_slice.desc()),
                compare_slice.as_slice(),
                Some(compare_slice.desc()),
                result_slice.as_mut_slice(),
                Some(desc),
                mem_addr,
                mapped_key,
                context,
            )
        }
    }
}

impl<EP: ConnectedAtomicCASEp> ConnectedAtomicCASEpMrSlice for EP {}

pub trait ConnectedAtomicCASEp {
    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    compare_atomic_swap, compare_atomic_swap_ne, compare_atomic_swap_le, compare_atomic_swap_lt, compare_atomic_swap_ge, compare_atomic_swap_gt, compare_atomic_mswap
    );

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    compare_atomic_swap_with_context, compare_atomic_swap_ne_with_context, compare_atomic_swap_le_with_context, compare_atomic_swap_lt_with_context, compare_atomic_swap_ge_with_context, compare_atomic_swap_gt_with_context, compare_atomic_mswap_with_context
    );

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    compare_atomic_swap_triggered, compare_atomic_swap_ne_triggered, compare_atomic_swap_le_triggered, compare_atomic_swap_lt_triggered, compare_atomic_swap_ge_triggered, compare_atomic_swap_gt_triggered, compare_atomic_mswap_triggered
    );

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
    compare_atomicv_swap, compare_atomicv_swap_ne, compare_atomicv_swap_le, compare_atomicv_swap_lt, compare_atomicv_swap_ge, compare_atomicv_swap_gt, compare_atomicv_mswap
    );

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
    compare_atomicv_swap_with_context, compare_atomicv_swap_ne_with_context, compare_atomicv_swap_le_with_context, compare_atomicv_swap_lt_with_context, compare_atomicv_swap_ge_with_context, compare_atomicv_swap_gt_with_context, compare_atomicv_mswap_with_context
    );

    gen_atomic_op_decl!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
    compare_atomicv_swap_triggered, compare_atomicv_swap_ne_triggered, compare_atomicv_swap_le_triggered, compare_atomicv_swap_lt_triggered, compare_atomicv_swap_ge_triggered, compare_atomicv_swap_gt_triggered, compare_atomicv_mswap_triggered
    );

    #[allow(clippy::too_many_arguments)]
    unsafe fn compare_atomicmsg<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgCompareAtomicConnected<T>,
        comparev: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error>;
}

impl<EP: AtomicCASImpl + ConnlessEp> AtomicCASEp for EP {
    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
            self,
            buf: &[T],
            desc: Option<MemoryRegionDesc<'_>>,
            compare: &[T],
            compare_desc: Option<MemoryRegionDesc<'_>>,
            result: &mut [T],
            result_desc: Option<MemoryRegionDesc<'_>>,
            dest_addr: &crate::MappedAddress,
            mem_addr: RemoteMemoryAddress<RT>,
            mapped_key: &MappedMemoryRegionKey
    ),

        compare_atomic_impl(
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            None
        ), crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomic_swap_to, compare_atomic_swap_ne_to, compare_atomic_swap_le_to, compare_atomic_swap_lt_to, compare_atomic_swap_ge_to, compare_atomic_swap_gt_to, compare_atomic_mswap_to
    );

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
            self,
            buf: &[T],
            desc: Option<MemoryRegionDesc<'_>>,
            compare: &[T],
            compare_desc: Option<MemoryRegionDesc<'_>>,
            result: &mut [T],
            result_desc: Option<MemoryRegionDesc<'_>>,
            dest_addr: &crate::MappedAddress,
            mem_addr: RemoteMemoryAddress<RT>,
            mapped_key: &MappedMemoryRegionKey,
            context: &mut Context
    ),

        compare_atomic_impl(
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(context.inner_mut())
        ), crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomic_swap_to_with_context, compare_atomic_swap_ne_to_with_context, compare_atomic_swap_le_to_with_context, compare_atomic_swap_lt_to_with_context, compare_atomic_swap_ge_to_with_context, compare_atomic_swap_gt_to_with_context, compare_atomic_mswap_to_with_context
    );

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
            self,
            buf: &[T],
            desc: Option<MemoryRegionDesc<'_>>,
            compare: &[T],
            compare_desc: Option<MemoryRegionDesc<'_>>,
            result: &mut [T],
            result_desc: Option<MemoryRegionDesc<'_>>,
            dest_addr: &crate::MappedAddress,
            mem_addr: RemoteMemoryAddress<RT>,
            mapped_key: &MappedMemoryRegionKey,
            context: &mut TriggeredContext
    ),

        compare_atomic_impl(
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(context.inner_mut())
        ), crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomic_swap_to_triggered, compare_atomic_swap_ne_to_triggered, compare_atomic_swap_le_to_triggered, compare_atomic_swap_lt_to_triggered, compare_atomic_swap_ge_to_triggered, compare_atomic_swap_gt_to_triggered, compare_atomic_mswap_to_triggered
    );

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        compare_atomicv_impl(
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            None
        ),
        crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomicv_swap_to, compare_atomicv_swap_ne_to, compare_atomicv_swap_le_to, compare_atomicv_swap_lt_to, compare_atomicv_swap_ge_to, compare_atomicv_swap_gt_to, compare_atomicv_mswap_to
    );

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        compare_atomicv_impl(
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(context.inner_mut())
        ),
        crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomicv_swap_to_with_context, compare_atomicv_swap_ne_to_with_context, compare_atomicv_swap_le_to_with_context, compare_atomicv_swap_lt_to_with_context, compare_atomicv_swap_ge_to_with_context, compare_atomicv_swap_gt_to_with_context, compare_atomicv_mswap_to_with_context
    );

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        compare_atomicv_impl(
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            Some(dest_addr),
            mem_addr,
            mapped_key,
            Some(context.inner_mut())
        ),
        crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomicv_swap_to_triggered, compare_atomicv_swap_ne_to_triggered, compare_atomicv_swap_le_to_triggered, compare_atomicv_swap_lt_to_triggered, compare_atomicv_swap_ge_to_triggered, compare_atomicv_swap_gt_to_triggered, compare_atomicv_mswap_to_triggered
    );

    #[inline]
    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomicmsg_to<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgCompareAtomic<T>,
        comparev: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomicmsg_impl(
                Either::Left(msg),
                comparev,
                compare_desc,
                resultv,
                res_desc,
                options,
            )
        }
    }
}

impl<EP: AtomicCASImpl + ConnectedEp> ConnectedAtomicCASEp for EP {
    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
            self,
            buf: &[T],
            desc: Option<MemoryRegionDesc<'_>>,
            compare: &[T],
            compare_desc: Option<MemoryRegionDesc<'_>>,
            result: &mut [T],
            result_desc: Option<MemoryRegionDesc<'_>>,

            mem_addr: RemoteMemoryAddress<RT>,
            mapped_key: &MappedMemoryRegionKey
    ),

        compare_atomic_impl(
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            None,
            mem_addr,
            mapped_key,
            None
        ), crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomic_swap, compare_atomic_swap_ne, compare_atomic_swap_le, compare_atomic_swap_lt, compare_atomic_swap_ge, compare_atomic_swap_gt, compare_atomic_mswap
    );

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
            self,
            buf: &[T],
            desc: Option<MemoryRegionDesc<'_>>,
            compare: &[T],
            compare_desc: Option<MemoryRegionDesc<'_>>,
            result: &mut [T],
            result_desc: Option<MemoryRegionDesc<'_>>,

            mem_addr: RemoteMemoryAddress<RT>,
            mapped_key: &MappedMemoryRegionKey,
            context: &mut Context
    ),

        compare_atomic_impl(
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut())
        ), crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomic_swap_with_context, compare_atomic_swap_ne_with_context, compare_atomic_swap_le_with_context, compare_atomic_swap_lt_with_context, compare_atomic_swap_ge_with_context, compare_atomic_swap_gt_with_context, compare_atomic_mswap_with_context
    );

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
            self,
            buf: &[T],
            desc: Option<MemoryRegionDesc<'_>>,
            compare: &[T],
            compare_desc: Option<MemoryRegionDesc<'_>>,
            result: &mut [T],
            result_desc: Option<MemoryRegionDesc<'_>>,

            mem_addr: RemoteMemoryAddress<RT>,
            mapped_key: &MappedMemoryRegionKey,
            context: &mut TriggeredContext
    ),

        compare_atomic_impl(
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut())
        ), crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomic_swap_triggered, compare_atomic_swap_ne_triggered, compare_atomic_swap_le_triggered, compare_atomic_swap_lt_triggered, compare_atomic_swap_ge_triggered, compare_atomic_swap_gt_triggered, compare_atomic_mswap_triggered
    );

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey
    ),
        compare_atomicv_impl(
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            None,
            mem_addr,
            mapped_key,
            None
        ),
        crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomicv_swap, compare_atomicv_swap_ne, compare_atomicv_swap_le, compare_atomicv_swap_lt, compare_atomicv_swap_ge, compare_atomicv_swap_gt, compare_atomicv_mswap
    );

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut Context
    ),
        compare_atomicv_impl(
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut())
        ),
        crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomicv_swap_with_context, compare_atomicv_swap_ne_with_context, compare_atomicv_swap_le_with_context, compare_atomicv_swap_lt_with_context, compare_atomicv_swap_ge_with_context, compare_atomicv_swap_gt_with_context, compare_atomicv_mswap_with_context
    );

    gen_atomic_op_def!((<T: AsFiType, RT: AsFiType>),
    (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        mem_addr: RemoteMemoryAddress<RT>,
        mapped_key: &MappedMemoryRegionKey,
        context: &mut TriggeredContext
    ),
        compare_atomicv_impl(
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            None,
            mem_addr,
            mapped_key,
            Some(context.inner_mut())
        ),
        crate::enums::CompareAtomicOp::Cswap, crate::enums::CompareAtomicOp::CswapNe, crate::enums::CompareAtomicOp::CswapLe, crate::enums::CompareAtomicOp::CswapLt, crate::enums::CompareAtomicOp::CswapGe, crate::enums::CompareAtomicOp::CswapGt, crate::enums::CompareAtomicOp::Mswap ,,
        compare_atomicv_swap_triggered, compare_atomicv_swap_ne_triggered, compare_atomicv_swap_le_triggered, compare_atomicv_swap_lt_triggered, compare_atomicv_swap_ge_triggered, compare_atomicv_swap_gt_triggered, compare_atomicv_mswap_triggered
    );

    #[inline]
    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomicmsg<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgCompareAtomicConnected<T>,
        comparev: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomicmsg_impl(
                Either::Right(msg),
                comparev,
                compare_desc,
                resultv,
                res_desc,
                options,
            )
        }
    }
}

pub trait AtomicCASRemoteMemAddrSliceEp: AtomicCASEp {
    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>
    ),
        (
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        compare_atomic_swap_to, compare_atomic_swap_ne_to, compare_atomic_swap_le_to, compare_atomic_swap_lt_to, compare_atomic_swap_ge_to, compare_atomic_swap_gt_to, compare_atomic_mswap_to,,
        compare_atomic_swap_mr_slice_to, compare_atomic_swap_ne_mr_slice_to, compare_atomic_swap_le_mr_slice_to, compare_atomic_swap_lt_mr_slice_to, compare_atomic_swap_ge_mr_slice_to, compare_atomic_swap_gt_mr_slice_to, compare_atomic_mswap_mr_slice_to
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut Context
    ),
        (
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        compare_atomic_swap_to_with_context, compare_atomic_swap_ne_to_with_context, compare_atomic_swap_le_to_with_context, compare_atomic_swap_lt_to_with_context, compare_atomic_swap_ge_to_with_context, compare_atomic_swap_gt_to_with_context, compare_atomic_mswap_to_with_context,,
        compare_atomic_swap_mr_slice_to_with_context, compare_atomic_swap_ne_mr_slice_to_with_context, compare_atomic_swap_le_mr_slice_to_with_context, compare_atomic_swap_lt_mr_slice_to_with_context, compare_atomic_swap_ge_mr_slice_to_with_context, compare_atomic_swap_gt_mr_slice_to_with_context, compare_atomic_mswap_mr_slice_to_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut TriggeredContext
    ),
        (
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        compare_atomic_swap_to_triggered, compare_atomic_swap_ne_to_triggered, compare_atomic_swap_le_to_triggered, compare_atomic_swap_lt_to_triggered, compare_atomic_swap_ge_to_triggered, compare_atomic_swap_gt_to_triggered, compare_atomic_mswap_to_triggered,,
        compare_atomic_swap_mr_slice_to_triggered, compare_atomic_swap_ne_mr_slice_to_triggered, compare_atomic_swap_le_mr_slice_to_triggered, compare_atomic_swap_lt_mr_slice_to_triggered, compare_atomic_swap_ge_mr_slice_to_triggered, compare_atomic_swap_gt_mr_slice_to_triggered, compare_atomic_mswap_mr_slice_to_triggered
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>
    ),
        (
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        compare_atomicv_swap_to, compare_atomicv_swap_ne_to, compare_atomicv_swap_le_to, compare_atomicv_swap_lt_to, compare_atomicv_swap_ge_to, compare_atomicv_swap_gt_to, compare_atomicv_mswap_to,,
        compare_atomicv_swap_mr_slice_to, compare_atomicv_swap_ne_mr_slice_to, compare_atomicv_swap_le_mr_slice_to, compare_atomicv_swap_lt_mr_slice_to, compare_atomicv_swap_ge_mr_slice_to, compare_atomicv_swap_gt_mr_slice_to, compare_atomicv_mswap_mr_slice_to
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut Context
    ),
        (
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        compare_atomicv_swap_to_with_context, compare_atomicv_swap_ne_to_with_context, compare_atomicv_swap_le_to_with_context, compare_atomicv_swap_lt_to_with_context, compare_atomicv_swap_ge_to_with_context, compare_atomicv_swap_gt_to_with_context, compare_atomicv_mswap_to_with_context,,
        compare_atomicv_swap_mr_slice_to_with_context, compare_atomicv_swap_ne_mr_slice_to_with_context, compare_atomicv_swap_le_mr_slice_to_with_context, compare_atomicv_swap_lt_mr_slice_to_with_context, compare_atomicv_swap_ge_mr_slice_to_with_context, compare_atomicv_swap_gt_mr_slice_to_with_context, compare_atomicv_mswap_mr_slice_to_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_addr: &crate::MappedAddress,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut TriggeredContext
    ),
        (
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            dest_addr,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        compare_atomicv_swap_to_triggered, compare_atomicv_swap_ne_to_triggered, compare_atomicv_swap_le_to_triggered, compare_atomicv_swap_lt_to_triggered, compare_atomicv_swap_ge_to_triggered, compare_atomicv_swap_gt_to_triggered, compare_atomicv_mswap_to_triggered,,
        compare_atomicv_swap_mr_slice_to_triggered, compare_atomicv_swap_ne_mr_slice_to_triggered, compare_atomicv_swap_le_mr_slice_to_triggered, compare_atomicv_swap_lt_mr_slice_to_triggered, compare_atomicv_swap_ge_mr_slice_to_triggered, compare_atomicv_swap_gt_mr_slice_to_triggered, compare_atomicv_mswap_mr_slice_to_triggered
    );

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomicmsg_slice_to<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgCompareAtomic<T>,
        comparev: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // Optionally, check msg.slice().mem_len() == total resultv size
        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe {
            self.compare_atomicmsg_to(msg, comparev, compare_desc, resultv, res_desc, options)
        }
    }
}

impl<EP: AtomicCASEp> AtomicCASRemoteMemAddrSliceEp for EP {}

pub trait ConnectedAtomicCASRemoteMemAddrSliceEp: ConnectedAtomicCASEp {
    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        dest_slice: &RemoteMemAddrSliceMut<T>
    ),
        (
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        compare_atomic_swap, compare_atomic_swap_ne, compare_atomic_swap_le, compare_atomic_swap_lt, compare_atomic_swap_ge, compare_atomic_swap_gt, compare_atomic_mswap,,
        compare_atomic_swap_mr_slice, compare_atomic_swap_ne_mr_slice, compare_atomic_swap_le_mr_slice, compare_atomic_swap_lt_mr_slice, compare_atomic_swap_ge_mr_slice, compare_atomic_swap_gt_mr_slice, compare_atomic_mswap_mr_slice
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut Context
    ),
        (
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        compare_atomic_swap_with_context, compare_atomic_swap_ne_with_context, compare_atomic_swap_le_with_context, compare_atomic_swap_lt_with_context, compare_atomic_swap_ge_with_context, compare_atomic_swap_gt_with_context, compare_atomic_mswap_with_context,,
        compare_atomic_swap_mr_slice_with_context, compare_atomic_swap_ne_mr_slice_with_context, compare_atomic_swap_le_mr_slice_with_context, compare_atomic_swap_lt_mr_slice_with_context, compare_atomic_swap_ge_mr_slice_with_context, compare_atomic_swap_gt_mr_slice_with_context, compare_atomic_mswap_mr_slice_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        buf: &[T],
        desc: Option<MemoryRegionDesc<'_>>,
        compare: &[T],
        compare_desc: Option<MemoryRegionDesc<'_>>,
        result: &mut [T],
        result_desc: Option<MemoryRegionDesc<'_>>,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut TriggeredContext
    ),
        (
            buf,
            desc,
            compare,
            compare_desc,
            result,
            result_desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        compare_atomic_swap_triggered, compare_atomic_swap_ne_triggered, compare_atomic_swap_le_triggered, compare_atomic_swap_lt_triggered, compare_atomic_swap_ge_triggered, compare_atomic_swap_gt_triggered, compare_atomic_mswap_triggered,,
        compare_atomic_swap_mr_slice_triggered, compare_atomic_swap_ne_mr_slice_triggered, compare_atomic_swap_le_mr_slice_triggered, compare_atomic_swap_lt_mr_slice_triggered, compare_atomic_swap_ge_mr_slice_triggered, compare_atomic_swap_gt_mr_slice_triggered, compare_atomic_mswap_mr_slice_triggered
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_slice: &RemoteMemAddrSliceMut<T>
    ),
        (
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            dest_slice.mem_address(),
            dest_slice.key()
        ),
        compare_atomicv_swap, compare_atomicv_swap_ne, compare_atomicv_swap_le, compare_atomicv_swap_lt, compare_atomicv_swap_ge, compare_atomicv_swap_gt, compare_atomicv_mswap,,
        compare_atomicv_swap_mr_slice, compare_atomicv_swap_ne_mr_slice, compare_atomicv_swap_le_mr_slice, compare_atomicv_swap_lt_mr_slice, compare_atomicv_swap_ge_mr_slice, compare_atomicv_swap_gt_mr_slice, compare_atomicv_mswap_mr_slice
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut Context
    ),
        (
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        compare_atomicv_swap_with_context, compare_atomicv_swap_ne_with_context, compare_atomicv_swap_le_with_context, compare_atomicv_swap_lt_with_context, compare_atomicv_swap_ge_with_context, compare_atomicv_swap_gt_with_context, compare_atomicv_mswap_with_context,,
        compare_atomicv_swap_mr_slice_with_context, compare_atomicv_swap_ne_mr_slice_with_context, compare_atomicv_swap_le_mr_slice_with_context, compare_atomicv_swap_lt_mr_slice_with_context, compare_atomicv_swap_ge_mr_slice_with_context, compare_atomicv_swap_gt_mr_slice_with_context, compare_atomicv_mswap_mr_slice_with_context
    );

    gen_atomic_mr_op_def!((<T: AsFiType>), (
        self,
        ioc: &[crate::iovec::Ioc<T>],
        desc: Option<&[MemoryRegionDesc<'_>]>,
        comparetv: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        dest_slice: &RemoteMemAddrSliceMut<T>,
        context: &mut TriggeredContext
    ),
        (
            ioc,
            desc,
            comparetv,
            compare_desc,
            resultv,
            res_desc,
            dest_slice.mem_address(),
            dest_slice.key(),
            context
        ),
        compare_atomicv_swap_triggered, compare_atomicv_swap_ne_triggered, compare_atomicv_swap_le_triggered, compare_atomicv_swap_lt_triggered, compare_atomicv_swap_ge_triggered, compare_atomicv_swap_gt_triggered, compare_atomicv_mswap_triggered,,
        compare_atomicv_swap_mr_slice_triggered, compare_atomicv_swap_ne_mr_slice_triggered, compare_atomicv_swap_le_mr_slice_triggered, compare_atomicv_swap_lt_mr_slice_triggered, compare_atomicv_swap_ge_mr_slice_triggered, compare_atomicv_swap_gt_mr_slice_triggered, compare_atomicv_mswap_mr_slice_triggered
    );

    #[allow(clippy::too_many_arguments)]
    /// # Safety
    /// The compare operation requires matching operand/compare/result element totals, datatype and provider
    /// support; remote address/key/range and descriptors must match the registered storage. Keep inputs readable
    /// and results exclusive/disjoint, retaining buffers, registrations, mapping and context until completion.
    /// Message/vector descriptor lengths and completion flags must satisfy the native operation contract.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomicmsg_slice<T: AsFiType>(
        &self,
        msg: &crate::msg::MsgCompareAtomicConnected<T>,
        comparev: &[crate::iovec::Ioc<T>],
        compare_desc: Option<&[MemoryRegionDesc<'_>]>,
        resultv: &mut [crate::iovec::IocMut<T>],
        res_desc: Option<&[MemoryRegionDesc<'_>]>,
        options: AtomicMsgOptions,
    ) -> Result<(), crate::error::Error> {
        // Optionally, check msg.slice().mem_len() == total resultv size
        // SAFETY: this unsafe entry point forwards unchanged arguments; its caller upholds the
        // documented type/count/registration/access and completion-lifetime requirements.
        unsafe { self.compare_atomicmsg(msg, comparev, compare_desc, resultv, res_desc, options) }
    }
}

impl<EP: ConnectedAtomicCASEp> ConnectedAtomicCASRemoteMemAddrSliceEp for EP {}

impl<EP: AtomicCap + ReadMod + WriteMod, EQ: ?Sized + ReadEq, CQ: ?Sized + ReadCq> AtomicCASImpl
    for EndpointImplBase<EP, EQ, CQ>
{
}

impl<I: AtomicCap + ReadMod + WriteMod, STATE: EpState, CQ: ?Sized + ReadCq> AtomicCASImpl
    for TxContextImplBase<I, STATE, CQ>
{
}

impl<I: AtomicCap + ReadMod + WriteMod, STATE: EpState, CQ: ?Sized + ReadCq> AtomicCASImpl
    for TxContextBase<I, STATE, CQ>
{
}

impl<E: AtomicCASImpl> AtomicCASImpl for EndpointBase<E, Connected> {}
impl<E: AtomicCASImpl> AtomicCASImpl for EndpointBase<E, Connectionless> {}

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
    impl AtomicValidEp for Probe {}
    impl AtomicWriteEpImpl for Probe {}
    impl AtomicFetchEpImpl for Probe {}
    impl AtomicCASImpl for Probe {}

    unsafe extern "C" fn close(_fid: *mut libfabric_sys::fid) -> i32 {
        0
    }
    unsafe extern "C" fn vector(
        _ep: EpRawFid,
        iov: *const libfabric_sys::fi_ioc,
        desc: *mut *mut c_void,
        count: usize,
        result: *mut libfabric_sys::fi_ioc,
        result_desc: *mut *mut c_void,
        result_count: usize,
        dest: u64,
        addr: u64,
        key: u64,
        datatype: libfabric_sys::fi_datatype,
        op: libfabric_sys::fi_op,
        context: *mut c_void,
    ) -> isize {
        // SAFETY: this test installs a synchronous callback and supplies live matching local vectors.
        unsafe {
            if count != 2
                || result_count != 2
                || desc.is_null()
                || result_desc.is_null()
                || dest != FI_ADDR_UNSPEC
                || addr != 0x1000
                || key != 7
                || datatype != u64::as_fi_datatype()
                || op != FetchAtomicOp::Sum.as_raw()
                || context.is_null()
            {
                return -22;
            }
            let input = std::slice::from_raw_parts(iov, count);
            let output = std::slice::from_raw_parts_mut(result, result_count);
            if *desc != 0x10usize as *mut c_void || *result_desc != 0x20usize as *mut c_void {
                return -22;
            }
            for (a, b) in input.iter().zip(output.iter_mut()) {
                if a.count != b.count {
                    return -22;
                }
                std::ptr::copy_nonoverlapping(a.addr.cast::<u64>(), b.addr.cast::<u64>(), a.count);
            }
        }
        CALLS.fetch_add(1, Ordering::SeqCst);
        0
    }
    unsafe extern "C" fn message(
        _ep: EpRawFid,
        msg: *const libfabric_sys::fi_msg_atomic,
        compare: *const libfabric_sys::fi_ioc,
        compare_desc: *mut *mut c_void,
        compare_count: usize,
        result: *mut libfabric_sys::fi_ioc,
        result_desc: *mut *mut c_void,
        result_count: usize,
        flags: u64,
    ) -> isize {
        // SAFETY: synchronous fake provider receives the live native message and vector storage from this test.
        unsafe {
            let msg = &*msg;
            if msg.iov_count != 1
                || compare_count != 1
                || result_count != 1
                || msg.rma_iov_count != 1
                || msg.datatype != u64::as_fi_datatype()
                || msg.op != crate::enums::CompareAtomicOp::Cswap.as_raw()
                || flags != libfabric_sys::FI_COMPLETION as u64
                || msg.context.is_null()
                || compare_desc.is_null()
                || result_desc.is_null()
            {
                return -22;
            }
            let remote = &*msg.rma_iov;
            if remote.addr != 0x1000 || remote.key != 7 || remote.count != 2 {
                return -22;
            }
            let input = &*msg.msg_iov;
            let compare = &*compare;
            let result = &mut *result;
            if input.count != 2 || compare.count != 2 || result.count != 2 {
                return -22;
            }
            std::ptr::copy_nonoverlapping(compare.addr.cast::<u64>(), result.addr.cast::<u64>(), 2);
        }
        CALLS.fetch_add(1, Ordering::SeqCst);
        -11 // verify native error propagation too
    }
    #[test]
    fn production_vector_and_message_calls_preserve_native_shapes() {
        CALLS.store(0, Ordering::SeqCst);
        // SAFETY: nullable function-pointer vtables and raw pointer fields have valid zero representations.
        let mut atomic: libfabric_sys::fi_ops_atomic = unsafe { std::mem::zeroed() };
        atomic.size = std::mem::size_of_val(&atomic);
        atomic.readwritev = Some(vector);
        atomic.compwritemsg = Some(message);
        let mut ops: libfabric_sys::fi_ops = unsafe { std::mem::zeroed() };
        ops.close = Some(close);
        let mut endpoint: libfabric_sys::fid_ep = unsafe { std::mem::zeroed() };
        endpoint.atomic = &mut atomic;
        endpoint.fid.ops = &mut ops;
        let probe = Probe(crate::fid::OwnedTypedFid::from(&mut endpoint as EpRawFid));
        let input0 = [3u64, 5];
        let input1 = [7u64];
        let iov = [
            crate::iovec::Ioc::from_slice(&input0),
            crate::iovec::Ioc::from_slice(&input1),
        ];
        let mut out0 = [0u64; 2];
        let mut out1 = [0u64];
        let mut output = [
            crate::iovec::IocMut::from_slice(&mut out0),
            crate::iovec::IocMut::from_slice(&mut out1),
        ];
        let desc = [MemoryRegionDesc::from_raw(0x10usize as *mut c_void); 2];
        let res_desc = [MemoryRegionDesc::from_raw(0x20usize as *mut c_void); 2];
        let key = MappedMemoryRegionKey::for_atomic_test(7);
        let mut context_word = 0u64;
        // SAFETY: fake provider completes synchronously; vectors, descriptors, endpoint and context remain live.
        unsafe {
            probe.fetch_atomicv_impl(
                &iov,
                Some(&desc),
                &mut output,
                Some(&res_desc),
                None,
                RemoteMemoryAddress::<u64>::from_raw(0x1000usize as *const u64),
                &key,
                Some((&mut context_word as *mut u64).cast()),
                FetchAtomicOp::Sum,
            )
        }
        .unwrap();
        assert_eq!(out0, input0);
        assert_eq!(out1, input1);
        let mut remote = crate::iovec::RemoteMemAddrAtomicVec::<u64>::new();
        remote.push_raw(
            RemoteMemoryAddress::from_raw(0x1000usize as *const u8),
            2,
            &key,
        );
        let mut context = crate::Context(crate::ContextType::Context1(Box::new(
            crate::Context1::new(9),
        )));
        let request_iov = [crate::iovec::Ioc::from_slice(&input0)];
        let msg = crate::msg::MsgCompareAtomicConnected::from_ioc_slice(
            &request_iov,
            Some(&desc[..1]),
            &remote,
            crate::enums::CompareAtomicOp::Cswap,
            None,
            &mut context,
        );
        let compare_values = [13u64, 17];
        let compare_iov = [crate::iovec::Ioc::from_slice(&compare_values)];
        let mut result_values = [0u64; 2];
        let mut result_iov = [crate::iovec::IocMut::from_slice(&mut result_values)];
        let options = AtomicMsgOptions::new().completion();
        // SAFETY: all message/vector/descriptor/context storage stays live for synchronous fake execution.
        let error = unsafe {
            probe.compare_atomicmsg_impl(
                Either::Right(&msg),
                &compare_iov,
                Some(&desc[..1]),
                &mut result_iov,
                Some(&res_desc[..1]),
                options,
            )
        }
        .unwrap_err();
        assert_eq!(error.c_err, 11);
        assert_eq!(result_values, compare_values);
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);
        drop(probe);
    }
}

pub trait AtomicValidEp: AsTypedFid<EpRawFid> {
    /// # Safety
    /// The endpoint must be live and queried under its configured threading/lifetime rules. This query writes
    /// only its stack-local count and does not extend the lifetime of any posted operation.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn atomicvalid<T: AsFiType>(
        &self,
        op: crate::enums::AtomicOp,
    ) -> Result<usize, crate::error::Error> {
        let mut count: usize = 0;
        let err = unsafe {
            libfabric_sys::inlined_fi_atomicvalid(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                T::as_fi_datatype(),
                op.as_raw(),
                &mut count as *mut usize,
            )
        };

        if err != 0 {
            Err(crate::error::Error::from_err_code(
                (-err).try_into().unwrap(),
            ))
        } else {
            Ok(count)
        }
    }

    /// # Safety
    /// The endpoint must be live and queried under its configured threading/lifetime rules. This query writes
    /// only its stack-local count and does not extend the lifetime of any posted operation.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn fetch_atomicvalid<T: AsFiType>(
        &self,
        op: crate::enums::FetchAtomicOp,
    ) -> Result<usize, crate::error::Error> {
        let mut count: usize = 0;
        let err = unsafe {
            libfabric_sys::inlined_fi_fetch_atomicvalid(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                T::as_fi_datatype(),
                op.as_raw(),
                &mut count as *mut usize,
            )
        };

        if err != 0 {
            Err(crate::error::Error::from_err_code(
                (-err).try_into().unwrap(),
            ))
        } else {
            Ok(count)
        }
    }

    /// # Safety
    /// The endpoint must be live and queried under its configured threading/lifetime rules. This query writes
    /// only its stack-local count and does not extend the lifetime of any posted operation.
    #[deny(unsafe_op_in_unsafe_fn)]
    unsafe fn compare_atomicvalid<T: AsFiType>(
        &self,
        op: crate::enums::CompareAtomicOp,
    ) -> Result<usize, crate::error::Error> {
        let mut count: usize = 0;
        let err = unsafe {
            libfabric_sys::inlined_fi_compare_atomicvalid(
                self.as_typed_fid_mut().as_raw_typed_fid(),
                T::as_fi_datatype(),
                op.as_raw(),
                &mut count as *mut usize,
            )
        };

        if err != 0 {
            Err(crate::error::Error::from_err_code(
                (-err).try_into().unwrap(),
            ))
        } else {
            Ok(count)
        }
    }
}

impl<E: AtomicValidEp> AtomicValidEp for EndpointBase<E, Connected> {}
impl<E: AtomicValidEp> AtomicValidEp for EndpointBase<E, Connectionless> {}

impl<EP: AtomicCap, EQ: ?Sized + ReadEq, CQ: ?Sized + ReadCq> AtomicValidEp
    for EndpointImplBase<EP, EQ, CQ>
{
}

impl<I: AtomicCap, STATE: EpState, CQ: ?Sized + ReadCq> AtomicValidEp
    for TxContextImplBase<I, STATE, CQ>
{
}

impl<I: AtomicCap, STATE: EpState, CQ: ?Sized + ReadCq> AtomicValidEp
    for TxContextBase<I, STATE, CQ>
{
}

impl<I: AtomicCap, STATE: EpState, CQ: ?Sized + ReadCq> AtomicValidEp
    for RxContextImplBase<I, STATE, CQ>
{
}

impl<I: AtomicCap, STATE: EpState, CQ: ?Sized + ReadCq> AtomicValidEp
    for RxContextBase<I, STATE, CQ>
{
}

pub struct AtomicAttr {
    pub(crate) c_attr: libfabric_sys::fi_atomic_attr,
}

impl AtomicAttr {
    #[expect(dead_code)]
    pub(crate) fn get(&self) -> *const libfabric_sys::fi_atomic_attr {
        &self.c_attr
    }

    pub(crate) fn get_mut(&mut self) -> *mut libfabric_sys::fi_atomic_attr {
        &mut self.c_attr
    }
}
