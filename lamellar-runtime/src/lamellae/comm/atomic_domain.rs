//! Which coherence domain a backend's remote atomics live in (see [`AtomicDomain`]), detected from the environment and the
//! RDMA devices of the node.
//!
//! An RDMA device reports how its atomics relate to the CPU through `ibv_device_attr::atomic_cap`:
//! `IBV_ATOMIC_HCA` atomics are atomic only with respect to other device atomics (mixing them with CPU atomics on one word
//! loses updates), `IBV_ATOMIC_GLOB` atomics are coherent with the CPU, and `IBV_ATOMIC_NONE` means the device has no
//! atomics, so the transport falls back to software atomics executed by the target CPU.
//!
//! libibverbs is loaded with `dlopen` instead of linked, so a node without it (or a build for a backend that does not
//! need it) is unaffected; when it cannot be loaded the answer is [`AtomicDomain::Unknown`], which callers treat like the
//! device-only domain.

use super::AtomicDomain;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;

/// The values of `enum ibv_atomic_cap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IbAtomicCap {
    /// `IBV_ATOMIC_NONE`
    None,
    /// `IBV_ATOMIC_HCA`: atomic only against other device atomics
    Hca,
    /// `IBV_ATOMIC_GLOB`: atomic against every agent in the system, the CPU included
    Glob,
}

/// Offset of `atomic_cap` in `struct ibv_device_attr` (rdma-core, x86-64 and aarch64; checked with `offsetof` against the installed
/// `verbs.h`) and the size of the struct. The buffer handed to `ibv_query_device` is larger than the struct, so a newer
/// library that appends fields cannot write past it.
const ATOMIC_CAP_OFFSET: usize = 164;
const ATTR_BUFFER_BYTES: usize = 1024;

type GetDeviceList = unsafe extern "C" fn(*mut c_int) -> *mut *mut c_void;
type FreeDeviceList = unsafe extern "C" fn(*mut *mut c_void);
type GetDeviceName = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type OpenDevice = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type CloseDevice = unsafe extern "C" fn(*mut c_void) -> c_int;
type QueryDevice = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;

/// Looks up `name` in the library `lib` and reinterprets it as the function type `F`.
///
/// # Safety
/// `lib` must be a handle returned by `dlopen`, and `F` must be the exact signature of the symbol.
unsafe fn load<F: Copy>(lib: *mut c_void, name: &CStr) -> Option<F> {
    // SAFETY: `lib` is a valid handle and `name` is NUL terminated.
    let sym = unsafe { libc::dlsym(lib, name.as_ptr()) };
    if sym.is_null() {
        None
    } else {
        const { assert!(std::mem::size_of::<F>() == std::mem::size_of::<*mut c_void>()) };
        // SAFETY: the caller guarantees `F` is the symbol's function-pointer type, which has the size of a data pointer.
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&sym) })
    }
}

/// The atomic capability of every RDMA device on this node, or `None` if libibverbs cannot be loaded. An empty list means
/// the library loaded and found no device.
fn probe_devices() -> Option<Vec<(String, IbAtomicCap)>> {
    // SAFETY: the name is a NUL-terminated literal; the handle is kept for the life of the process (never closed).
    let lib = unsafe {
        libc::dlopen(
            c"libibverbs.so.1".as_ptr(),
            libc::RTLD_NOW | libc::RTLD_LOCAL,
        )
    };
    if lib.is_null() {
        return None;
    }
    // SAFETY: `lib` is a `dlopen` handle and each type below is the symbol's signature in rdma-core's verbs.h.
    let get_list = unsafe { load::<GetDeviceList>(lib, c"ibv_get_device_list") }?;
    // SAFETY: as above.
    let free_list = unsafe { load::<FreeDeviceList>(lib, c"ibv_free_device_list") }?;
    // SAFETY: as above.
    let name_of = unsafe { load::<GetDeviceName>(lib, c"ibv_get_device_name") }?;
    // SAFETY: as above.
    let open = unsafe { load::<OpenDevice>(lib, c"ibv_open_device") }?;
    // SAFETY: as above.
    let close = unsafe { load::<CloseDevice>(lib, c"ibv_close_device") }?;
    // SAFETY: as above.
    let query = unsafe { load::<QueryDevice>(lib, c"ibv_query_device") }?;

    let mut count: c_int = 0;
    // SAFETY: `count` is a valid out-pointer; the list is freed below.
    let list = unsafe { get_list(&raw mut count) };
    if list.is_null() {
        return Some(Vec::new());
    }
    let mut devices = Vec::new();
    for i in 0..count.max(0) as usize {
        // SAFETY: the list holds `count` device pointers (`i < count`) and stays valid until `free_list`.
        let slot = unsafe { list.add(i) };
        // SAFETY: as above.
        let device = unsafe { *slot };
        // SAFETY: `device` comes from the live list; the context is closed below.
        let ctx = unsafe { open(device) };
        if ctx.is_null() {
            continue;
        }
        let mut attr = [0u64; ATTR_BUFFER_BYTES / 8];
        // SAFETY: `ctx` is an open context and the zeroed buffer is larger than `struct ibv_device_attr`, so the
        // query writes inside it.
        if unsafe { query(ctx, attr.as_mut_ptr().cast()) } == 0 {
            const { assert!(ATOMIC_CAP_OFFSET + 4 <= ATTR_BUFFER_BYTES) };
            let bytes = &bytemuck_free_bytes(&attr)[ATOMIC_CAP_OFFSET..ATOMIC_CAP_OFFSET + 4];
            let raw = i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let cap = match raw {
                1 => IbAtomicCap::Hca,
                2 => IbAtomicCap::Glob,
                _ => IbAtomicCap::None,
            };
            // SAFETY: `device` is from the live list.
            let name_ptr = unsafe { name_of(device) };
            let name = if name_ptr.is_null() {
                format!("device{i}")
            } else {
                // SAFETY: non-null names from `ibv_get_device_name` are NUL-terminated and live with the list.
                unsafe { CStr::from_ptr(name_ptr) }
                    .to_string_lossy()
                    .into_owned()
            };
            devices.push((name, cap));
        }
        // SAFETY: `ctx` was opened above and is not used again.
        unsafe { close(ctx) };
    }
    // SAFETY: `list` came from `get_list` and no device pointer from it is used after this.
    unsafe { free_list(list) };
    Some(devices)
}

/// The bytes of a `u64` buffer, without `unsafe` (native byte order, as the C struct is laid out).
fn bytemuck_free_bytes(words: &[u64]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_ne_bytes()).collect()
}

/// The devices of this node, probed once per process.
pub(crate) fn ib_devices() -> &'static Option<Vec<(String, IbAtomicCap)>> {
    static DEVICES: OnceLock<Option<Vec<(String, IbAtomicCap)>>> = OnceLock::new();
    DEVICES.get_or_init(probe_devices)
}

/// The domain implied by what the node's devices report: device-only if any device has atomics that are not coherent with
/// the CPU (we cannot tell which device a transport will pick), CPU-coherent if every device is coherent or has no
/// atomics (the transport then executes atomics on the CPU), and unknown if the devices could not be queried.
fn domain_of_devices(devices: &Option<Vec<(String, IbAtomicCap)>>) -> AtomicDomain {
    match devices {
        None => AtomicDomain::Unknown,
        Some(devs) if devs.iter().any(|(_, cap)| *cap == IbAtomicCap::Hca) => {
            AtomicDomain::DeviceOnly
        }
        Some(_) => AtomicDomain::Cpu,
    }
}

/// Whether a `UCX_TLS` value can select an InfiniBand/RoCE transport (an unset or empty value can: UCX then picks).
#[cfg(any(feature = "enable-ucx-basic", feature = "enable-ucx"))]
fn ucx_tls_allows_ib(tls: Option<&str>) -> bool {
    match tls.map(str::trim) {
        None | Some("") => true,
        Some(t) if t.starts_with('^') => true,
        Some(t) => t.split(',').map(str::trim).any(|tl| {
            tl == "all"
                || tl.starts_with("rc")
                || tl.starts_with("dc")
                || tl.starts_with("ud")
                || tl.starts_with("ib")
        }),
    }
}

/// The domain a UCX backend's atomics live in, from `UCX_ATOMIC_MODE`, `UCX_TLS` and the node's devices.
#[cfg(any(feature = "enable-ucx-basic", feature = "enable-ucx"))]
fn ucx_domain_from(
    mode: Option<&str>,
    tls: Option<&str>,
    devices: &Option<Vec<(String, IbAtomicCap)>>,
) -> AtomicDomain {
    let mode = mode.map(|m| m.trim().to_ascii_lowercase());
    if mode.as_deref() == Some("cpu") {
        // UCX executes every atomic as a software atomic on the target CPU.
        return AtomicDomain::Cpu;
    }
    if !ucx_tls_allows_ib(tls) {
        // Only shared-memory/TCP transports: their atomics are executed by the CPU.
        return AtomicDomain::Cpu;
    }
    match domain_of_devices(devices) {
        // The devices could not be queried: trust an explicit request for device atomics, otherwise stay strict.
        AtomicDomain::Unknown if mode.as_deref() == Some("device") => AtomicDomain::DeviceOnly,
        domain => domain,
    }
}

/// The atomic domain of the UCX backends. UCX uses device (NIC) atomics when an InfiniBand transport is active and
/// `UCX_ATOMIC_MODE` is not `cpu`; they are coherent with the CPU only if the device says so (`IBV_ATOMIC_GLOB`).
#[cfg(any(feature = "enable-ucx-basic", feature = "enable-ucx"))]
pub(crate) fn ucx_atomic_domain() -> AtomicDomain {
    static DOMAIN: OnceLock<AtomicDomain> = OnceLock::new();
    *DOMAIN.get_or_init(|| {
        ucx_domain_from(
            std::env::var("UCX_ATOMIC_MODE").ok().as_deref(),
            std::env::var("UCX_TLS").ok().as_deref(),
            ib_devices(),
        )
    })
}

#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric"
))]
static LIBFABRIC_DOMAIN: OnceLock<AtomicDomain> = OnceLock::new();

/// Records the provider a libfabric backend selected (e.g. `verbs;ofi_rxm`) and the domain it implies, so
/// [`libfabric_atomic_domain`] can answer without any work on the operation path.
#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric"
))]
pub(crate) fn record_libfabric_provider(prov_name: &str) {
    let devices = if prov_name.split(';').any(|p| p == "verbs") && !prov_name.contains("rxm") {
        ib_devices()
    } else {
        &Some(Vec::new())
    };
    let _ = LIBFABRIC_DOMAIN.set(libfabric_domain_from(Some(prov_name), devices));
}

/// The domain a libfabric provider's atomics live in.
///
/// Providers layered on rxm (`verbs;ofi_rxm`), and the software providers, execute atomics on the target CPU with
/// ordinary atomic instructions (`prov/rxm/src/rxm_cq.c`, `prov/util/src/util_atomic.c`), so they are coherent with CPU
/// atomics. A bare `verbs` provider issues the device's atomics, so it follows the device. Anything else is unknown.
#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric"
))]
fn libfabric_domain_from(
    prov_name: Option<&str>,
    devices: &Option<Vec<(String, IbAtomicCap)>>,
) -> AtomicDomain {
    let Some(prov) = prov_name else {
        return AtomicDomain::Cpu;
    };
    let parts: Vec<&str> = prov.split(';').collect();
    if parts.iter().any(|p| {
        matches!(
            *p,
            "ofi_rxm" | "rxm" | "tcp" | "sockets" | "shm" | "udp" | "ofi_rxd" | "rxd"
        )
    }) {
        AtomicDomain::Cpu
    } else if parts.contains(&"verbs") {
        domain_of_devices(devices)
    } else {
        AtomicDomain::Unknown
    }
}

/// The atomic domain of the libfabric backends (the selected provider is recorded when the fabric is created; before that
/// the answer is CPU-coherent).
#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric"
))]
pub(crate) fn libfabric_atomic_domain() -> AtomicDomain {
    LIBFABRIC_DOMAIN.get().copied().unwrap_or(AtomicDomain::Cpu)
}

#[cfg(all(
    test,
    any(feature = "enable-ucx-basic", feature = "enable-ucx"),
    any(
        feature = "enable-libfabric-safe-basic",
        feature = "enable-libfabric-basic",
        feature = "enable-libfabric"
    )
))]
mod tests {
    use super::*;

    fn devs(caps: &[IbAtomicCap]) -> Option<Vec<(String, IbAtomicCap)>> {
        Some(
            caps.iter()
                .enumerate()
                .map(|(i, c)| (format!("dev{i}"), *c))
                .collect(),
        )
    }

    #[test]
    fn ucx_cpu_mode_is_cpu_regardless_of_devices() {
        assert_eq!(
            ucx_domain_from(Some("cpu"), None, &devs(&[IbAtomicCap::Hca])),
            AtomicDomain::Cpu
        );
        assert_eq!(ucx_domain_from(Some("CPU"), None, &None), AtomicDomain::Cpu);
    }

    #[test]
    fn ucx_hca_devices_are_device_only() {
        let d = devs(&[IbAtomicCap::None, IbAtomicCap::Hca]);
        assert_eq!(ucx_domain_from(None, None, &d), AtomicDomain::DeviceOnly);
        assert_eq!(
            ucx_domain_from(Some("guess"), Some("rc,sm,self"), &d),
            AtomicDomain::DeviceOnly
        );
        assert_eq!(
            ucx_domain_from(Some("device"), Some("^tcp"), &d),
            AtomicDomain::DeviceOnly
        );
    }

    #[test]
    fn ucx_coherent_or_absent_devices_are_cpu() {
        assert_eq!(
            ucx_domain_from(None, None, &devs(&[IbAtomicCap::Glob])),
            AtomicDomain::Cpu
        );
        assert_eq!(
            ucx_domain_from(None, None, &devs(&[IbAtomicCap::None])),
            AtomicDomain::Cpu
        );
        assert_eq!(ucx_domain_from(None, None, &devs(&[])), AtomicDomain::Cpu);
    }

    #[test]
    fn ucx_without_ib_transports_is_cpu() {
        let d = devs(&[IbAtomicCap::Hca]);
        assert_eq!(
            ucx_domain_from(None, Some("sm,self"), &d),
            AtomicDomain::Cpu
        );
        assert_eq!(
            ucx_domain_from(None, Some("tcp,self"), &d),
            AtomicDomain::Cpu
        );
        assert_eq!(
            ucx_domain_from(None, Some("dc_x,sm"), &d),
            AtomicDomain::DeviceOnly
        );
    }

    #[test]
    fn ucx_unqueryable_devices_are_strict() {
        assert_eq!(ucx_domain_from(None, None, &None), AtomicDomain::Unknown);
        assert_eq!(
            ucx_domain_from(Some("device"), None, &None),
            AtomicDomain::DeviceOnly
        );
    }

    #[test]
    fn libfabric_domain_follows_provider() {
        let hca = devs(&[IbAtomicCap::Hca]);
        assert_eq!(
            libfabric_domain_from(Some("verbs;ofi_rxm"), &hca),
            AtomicDomain::Cpu
        );
        assert_eq!(
            libfabric_domain_from(Some("tcp;ofi_rxm"), &hca),
            AtomicDomain::Cpu
        );
        assert_eq!(
            libfabric_domain_from(Some("verbs"), &hca),
            AtomicDomain::DeviceOnly
        );
        assert_eq!(
            libfabric_domain_from(Some("verbs"), &devs(&[IbAtomicCap::Glob])),
            AtomicDomain::Cpu
        );
        assert_eq!(
            libfabric_domain_from(Some("cxi"), &hca),
            AtomicDomain::Unknown
        );
        assert_eq!(libfabric_domain_from(None, &hca), AtomicDomain::Cpu);
    }
}
