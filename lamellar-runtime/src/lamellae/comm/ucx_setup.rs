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

/// UCX-EP1 (`LAMELLAR_UCX_STARTUP_TIMING=1`): the tag that starts every start-up timing line, so job scripts can grep for it.
pub(crate) const STARTUP_TAG: &str = "LAMELLAR_UCX_STARTUP";

/// One start-up phase over all PEs: PE 0's own time, the minimum and maximum over the PEs (and the PE with the maximum),
/// and the time from the start of the fabric set-up to the end of this phase on PE 0. Seconds.
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PhaseStats {
    pub(crate) name: &'static str,
    pub(crate) pe0: f64,
    pub(crate) min: f64,
    pub(crate) max: f64,
    pub(crate) max_pe: usize,
    pub(crate) pe0_end: f64,
}

/// Reduces `per_pe[pe][phase]` (seconds per phase, the phases named by `names`, PE 0 first) to one [`PhaseStats`] per phase,
/// plus a last `total` entry, the sum over the phases. A PE whose row is shorter than `names` counts as 0 for the missing
/// phases.
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
pub(crate) fn phase_stats(names: &[&'static str], per_pe: &[Vec<f64>]) -> Vec<PhaseStats> {
    let get = |pe: usize, i: usize| per_pe[pe].get(i).copied().unwrap_or(0.0);
    let total = |pe: usize| (0..names.len()).map(|i| get(pe, i)).sum::<f64>();
    let stats = |name: &'static str, val: &dyn Fn(usize) -> f64, pe0_end: f64| {
        let mut s = PhaseStats {
            name,
            pe0: 0.0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            max_pe: 0,
            pe0_end,
        };
        for pe in 0..per_pe.len() {
            let v = val(pe);
            if pe == 0 {
                s.pe0 = v;
            }
            s.min = s.min.min(v);
            if v > s.max {
                s.max = v;
                s.max_pe = pe;
            }
        }
        if per_pe.is_empty() {
            s.min = 0.0;
            s.max = 0.0;
        }
        s
    };
    let mut out = Vec::with_capacity(names.len() + 1);
    let mut end = 0.0;
    for (i, name) in names.iter().enumerate() {
        if !per_pe.is_empty() {
            end += get(0, i);
        }
        out.push(stats(name, &|pe| get(pe, i), end));
    }
    out.push(stats("total", &total, end));
    out
}

/// The line for one phase:
/// `LAMELLAR_UCX_STARTUP phase=<name> pe0_s=<s> min_s=<s> max_s=<s> max_pe=<pe> pe0_end_s=<s>` (seconds, 6 decimals).
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
pub(crate) fn startup_phase_line(s: &PhaseStats) -> String {
    format!(
        "{STARTUP_TAG} phase={} pe0_s={:.6} min_s={:.6} max_s={:.6} max_pe={} pe0_end_s={:.6}",
        s.name, s.pe0, s.min, s.max, s.max_pe, s.pe0_end
    )
}

/// The first line of the timing output, with the run's shape:
/// `LAMELLAR_UCX_STARTUP phase=config pes=<n> nodes=<m> workers=<k> warmup=<0|1> epoch_start=<s> ucx_tls=<UCX_TLS or default>`.
/// `epoch_start` is PE 0's wall clock (seconds since 1970) when the fabric set-up began, to compare with a launch time.
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
pub(crate) fn startup_config_line(
    pes: usize,
    nodes: usize,
    workers: usize,
    warmup: bool,
    epoch_start: f64,
    tls: Option<&str>,
) -> String {
    format!(
        "{STARTUP_TAG} phase=config pes={pes} nodes={nodes} workers={workers} warmup={} epoch_start={epoch_start:.6} ucx_tls={}",
        u8::from(warmup),
        tls.filter(|t| !t.is_empty()).unwrap_or("default")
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

    #[test]
    fn phase_stats_min_max_and_total() {
        let names = ["a", "b"];
        let per_pe = vec![vec![1.0, 2.0], vec![0.5, 4.0], vec![3.0]];
        let st = phase_stats(&names, &per_pe);
        assert_eq!(st.len(), 3);
        assert_eq!(
            (st[0].pe0, st[0].min, st[0].max, st[0].max_pe),
            (1.0, 0.5, 3.0, 2)
        );
        assert_eq!(st[0].pe0_end, 1.0);
        // PE 2 has no value for `b`: counted as 0
        assert_eq!(
            (st[1].pe0, st[1].min, st[1].max, st[1].max_pe),
            (2.0, 0.0, 4.0, 1)
        );
        assert_eq!(st[1].pe0_end, 3.0);
        assert_eq!(st[2].name, "total");
        assert_eq!(
            (st[2].pe0, st[2].min, st[2].max, st[2].max_pe),
            (3.0, 3.0, 4.5, 1)
        );
        let line = startup_phase_line(&st[1]);
        assert_eq!(
            line,
            "LAMELLAR_UCX_STARTUP phase=b pe0_s=2.000000 min_s=0.000000 max_s=4.000000 max_pe=1 pe0_end_s=3.000000"
        );
    }

    #[test]
    fn startup_config_line_format() {
        assert_eq!(
            startup_config_line(32, 2, 4, false, 12.5, None),
            "LAMELLAR_UCX_STARTUP phase=config pes=32 nodes=2 workers=4 warmup=0 epoch_start=12.500000 ucx_tls=default"
        );
        assert!(
            startup_config_line(1, 1, 1, true, 0.0, Some("rc_x,ud_x"))
                .ends_with("warmup=1 epoch_start=0.000000 ucx_tls=rc_x,ud_x")
        );
    }
}
