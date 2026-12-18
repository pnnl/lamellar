//! Start-up diagnostics shared by the `ucx-basic` and `ucx` backends.
//!
//! UCX-TLS1: creating the endpoint to a peer fails when no transport allowed by the UCX environment can reach it (the
//! usual case is `UCX_TLS=rc_verbs`, or another connection-based transport alone, which has no transport to carry the
//! wire-up). The backends used to `unwrap` that error, so the job died with a bare `Err(Unreachable)` and no hint of
//! which peer or which setting was at fault. [`endpoint_error_message`] builds the panic message instead.

use std::fmt::Display;

/// The message for a failed `ucp_ep_create` from `my_pe` to `pe` on worker `worker` (0 for the backends with one worker).
/// `status` is the UCX error and `unreachable` says whether it was `UCS_ERR_UNREACHABLE`; `tls` and `net_devices` are the
/// values of `UCX_TLS` and `UCX_NET_DEVICES` (`None` when unset).
pub(crate) fn endpoint_error_message(
    backend: &str,
    my_pe: usize,
    pe: usize,
    worker: usize,
    status: &dyn Display,
    status_debug: &str,
    unreachable: bool,
    tls: Option<&str>,
    net_devices: Option<&str>,
) -> String {
    let show = |v: Option<&str>| match v {
        Some(v) => format!("'{v}'"),
        None => "unset".to_string(),
    };
    let mut msg = format!(
        "Lamellar {backend} backend: PE {my_pe} could not create a UCX endpoint to PE {pe} (worker {worker}): \
         {status} ({status_debug}). UCX_TLS={}, UCX_NET_DEVICES={}.",
        show(tls),
        show(net_devices)
    );
    if unreachable {
        let target = if pe == my_pe {
            "this PE itself (Lamellar also connects each PE to itself)".to_string()
        } else {
            format!("PE {pe}")
        };
        msg.push_str(&format!(
            " No transport enabled by these settings can connect this PE to {target}. Likely causes: \
             (1) UCX_TLS lists only connection-based transports (rc_verbs, rc_mlx5, rc, rc_x) with nothing to carry the \
             connection set-up; add a datagram transport (e.g. UCX_TLS=rc_mlx5,ud_mlx5,self,sm or rc,ud,self,sm) or use \
             dc_mlx5 (or dc_x); \
             (2) UCX_TLS has only on-node transports (self, sm, posix, sysv, xpmem, cma) but the PEs are on different \
             nodes; \
             (3) UCX_NET_DEVICES names a device that is down, or that is not on the same network as the peer's device. \
             Unset UCX_TLS and UCX_NET_DEVICES to let UCX choose, `ucx_info -d` lists the transports and devices of a \
             node, and UCX_LOG_LEVEL=info shows what UCX selected."
        ));
    } else {
        msg.push_str(
            " Check UCX_TLS and UCX_NET_DEVICES; UCX_LOG_LEVEL=info shows what UCX selected.",
        );
    }
    msg
}

/// [`endpoint_error_message`] with `UCX_TLS` and `UCX_NET_DEVICES` read from the environment.
pub(crate) fn endpoint_error_message_from_env(
    backend: &str,
    my_pe: usize,
    pe: usize,
    worker: usize,
    status: &dyn Display,
    status_debug: &str,
    unreachable: bool,
) -> String {
    let tls = std::env::var("UCX_TLS").ok();
    let net = std::env::var("UCX_NET_DEVICES").ok();
    endpoint_error_message(
        backend,
        my_pe,
        pe,
        worker,
        status,
        status_debug,
        unreachable,
        tls.as_deref(),
        net.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreachable_names_peer_status_and_settings() {
        let m = endpoint_error_message(
            "ucx",
            0,
            3,
            1,
            &"Destination is unreachable",
            "Unreachable",
            true,
            Some("rc_verbs"),
            None,
        );
        assert!(
            m.contains("PE 0 could not create a UCX endpoint to PE 3 (worker 1)"),
            "{m}"
        );
        assert!(
            m.contains("Destination is unreachable (Unreachable)"),
            "{m}"
        );
        assert!(m.contains("UCX_TLS='rc_verbs'"), "{m}");
        assert!(m.contains("UCX_NET_DEVICES=unset"), "{m}");
        assert!(m.contains("ud_mlx5"), "suggests a working UCX_TLS: {m}");
        assert!(m.contains("dc_mlx5"), "{m}");
        assert!(m.contains("connect this PE to PE 3."), "{m}");
        assert!(
            !m.contains('{') && !m.contains('}'),
            "unformatted placeholder: {m}"
        );
    }

    #[test]
    fn unreachable_self_endpoint_says_so() {
        let m = endpoint_error_message(
            "ucx",
            2,
            2,
            0,
            &"Destination is unreachable",
            "Unreachable",
            true,
            Some("rc_verbs"),
            None,
        );
        assert!(m.contains("to this PE itself"), "{m}");
    }

    #[test]
    fn other_errors_still_name_the_settings() {
        let m = endpoint_error_message(
            "ucx-basic",
            1,
            0,
            0,
            &"Out of memory",
            "NoMemory",
            false,
            None,
            Some("mlx5_0:1"),
        );
        assert!(m.starts_with("Lamellar ucx-basic backend: PE 1"), "{m}");
        assert!(
            m.contains("UCX_TLS=unset, UCX_NET_DEVICES='mlx5_0:1'"),
            "{m}"
        );
        assert!(!m.contains("connection-based"), "{m}");
    }
}
