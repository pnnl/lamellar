use super::CommAllocAddr;
// use crate::lamellae::AllocationType;

#[derive(Debug, Clone)]
pub(crate) enum AllocError {
    OutOfMemoryError(usize),
    IdError(usize),
    LocalNotFound(CommAllocAddr),
    // RemoteNotFound(CommAllocAddr),
    #[cfg(any(
        feature = "enable-libfabric-safe-basic",
        feature = "enable-libfabric-basic",
        feature = "enable-libfabric",
        feature = "enable-rofi-c"
    ))]
    UnexpectedAllocationType(crate::lamellae::AllocationType),
    #[cfg(any(
        feature = "enable-libfabric-safe-basic",
        feature = "enable-libfabric-basic",
        feature = "enable-libfabric",
        feature = "enable-rofi-c"
    ))]
    FabricAllocationError(i32),
    InvalidSubAlloc(usize, usize),
    /// the backend cannot perform the requested allocation-like operation (e.g. registering
    /// externally owned memory)
    Unsupported(&'static str),
    /// REG-ERR1: this PE's backend could not register (or allocate and register) the memory of a collective
    /// allocation or registration. The other PEs of the collective were told through the key exchange and return
    /// [`AllocError::PeerRegistrationFailed`].
    #[cfg(any(feature = "enable-libfabric", feature = "enable-ucx"))]
    RegistrationFailed(String),
    /// REG-ERR1: the collective allocation or registration failed on another PE (the lowest-numbered one that failed);
    /// this PE released what it had registered.
    #[cfg(any(feature = "enable-libfabric", feature = "enable-ucx"))]
    PeerRegistrationFailed(usize),
    // NotRTAlloc(usize),
}

impl std::fmt::Display for AllocError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            AllocError::OutOfMemoryError(size) => {
                write!(f, "not enough memory for to allocate {} bytes", size)
            }
            AllocError::IdError(pe) => {
                write!(f, "pe {} must be part of team of sub allocation", pe)
            }
            AllocError::LocalNotFound(addr) => {
                write!(
                    f,
                    "Allocation not found locally for given address {:x}",
                    addr
                )
            }
            AllocError::Unsupported(what) => write!(f, "unsupported by this backend: {}", what),
            #[cfg(any(feature = "enable-libfabric", feature = "enable-ucx"))]
            AllocError::RegistrationFailed(what) => {
                write!(f, "memory registration failed on this PE: {}", what)
            }
            #[cfg(any(feature = "enable-libfabric", feature = "enable-ucx"))]
            AllocError::PeerRegistrationFailed(pe) => write!(
                f,
                "memory registration failed on PE {} (every PE of the collective allocation returns an error)",
                pe
            ),
            // AllocError::RemoteNotFound(addr) => {
            //     write!(
            //         f,
            //         "Allocation not found remotely for given address {:x}",
            //         addr
            //     )
            // }
            #[cfg(any(
                feature = "enable-libfabric-safe-basic",
                feature = "enable-libfabric-basic",
                feature = "enable-libfabric",
                feature = "enable-rofi-c"
            ))]
            AllocError::UnexpectedAllocationType(alloc_type) => {
                write!(f, "Unexpected allocation type {:?}", alloc_type)
            }
            #[cfg(any(
                feature = "enable-libfabric-safe-basic",
                feature = "enable-libfabric-basic",
                feature = "enable-libfabric",
                feature = "enable-rofi-c"
            ))]
            AllocError::FabricAllocationError(err_no) => {
                write!(f, "Fabric allocation error: {:?}", err_no)
            }
            AllocError::InvalidSubAlloc(size, align) => {
                write!(
                    f,
                    "Invalid sub allocation size {} with alignment {}",
                    size, align
                )
            } // AllocError::NotRTAlloc(addr) => {
              //     write!(f, "Address {:x} is not part of the runtime heap", addr)
              // }
        }
    }
}

impl std::error::Error for AllocError {}

pub(crate) type AllocResult<T> = Result<T, AllocError>;

#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric",
    feature = "enable-rofi-c",
    feature = "enable-ucx-basic",
    feature = "enable-ucx"
))]
#[derive(Debug, Clone, Copy)]
pub(crate) enum FabricError {
    InitError(u32),
    #[cfg(any(feature = "enable-libfabric-basic", feature = "enable-libfabric"))]
    BarrierError(u32),
    // FabricError(u32),
}

#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric",
    feature = "enable-rofi-c",
    feature = "enable-ucx-basic",
    feature = "enable-ucx"
))]
impl std::fmt::Display for FabricError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            FabricError::InitError(err_no) => {
                write!(f, "Fabric initialization error: {}", err_no)
            }
            #[cfg(any(feature = "enable-libfabric-basic", feature = "enable-libfabric"))]
            FabricError::BarrierError(err_no) => {
                write!(f, "Barrier error: {}", err_no)
            } // FabricError::FabricError(err_no) => {
              //     write!(f, "Fabric error: {}", err_no)
              // }
        }
    }
}

#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric",
    feature = "enable-rofi-c",
    feature = "enable-ucx-basic",
    feature = "enable-ucx"
))]
impl std::error::Error for FabricError {}

#[cfg(any(
    feature = "enable-libfabric-safe-basic",
    feature = "enable-libfabric-basic",
    feature = "enable-libfabric",
    feature = "enable-rofi-c"
))]
pub(crate) type FabricResult<T> = Result<T, FabricError>;

#[cfg(feature = "enable-rofi-c")]
#[derive(Debug, Clone, Copy)]
pub(crate) enum RdmaError {
    FabricPutError(i32),
    FabricGetError(i32),
    #[expect(dead_code)]
    FabricWaitError(i32),
}

#[cfg(feature = "enable-rofi-c")]
pub(crate) type RdmaResult = Result<(), RdmaError>;

#[cfg(feature = "enable-rofi-c")]
impl std::fmt::Display for RdmaError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            RdmaError::FabricPutError(err_no) => write!(f, "Fabric put error: {}", err_no),
            RdmaError::FabricGetError(err_no) => write!(f, "Fabric get error: {}", err_no),
            RdmaError::FabricWaitError(err_no) => write!(f, "Fabric wait error: {}", err_no),
        }
    }
}

#[cfg(feature = "enable-rofi-c")]
impl std::error::Error for RdmaError {}

// #[cfg(feature = "rofi-c")]
// #[derive(Debug, Clone, Copy)]
// pub(crate) enum TxError {
//     GetError,
// }
// #[cfg(feature = "rofi-c")]
// impl std::fmt::Display for TxError {
//     fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
//         match self {
//             TxError::GetError => {
//                 write!(f, "error performing get")
//             }
//         }
//     }
// }
// #[cfg(feature = "rofi-c")]
// impl std::error::Error for TxError {}
// #[cfg(feature = "rofi-c")]
// pub(crate) type TxResult<T> = Result<T, TxError>;
