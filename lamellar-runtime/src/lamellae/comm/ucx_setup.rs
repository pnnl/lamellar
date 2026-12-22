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

/// UCX-EP2: one lane of a UCX endpoint, from the `lane[i]:` lines of `ucp_ep_print_info`.
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UcxLane {
    /// transport name, e.g. `rc_mlx5`, `dc_mlx5`, `ud_mlx5`, `posix`
    pub(crate) tl: String,
    /// device name, e.g. `mlx5_0:1`
    pub(crate) dev: String,
    /// an RMA bandwidth lane (`rma_bw#k`)
    pub(crate) rma_bw: bool,
    /// an atomic lane (`amo#k`)
    pub(crate) amo: bool,
    /// the active-message lane (`am`)
    pub(crate) am: bool,
}

/// Parses the lane lines of `ucp_ep_print_info` (UCX 1.20 format,
/// `lane[0]:  3:rc_mlx5/mlx5_0:1.0 md[2] -> md[2]/ib/sysdev[255] seg 8192 rma_bw#0 amo#0 am wireup{ud_mlx5/mlx5_0:1}`).
/// Lines that do not parse (the connection-manager lane, other text) are skipped.
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
pub(crate) fn parse_ep_lanes(text: &str) -> Vec<UcxLane> {
    let mut lanes = Vec::new();
    for line in text.lines() {
        let line = line.trim_start_matches('#').trim();
        let Some(rest) = line.strip_prefix("lane[") else {
            continue;
        };
        let Some((_, rest)) = rest.split_once("]:") else {
            continue;
        };
        let mut tokens = rest.split_whitespace();
        // `<rsc index>:<tl>/<dev>.<path index>`
        let Some(rsc) = tokens.next() else { continue };
        let Some((idx, tl_dev)) = rsc.split_once(':') else {
            continue;
        };
        if idx.parse::<u32>().is_err() {
            continue;
        }
        let Some((tl, dev)) = tl_dev.split_once('/') else {
            continue;
        };
        let dev = dev.rsplit_once('.').map_or(dev, |(d, _)| d);
        let mut lane = UcxLane {
            tl: tl.to_string(),
            dev: dev.to_string(),
            rma_bw: false,
            amo: false,
            am: false,
        };
        for t in tokens {
            if t.starts_with("rma_bw#") {
                lane.rma_bw = true;
            } else if t.starts_with("amo#") {
                lane.amo = true;
            } else if t == "am" {
                lane.am = true;
            }
        }
        lanes.push(lane);
    }
    lanes
}

/// Transports that can carry RMA themselves (InfiniBand RC and DC, Cray/HPE GGA, and the on-node ones). UD and TCP cannot:
/// over them UCX emulates RMA with active messages.
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
fn rma_capable(tl: &str) -> bool {
    ["rc_", "dc_", "gga"].iter().any(|p| tl.starts_with(p))
        || [
            "self", "posix", "sysv", "xpmem", "knem", "cma", "cuda_ipc", "rocm_ipc",
        ]
        .contains(&tl)
}

/// UCX-EP2: what is wrong with the lanes UCX chose for a remote peer, if anything: RMA with no RMA-capable lane, and
/// atomics with no atomic lane, both mean UCX emulates them with active messages (`rma_am` / `amo_am` in UCX's info log).
/// Empty when the lanes are fine or could not be read.
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
pub(crate) fn lane_problems(lanes: &[UcxLane]) -> Vec<String> {
    if lanes.is_empty() {
        return Vec::new();
    }
    let am = lanes
        .iter()
        .find(|l| l.am)
        .map_or("the active-message lane".to_string(), |l| {
            format!("{}/{}", l.tl, l.dev)
        });
    let mut out = Vec::new();
    if !lanes.iter().any(|l| l.rma_bw || rma_capable(&l.tl)) {
        out.push(format!(
            "RMA (puts and gets) is emulated with active messages over {am}"
        ));
    } else if let Some(l) = lanes.iter().find(|l| l.rma_bw && l.tl.starts_with("ud_")) {
        out.push(format!("RMA runs over {}/{}", l.tl, l.dev));
    }
    match lanes.iter().find(|l| l.amo) {
        None => out.push(format!(
            "atomics are emulated with active messages over {am}"
        )),
        Some(l) if l.tl.starts_with("ud_") => {
            out.push(format!("atomics run over {}/{}", l.tl, l.dev))
        }
        Some(_) => {}
    }
    out
}

/// UCX-EP2: `LAMELLAR_UCX_LANES peer=<pe> remote=<0|1> rma=<tl/dev,..|am> amo=<tl/dev,..|am> am=<tl/dev> lanes=<tl,..>`:
/// the transports UCX chose from this PE to `peer`. `rma` lists the RMA bandwidth lanes (UCX does not print its
/// short-message RMA lanes), `am` when RMA or atomics are emulated.
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
pub(crate) fn lane_summary_line(peer: usize, remote: bool, lanes: &[UcxLane]) -> String {
    let names = |f: &dyn Fn(&UcxLane) -> bool| {
        let v = lanes
            .iter()
            .filter(|l| f(l))
            .map(|l| format!("{}/{}", l.tl, l.dev))
            .collect::<Vec<_>>();
        if v.is_empty() {
            "none".to_string()
        } else {
            v.join(",")
        }
    };
    let problems = lane_problems(lanes);
    let rma_emul = problems
        .iter()
        .any(|p| p.starts_with("RMA (puts and gets) is emulated"));
    let amo_emul = problems
        .iter()
        .any(|p| p.starts_with("atomics are emulated"));
    let mut tls = lanes.iter().map(|l| l.tl.as_str()).collect::<Vec<_>>();
    tls.dedup();
    format!(
        "LAMELLAR_UCX_LANES peer={peer} remote={} rma={} amo={} am={} lanes={}",
        u8::from(remote),
        if rma_emul {
            "am".to_string()
        } else {
            names(&|l| l.rma_bw)
        },
        if amo_emul {
            "am".to_string()
        } else {
            names(&|l| l.amo)
        },
        names(&|l| l.am),
        if tls.is_empty() {
            "none".to_string()
        } else {
            tls.join(",")
        }
    )
}

/// UCX-EP2: the start-up warning for [`lane_problems`] on the endpoint from `my_pe` to `peer` (a PE on another node).
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
pub(crate) fn lane_warning(
    my_pe: usize,
    peer: usize,
    num_pes: usize,
    problems: &[String],
    summary: &str,
    tls: Option<&str>,
) -> String {
    format!(
        "[LAMELLAR WARNING] ucx backend: from PE {my_pe} to PE {peer} (another node), {}. Emulated operations complete only \
         while the target PE makes progress, so they are much slower than RDMA and can stall behind a busy target. \
         UCX_TLS={}, {num_pes} PEs. Common causes: UCX_TLS limited to RC plus UD (rc_mlx5,ud_mlx5 or rc_x,ud_x) with more \
         than 256 PEs, where UCX treats RC as not scalable and falls back to UD (unset UCX_TLS, add dc_mlx5, or set \
         UCX_RC_MLX5_MAX_NUM_EPS=inf to keep RC); a UD- or TCP-only UCX_TLS; or rc_verbs, which lacks 32-bit atomics. \
         UCX_LOG_LEVEL=info shows the lanes as rma_am/amo_am. Lanes: {summary}",
        problems.join("; "),
        tls.filter(|t| !t.is_empty())
            .map_or("unset".to_string(), |t| format!("'{t}'")),
    )
}

/// UCX-ERR1 (stage 1): the environment variables quoted by [`rdma_error_message`], in order.
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
pub(crate) const RDMA_ERROR_SETTINGS: [&str; 7] = [
    "UCX_TLS",
    "UCX_NET_DEVICES",
    "UCX_DC_MLX5_TIMEOUT",
    "UCX_DC_MLX5_RETRY_COUNT",
    "UCX_RC_MLX5_TIMEOUT",
    "UCX_RC_MLX5_RETRY_COUNT",
    "LAMELLAR_UCX_WORKERS",
];

/// UCX-ERR1 (stage 1): the message for a one-sided operation that UCX completed with an error. `op` names it (`get`,
/// `put`, ...), `pe` is the peer when known (a flush of a worker or an allocation, or a put to several PEs, has none),
/// `worker` the UCX worker when known, `path` says where the error surfaced (`request` or `flush`), `lanes` is the
/// start-up lane summary and `settings` the values of [`RDMA_ERROR_SETTINGS`] (`None` when unset).
#[cfg_attr(not(feature = "enable-ucx"), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn rdma_error_message(
    op: &str,
    my_pe: usize,
    pe: Option<usize>,
    worker: Option<usize>,
    path: &str,
    status: &dyn Display,
    status_debug: &str,
    lanes: &str,
    settings: &[(&str, Option<String>)],
) -> String {
    let mut peer = match pe {
        Some(pe) => format!("with PE {pe}"),
        None => "(peer not known: a flush of every endpoint of a worker, or a put to several PEs)"
            .to_string(),
    };
    if let Some(w) = worker {
        peer.push_str(&format!(" on UCX worker {w}"));
    }
    let settings = settings
        .iter()
        .map(|(k, v)| match v {
            Some(v) => format!("{k}='{v}'"),
            None => format!("{k}=unset"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Lamellar ucx backend: PE {my_pe}: a {op} {peer} failed in UCX ({path}): {status} ({status_debug}). The endpoint \
         is now failed, and every later operation on it would fail too, so this PE ends the job here (one message instead \
         of a panic on every thread). A timeout or \"Transport retry count exceeded\" (UCX's log above) means a peer did \
         not acknowledge within UCX's transport timeout times its retry count: congestion on a shared fabric, or a node or \
         link problem; the same peer or node failing again points at the node. Transport at start-up: {lanes}. Settings: \
         {settings}. To try: a larger UCX_DC_MLX5_TIMEOUT or UCX_RC_MLX5_TIMEOUT (default 1 s; the retry count is already at \
         its maximum of 7), and LAMELLAR_UCX_WORKERS=1 (fewer endpoints)."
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

    const RC_INFO: &str = "#\n# UCP endpoint \n#\n#               peer: <no debug data>\n\
#                 lane[0]:  3:rc_mlx5/mlx5_0:1.0 md[2]          -> md[2]/ib/sysdev[255] seg 8192 rma_bw#0 amo#0 am wireup{ud_mlx5/mlx5_0:1}\n\
#                 lane[1]: 12:posix/memory.0 md[0]          -> md[0]/posix/sysdev[255] seg 0 rma_bw#1\n\
#\n";

    #[test]
    fn rc_lanes_are_fine() {
        let lanes = parse_ep_lanes(RC_INFO);
        assert_eq!(lanes.len(), 2);
        assert_eq!(lanes[0].tl, "rc_mlx5");
        assert_eq!(lanes[0].dev, "mlx5_0:1");
        assert!(lanes[0].rma_bw && lanes[0].amo && lanes[0].am);
        assert_eq!(lanes[1].tl, "posix");
        assert!(lanes[1].rma_bw && !lanes[1].amo && !lanes[1].am);
        assert!(lane_problems(&lanes).is_empty());
        assert_eq!(
            lane_summary_line(5, true, &lanes),
            "LAMELLAR_UCX_LANES peer=5 remote=1 rma=rc_mlx5/mlx5_0:1,posix/memory amo=rc_mlx5/mlx5_0:1 am=rc_mlx5/mlx5_0:1 lanes=rc_mlx5,posix"
        );
    }

    #[test]
    fn ud_only_lanes_are_emulated() {
        let info = "#                 lane[0]:  5:ud_mlx5/mlx5_0:1.0 md[2]          -> md[2]/ib/sysdev[255] seg 4096 am wireup\n";
        let lanes = parse_ep_lanes(info);
        assert_eq!(lanes.len(), 1);
        let p = lane_problems(&lanes);
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p[0].starts_with(
            "RMA (puts and gets) is emulated with active messages over ud_mlx5/mlx5_0:1"
        ));
        assert!(p[1].starts_with("atomics are emulated"));
        let line = lane_summary_line(16, true, &lanes);
        assert_eq!(
            line,
            "LAMELLAR_UCX_LANES peer=16 remote=1 rma=am amo=am am=ud_mlx5/mlx5_0:1 lanes=ud_mlx5"
        );
        let w = lane_warning(0, 16, 1024, &p, &line, Some("rc_mlx5,ud_mlx5"));
        assert!(
            w.starts_with("[LAMELLAR WARNING] ucx backend: from PE 0 to PE 16 (another node), RMA"),
            "{w}"
        );
        assert!(w.contains("UCX_TLS='rc_mlx5,ud_mlx5', 1024 PEs"), "{w}");
        assert!(w.ends_with(&line), "{w}");
        assert!(!w.contains("  "), "double space in {w}");
    }

    #[test]
    fn rc_verbs_atomics_are_emulated() {
        // rc_verbs carries RMA but not the 32-bit atomics Lamellar asks for: no amo lane
        let info = "#                 lane[0]:  1:rc_verbs/mlx5_0:1.0 md[1]  -> md[1]/ib/sysdev[255] seg 8192 rma_bw#0 am wireup{ud_verbs/mlx5_0:1}\n";
        let p = lane_problems(&parse_ep_lanes(info));
        assert_eq!(
            p,
            vec!["atomics are emulated with active messages over rc_verbs/mlx5_0:1".to_string()]
        );
    }

    #[test]
    fn unparsable_text_gives_no_lanes() {
        assert!(parse_ep_lanes("# UCP endpoint\n#  lane[0]: cm rdmacm\n").is_empty());
        assert!(lane_problems(&[]).is_empty());
    }

    #[test]
    fn rdma_error_names_peer_status_lanes_and_settings() {
        let m = rdma_error_message(
            "get",
            3,
            Some(700),
            None,
            "request",
            &"Endpoint timeout",
            "EndpointTimeout",
            "LAMELLAR_UCX_LANES peer=16 remote=1 rma=dc_mlx5/mlx5_0:1 amo=dc_mlx5/mlx5_0:1 am=dc_mlx5/mlx5_0:1 lanes=dc_mlx5",
            &[
                ("UCX_TLS", None),
                ("UCX_DC_MLX5_TIMEOUT", Some("4s".to_string())),
            ],
        );
        assert!(
            m.starts_with("Lamellar ucx backend: PE 3: a get with PE 700 failed in UCX (request): Endpoint timeout (EndpointTimeout)."),
            "{m}"
        );
        assert!(
            m.contains("Transport at start-up: LAMELLAR_UCX_LANES peer=16"),
            "{m}"
        );
        assert!(
            m.contains("Settings: UCX_TLS=unset, UCX_DC_MLX5_TIMEOUT='4s'."),
            "{m}"
        );
        assert!(!m.contains("  "), "double space in {m}");
        let m = rdma_error_message("flush", 0, None, Some(2), "flush", &"x", "X", "none", &[]);
        assert!(m.contains("a flush (peer not known"), "{m}");
        assert!(
            m.contains("several PEs) on UCX worker 2 failed in UCX (flush)"),
            "{m}"
        );
    }
}
