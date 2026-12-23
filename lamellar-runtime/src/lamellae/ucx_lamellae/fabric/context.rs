use std::{
    mem::MaybeUninit,
    sync::{Arc, OnceLock},
};

use lamellar_ucx_sys::*;

use crate::lamellae::comm::staging::StagingPool;

use pmi::pmi::Pmi;
use tracing::{debug, trace};

use super::{error::Error, worker::Worker};
use crate::lamellae::comm::ucx_staging::{UcxSlabBacking, UcxStagingPool};

/// The configuration for UCP application context.
#[derive(Debug)]
pub(crate) struct Config {
    handle: *mut ucp_config_t,
}

impl Default for Config {
    fn default() -> Self {
        // UCX_TLS is left to the user or to UCX's own selection.

        let mut handle = MaybeUninit::uninit();
        let status =
            unsafe { ucp_config_read(std::ptr::null(), std::ptr::null(), handle.as_mut_ptr()) };
        Error::from_status(status).unwrap();
        let handle = unsafe { handle.assume_init() };

        // Small puts are fenced (see `Endpoint::put`); UCX's default fence mode under protocol v2 is a whole-worker
        // flush, so use the interface-wide `weak` fence unless the user chose a mode.
        if crate::config().ucx_fence_put_max > 0 && std::env::var_os("UCX_FENCE_MODE").is_none() {
            let status =
                unsafe { ucp_config_modify(handle, c"FENCE_MODE".as_ptr(), c"weak".as_ptr()) };
            if let Err(e) = Error::from_status(status) {
                debug!("could not set UCX FENCE_MODE=weak: {:?}", e);
            }
        }

        // UCX-THREAD-MEM1: smaller per-worker receive queues and send-buffer pools (`LAMELLAR_UCX_LOW_MEMORY`). The keys are
        // UCT interface settings, which `ucp_config_modify` keeps and applies when each worker opens its interfaces; it
        // would override the environment, so a key the user set as `UCX_<key>` is left alone.
        if crate::env_var::ucx_low_memory() {
            for (key, value) in
                low_memory_settings(|k| std::env::var_os(format!("UCX_{k}")).is_some())
            {
                let (Ok(k), Ok(v)) = (
                    std::ffi::CString::new(key.as_str()),
                    std::ffi::CString::new(value),
                ) else {
                    continue;
                };
                // SAFETY: `handle` is the live configuration `ucp_config_read` returned above; both strings are
                // NUL-terminated and outlive the call, which copies them.
                let status = unsafe { ucp_config_modify(handle, k.as_ptr(), v.as_ptr()) };
                match Error::from_status(status) {
                    Ok(()) => debug!("LAMELLAR_UCX_LOW_MEMORY: UCX {key}={value}"),
                    Err(e) => debug!(
                        "LAMELLAR_UCX_LOW_MEMORY: could not set UCX {key}={value}: {:?}",
                        e
                    ),
                }
            }
        }

        Config { handle }
    }
}

/// UCX-THREAD-MEM1: the receive queue length and the buffer-pool growth `LAMELLAR_UCX_LOW_MEMORY` gives each transport.
/// UCX's defaults are 4095 (rc, dc) / 4096 (ud) receive entries of 8 KiB each and pools grown 1024 (send) / 512
/// (shared-memory receive) buffers at a time, about 130 MB per worker on mlx5 InfiniBand.
const LOW_MEMORY_RX_QUEUE_LEN: &str = "256";
const LOW_MEMORY_BUFS_GROW: &str = "64";

/// The UCX settings of `LAMELLAR_UCX_LOW_MEMORY` (key without the `UCX_` prefix, value), leaving out the keys for which
/// `user_set(key)` says the environment already has a `UCX_<key>` value.
pub(crate) fn low_memory_settings(user_set: impl Fn(&str) -> bool) -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    for tl in ["RC_MLX5", "DC_MLX5", "UD_MLX5", "RC_VERBS", "UD_VERBS"] {
        out.push((format!("{tl}_RX_QUEUE_LEN"), LOW_MEMORY_RX_QUEUE_LEN));
        out.push((format!("{tl}_TX_BUFS_GROW"), LOW_MEMORY_BUFS_GROW));
    }
    for tl in ["POSIX", "SYSV"] {
        out.push((format!("{tl}_RX_BUFS_GROW"), LOW_MEMORY_BUFS_GROW));
    }
    out.retain(|(k, _)| !user_set(k));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// UCX-THREAD-MEM1: every transport gets the small queue and growth, and a key set by the user is left out.
    #[test]
    fn low_memory_settings_respect_the_environment() {
        let all = low_memory_settings(|_| false);
        assert_eq!(all.len(), 12);
        assert!(all.contains(&("RC_MLX5_RX_QUEUE_LEN".to_string(), "256")));
        assert!(all.contains(&("DC_MLX5_TX_BUFS_GROW".to_string(), "64")));
        assert!(all.contains(&("SYSV_RX_BUFS_GROW".to_string(), "64")));
        let some = low_memory_settings(|k| k == "UD_MLX5_RX_QUEUE_LEN");
        assert_eq!(some.len(), 11);
        assert!(!some.iter().any(|(k, _)| k == "UD_MLX5_RX_QUEUE_LEN"));
    }
}

// impl Config {
//     /// Prints information about the context configuration.
//     ///
//     /// Including memory domains, transport resources, and other useful
//     /// information associated with the context.
//     pub(crate) fn print_to_stderr(&self) {
//         let flags = ucs_config_print_flags_t::UCS_CONFIG_PRINT_CONFIG
//             | ucs_config_print_flags_t::UCS_CONFIG_PRINT_DOC
//             | ucs_config_print_flags_t::UCS_CONFIG_PRINT_HEADER
//             | ucs_config_print_flags_t::UCS_CONFIG_PRINT_HIDDEN;
//         let title = CString::new("UCP Configuration").expect("Not a valid CStr");
//         unsafe { ucp_config_print(self.handle, stderr, title.as_ptr(), flags) };
//     }
// }

impl Drop for Config {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop Config");
        debug!("Dropping UCP Config");
        // SAFETY: `self.handle` is the configuration `ucp_config_read` returned, released exactly once, here.
        unsafe { ucp_config_release(self.handle) };
        trace!(target: "drop", "end drop Config");
    }
}

/// An object that holds a UCP communication instance's global information.
#[derive(Debug)]
pub(crate) struct Context {
    pub(crate) handle: ucp_context_h,
    /// Registered memory for operations whose local buffer is not registered (see `comm::ucx_staging`). Created on
    /// first use, and released in `Drop` before the context itself is cleaned up.
    staging: OnceLock<Arc<UcxStagingPool>>,
}

// Context is thread safe.
// SAFETY: a UCP context is created with `mt_workers_shared` and used through `UCS_THREAD_MODE_MULTI` workers, so it may be shared and used from any thread.
unsafe impl Send for Context {}
// SAFETY: as for `Send` above.
unsafe impl Sync for Context {}

impl Context {
    /// Creates and initializes a UCP application context with default configuration.
    pub(crate) fn new(pmi: Arc<dyn Pmi>) -> Result<Arc<Self>, Error> {
        Self::new_with_config(&Config::default(), pmi)
    }

    /// Creates and initializes a UCP application context with specified configuration.
    pub(crate) fn new_with_config(config: &Config, pmi: Arc<dyn Pmi>) -> Result<Arc<Self>, Error> {
        let features = ucp_feature::UCP_FEATURE_RMA
            | ucp_feature::UCP_FEATURE_AMO64
            | ucp_feature::UCP_FEATURE_AMO32;

        let mut params: ucp_params_t = Default::default();
        params.field_mask = (ucp_params_field::UCP_PARAM_FIELD_FEATURES
            | ucp_params_field::UCP_PARAM_FIELD_ESTIMATED_NUM_EPS
            | ucp_params_field::UCP_PARAM_FIELD_MT_WORKERS_SHARED
            | ucp_params_field::UCP_PARAM_FIELD_ESTIMATED_NUM_PPN)
            .0 as u64;
        params.features = features.0 as u64;
        params.estimated_num_eps = pmi.ranks().len();
        // Allow multiple workers to be created and used from different threads.
        // Setting this to 1 requests the UCP to support shared multi-threaded workers.
        params.mt_workers_shared = 1;
        params.estimated_num_ppn = pmi.ranks_on_node(pmi.node()).len();
        params.request_size = 0;
        params.request_init = None;
        params.request_cleanup = None;
        params.tag_sender_mask = 0;
        params.name = std::ptr::null();

        let mut handle = MaybeUninit::uninit();
        let status = unsafe {
            ucp_init_version(
                UCP_API_MAJOR,
                UCP_API_MINOR,
                &raw const params,
                config.handle,
                handle.as_mut_ptr(),
            )
        };
        Error::from_status(status)?;

        Ok(Arc::new(Context {
            handle: unsafe { handle.assume_init() },
            staging: OnceLock::new(),
            // pmi: pmi.clone(),
        }))
    }

    /// The staging pool for this context (see `comm::ucx_staging`). Its limits come from `LAMELLAR_RDMA_STAGING`,
    /// `_MIN`, `_MAX` and `_POOL`.
    pub(crate) fn staging(&self) -> &Arc<UcxStagingPool> {
        self.staging.get_or_init(|| {
            let cfg = crate::config();
            let pool_bytes = cfg.rdma_staging_pool.unwrap_or(256 << 20);
            StagingPool::new(
                "ucx",
                UcxSlabBacking::new(self.handle, pool_bytes),
                cfg.rdma_staging.unwrap_or(true),
                cfg.rdma_staging_min.unwrap_or(512),
                cfg.rdma_staging_max.unwrap_or(1 << 20),
            )
        })
    }

    /// Create a `Worker` object.
    pub(crate) fn create_worker(self: &Arc<Self>) -> Result<Arc<Worker>, Error> {
        Worker::new(self.clone())
    }

    // /// Prints information about the context configuration.
    // ///
    // /// Including memory domains, transport resources, and
    // /// other useful information associated with the context.
    // pub(crate) fn print_to_stderr(&self) {
    //     unsafe { ucp_context_print_info(self.handle, stderr) };
    // }

    // /// Fetches information about the context.
    // pub(crate) fn query(&self) -> Result<ucp_context_attr, Error> {
    //     #[allow(invalid_value)]
    //     #[allow(clippy::uninit_assumed_init)]
    //     let mut attr = ucp_context_attr {
    //         field_mask: (ucp_context_attr_field::UCP_ATTR_FIELD_REQUEST_SIZE
    //             | ucp_context_attr_field::UCP_ATTR_FIELD_THREAD_MODE)
    //             .0 as u64,
    //         request_size: 0,
    //         thread_mode: ucs_thread_mode_t::UCS_THREAD_MODE_LAST,
    //         memory_types: 0,
    //         name: [0; 32],
    //     };
    //     let status = unsafe { ucp_context_query(self.handle, &mut attr) };
    //     Error::from_status(status)?;

    //     Ok(attr)
    // }
}

impl Drop for Context {
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop Context");
        debug!("Dropping UCP Context");
        // The staging slabs were mapped on this context, so they go before it does.
        if let Some(pool) = self.staging.get() {
            pool.backing().release_all();
        }
        // SAFETY: every worker and memory region holds an `Arc<Context>`, so none is left when this runs; the staging slabs were released above.
        unsafe { ucp_cleanup(self.handle) };
        trace!(target: "drop", "end drop Context");
    }
}

// extern "C" {
//     static stderr: *mut FILE;
// }
