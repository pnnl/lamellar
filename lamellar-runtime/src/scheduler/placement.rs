//! Which cores the executor threads of a PE run on.
//!
//! A launcher that binds each PE to its own cores (`prterun --bind-to core`, `srun --cpu-bind=cores`) already decides this: the
//! process may only run on those cores, and the executor spreads its threads over them. A launcher that does not bind (a plain
//! `srun`, `mpirun --bind-to none`, a bare shell loop) leaves every PE on the node with the whole node's cores. Pinning thread
//! `i` to the `i`-th allowed core then puts every PE's threads on the same first few cores, and the PEs starve each other
//! (16 PEs with 4 threads each on one node: 4 cores shared by 64 busy threads, 60 to 200 times slower).
//!
//! So when the PE can see every core the job has and other PEs share the node, it takes its own slice of them: PE `r` of `n` on
//! the node gets the `r`-th `1/n` of the allowed cores. Nothing is assumed about how the user launched the job.
//!
//! On the network backends the node's cores are first rotated so that PE 0's slice starts at the NUMA domain of the network adapter
//! (read from `/sys/class/infiniband/*/device/numa_node`; `LAMELLAR_NIC_NUMA=<n>` names it instead), not at core 0, which can be on
//! the far socket. That is the default (`LAMELLAR_NIC_NEAR=rotate`); the single-node backends have no adapter and keep the plain
//! split, and `LAMELLAR_NIC_NEAR=0` restores the plain split everywhere. The other values, below, are for experiments.
//!
//! A PE that is alone on its node (an unbound launch, one PE per node) is not left to wander over every core of the node: on the
//! network backends it is confined to the NUMA domain of the adapter, plus the next-nearest domains only if its executor has more
//! threads than that domain has cores (see [`lone_share`]). Its helper threads (PMIx, UCX, libfabric progress threads) get the same
//! mask, so the PE no longer migrates across sockets and its memory is first-touched next to the adapter.

use core_affinity::CoreId;
use std::sync::OnceLock;

static NODE_PES: OnceLock<Vec<usize>> = OnceLock::new();
static SINGLE_NODE_BACKEND: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The backend keeps every PE on one node and has no network adapter, so the NIC-aware default placement does not apply.
pub(crate) fn record_single_node_backend() {
    SINGLE_NODE_BACKEND.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Records which PEs share this node (world PE ids, any order). The backends call this once PMI (or the launcher environment)
/// has told them; the first call wins.
pub(crate) fn record_node_pes(mut pes: Vec<usize>) {
    pes.sort_unstable();
    pes.dedup();
    let _ = NODE_PES.set(pes);
}

/// Asks the process manager which PEs share this node and records them (see `record_node_pes`). Done once by the world builder for
/// every network backend, before the backend starts any threads of its own, through the process's one PMI session
/// (`crate::pmi_session`), which the backends then share. If the process manager cannot be reached the peers stay unknown, and
/// `must_not_pin` keeps unbound PEs from piling onto the same cores.
///
/// Returns this PE's own rank from the same PMI session, so the caller can place the process before the backend allocates anything.
#[cfg(feature = "pmi")]
pub(crate) fn record_node_pes_from_pmi() -> Option<usize> {
    match crate::pmi_session::get() {
        Ok(pmi) => {
            record_node_pes(pmi.ranks_on_node(pmi.node()).into_iter().collect());
            Some(pmi.rank())
        }
        Err(error) => {
            tracing::warn!(
                "placement: could not ask the process manager which PEs share this node (PMI error {})",
                error.c_err()
            );
            None
        }
    }
}

/// Without the `pmi` feature there is no process manager to ask: the node's PEs stay unknown.
#[cfg(not(feature = "pmi"))]
pub(crate) fn record_node_pes_from_pmi() -> Option<usize> {
    None
}

/// The PEs on this node and this PE's own rank, from the environment `srun` gives each task: `SLURM_GTIDS` lists the global ids of the
/// tasks on the node and `SLURM_PROCID` is this task's id. `None` unless they parse and `procid` is one of the listed tasks.
fn parse_slurm_node_pes(gtids: &str, procid: &str) -> Option<(Vec<usize>, usize)> {
    let me: usize = procid.trim().parse().ok()?;
    let pes: Vec<usize> = gtids
        .split(',')
        .map(|s| s.trim().parse::<usize>())
        .collect::<Result<_, _>>()
        .ok()?;
    pes.contains(&me).then_some((pes, me))
}

/// Which PEs share this node, read from the environment `srun` set up instead of asked of a process manager. Used when the PMI session
/// is not used (a backend that has a PMI client of its own, which the session would collide with) or cannot be reached.
///
/// Only for a task started by `srun` itself: the tasks of a `prterun` or `mpirun` job run under a PMIx rank, and their `SLURM_*`
/// variables (when present) belong to the launcher's daemons, not to them.
///
/// Returns this PE's own rank, like `record_node_pes_from_pmi`.
pub(crate) fn record_node_pes_from_slurm() -> Option<usize> {
    const OTHER_LAUNCHERS: [&str; 3] = ["PMIX_RANK", "OMPI_COMM_WORLD_RANK", "FLUX_TASK_RANK"];
    if OTHER_LAUNCHERS
        .iter()
        .any(|v| std::env::var_os(v).is_some())
        || !hpc_launch_in_slurm_step()
    {
        return None;
    }
    let gtids = std::env::var("SLURM_GTIDS").ok()?;
    let procid = std::env::var("SLURM_PROCID").ok()?;
    let (pes, me) = parse_slurm_node_pes(&gtids, &procid)?;
    record_node_pes(pes);
    Some(me)
}

/// Whether this process is a task of a multi-task `srun` step (see `hpc_launch::in_slurm_step`).
fn hpc_launch_in_slurm_step() -> bool {
    #[cfg(any(
        feature = "enable-lamellar-main",
        feature = "enable-lamellar-main-srun"
    ))]
    {
        crate::in_slurm_step()
    }
    #[cfg(not(any(
        feature = "enable-lamellar-main",
        feature = "enable-lamellar-main-srun"
    )))]
    {
        std::env::var_os("SLURM_STEP_ID").is_some()
            && std::env::var("SLURM_NTASKS")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .is_some_and(|n| n > 1)
    }
}

/// This PE's rank among the PEs on its node, and how many PEs the node has. `(0, 1)` when nothing was recorded.
fn node_rank_and_size(my_pe: usize) -> (usize, usize) {
    match NODE_PES.get() {
        Some(pes) => match pes.iter().position(|pe| *pe == my_pe) {
            Some(rank) => (rank, pes.len()),
            None => (0, 1),
        },
        None => (0, 1),
    }
}

/// Whether other PEs share this PE's node.
pub(crate) fn shares_node(my_pe: usize) -> bool {
    node_rank_and_size(my_pe).1 > 1
}

/// The number of cores the job owns on this node: Slurm's `SLURM_CPUS_ON_NODE` inside an allocation, otherwise the online cores.
fn job_cores(allowed: usize) -> usize {
    if let Some(n) = std::env::var("SLURM_CPUS_ON_NODE").ok().and_then(|v| {
        v.split(['(', ','])
            .next()
            .and_then(|s| s.trim().parse::<usize>().ok())
    }) {
        return n;
    }
    // SAFETY: sysconf has no preconditions.
    let online = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if online > 0 { online as usize } else { allowed }
}

/// The cores `rank` of `size` PEs sharing a node should use, out of the process's `allowed` cores (see the module docs).
///
/// * A PE alone on its node, or one the launcher already confined to fewer cores than the job owns, keeps its allowed set.
/// * Otherwise the allowed cores are divided evenly: `rank` gets the `rank`-th block of `allowed.len() / size` cores.
/// * With more PEs than cores nobody can have a core of their own, so the result is empty and threads are left to the OS.
pub(crate) fn core_slice(
    allowed: &[usize],
    rank: usize,
    size: usize,
    job_cores: usize,
) -> Vec<usize> {
    if size <= 1 || allowed.len() < job_cores {
        return allowed.to_vec();
    }
    let share = allowed.len() / size;
    if share == 0 || rank >= size {
        return Vec::new();
    }
    allowed[rank * share..(rank + 1) * share].to_vec()
}

// ---- NIC-near placement (opt-in) --------------------------------------------------------------------------------------------
//
// With `LAMELLAR_NIC_NEAR=1` the PEs of a node take the cores closest to the network adapter first instead of the first cores
// of the node: PE `r` of `n` gets the `r`-th block of `width` cores (`width` = executor threads per PE) of the node's cores
// ordered by NUMA distance from the adapter's NUMA node. Fewer PEs than cores then all sit next to the NIC; only a node that is
// more than full of near cores spills onto far ones. The launcher must leave the PEs unbound (`--bind-to none`): a PE the
// launcher already confined to fewer cores than the job owns keeps those cores (see `core_slice`).
// `LAMELLAR_NIC_NUMA=<n>` names the adapter's NUMA node instead of reading `/sys/class/infiniband/*/device/numa_node`.

/// How the cores nearest the adapter are handed out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NicNear {
    /// consecutive cores, nearest NUMA domain first (`LAMELLAR_NIC_NEAR=1`, `domain`)
    Domain,
    /// the adapter's socket only, one core from each NUMA domain in turn, so neighbouring PEs do not share an L3 slice or memory
    /// controller (`LAMELLAR_NIC_NEAR=spread`)
    Spread,
    /// the whole node, one core from each NUMA domain in turn, alternating between the adapter's socket (nearest domain first) and
    /// the other socket, so neighbouring PEs share neither an L3 slice, a memory controller nor a socket (`LAMELLAR_NIC_NEAR=spread-node`)
    SpreadNode,
    /// the even split of the whole node (each PE a block of consecutive cores), with the node's cores rotated so that PE 0's block
    /// starts at the adapter's NUMA domain instead of at core 0 (`LAMELLAR_NIC_NEAR=rotate`, the default on the network backends)
    Rotate,
}

fn nic_near_mode() -> Option<NicNear> {
    match std::env::var("LAMELLAR_NIC_NEAR").as_deref() {
        Ok("1") | Ok("true") | Ok("on") | Ok("yes") | Ok("domain") => Some(NicNear::Domain),
        Ok("spread") => Some(NicNear::Spread),
        Ok("spread-node") => Some(NicNear::SpreadNode),
        Ok("rotate") => Some(NicNear::Rotate),
        Ok("0") | Ok("false") | Ok("off") | Ok("no") | Ok("none") => None,
        // unset: the default, `rotate`, on the backends that have a network adapter to be near
        _ => (!SINGLE_NODE_BACKEND.load(std::sync::atomic::Ordering::Relaxed))
            .then_some(NicNear::Rotate),
    }
}

/// `allowed` (sorted core ids) rotated so that it starts at the first core that is in `first_domain`; unchanged when no core is.
pub(crate) fn rotate_to_domain(allowed: &[usize], first_domain: &[usize]) -> Vec<usize> {
    match allowed.iter().position(|c| first_domain.contains(c)) {
        Some(at) => {
            let mut rotated = allowed.to_vec();
            rotated.rotate_left(at);
            rotated
        }
        None => allowed.to_vec(),
    }
}

/// The allowed cores in node order, rotated to start at the adapter's own NUMA domain. `None` when the topology cannot be read.
fn cores_rotated_to_nic(allowed: &[usize]) -> Option<Vec<usize>> {
    let nic = nic_numa_node()?;
    let domain = parse_cpulist(&read_sys(&format!(
        "/sys/devices/system/node/node{nic}/cpulist"
    ))?);
    (!domain.is_empty()).then(|| rotate_to_domain(allowed, &domain))
}

fn nic_near_enabled() -> bool {
    nic_near_mode().is_some()
}

/// Orders `per_node` (the allowed cores of each NUMA node, nearest node first, with that node's distance) for `Spread`: nodes
/// closer than the farthest distance class form the adapter's socket; one core from each of them in turn, then the far nodes in order.
pub(crate) fn spread_order(per_node: &[(usize, Vec<usize>)]) -> Vec<usize> {
    let far = per_node.iter().map(|(d, _)| *d).max().unwrap_or(0);
    let near: Vec<&Vec<usize>> = per_node
        .iter()
        .filter(|(d, _)| *d < far)
        .map(|(_, c)| c)
        .collect();
    let mut order = Vec::new();
    let depth = near.iter().map(|c| c.len()).max().unwrap_or(0);
    for k in 0..depth {
        for cores in &near {
            if let Some(c) = cores.get(k) {
                order.push(*c);
            }
        }
    }
    for (d, cores) in per_node {
        if *d >= far {
            order.extend(cores.iter().copied());
        }
    }
    order
}

/// Orders `per_node` for `SpreadNode`: one core from every NUMA domain of the node in turn, alternating between the adapter's socket
/// (domains closer than the farthest distance class, nearest first) and the other socket, so PEs spread over both sockets and all
/// memory controllers.
pub(crate) fn spread_order_node(per_node: &[(usize, Vec<usize>)]) -> Vec<usize> {
    let far = per_node.iter().map(|(d, _)| *d).max().unwrap_or(0);
    let near: Vec<&Vec<usize>> = per_node
        .iter()
        .filter(|(d, _)| *d < far)
        .map(|(_, c)| c)
        .collect();
    let other: Vec<&Vec<usize>> = per_node
        .iter()
        .filter(|(d, _)| *d >= far)
        .map(|(_, c)| c)
        .collect();
    // interleave the two groups domain by domain: near0, other0, near1, other1, ...
    let mut domains: Vec<&Vec<usize>> = Vec::new();
    for i in 0..near.len().max(other.len()) {
        if let Some(c) = near.get(i) {
            domains.push(c);
        }
        if let Some(c) = other.get(i) {
            domains.push(c);
        }
    }
    let depth = domains.iter().map(|c| c.len()).max().unwrap_or(0);
    let mut order = Vec::new();
    for k in 0..depth {
        for cores in &domains {
            if let Some(c) = cores.get(k) {
                order.push(*c);
            }
        }
    }
    order
}

/// Parses a kernel cpu list such as `0-3,8,10-11`.
pub(crate) fn parse_cpulist(list: &str) -> Vec<usize> {
    let mut cores = Vec::new();
    for part in list.trim().split(',').filter(|p| !p.trim().is_empty()) {
        match part.trim().split_once('-') {
            Some((lo, hi)) => {
                if let (Ok(lo), Ok(hi)) = (lo.trim().parse::<usize>(), hi.trim().parse::<usize>()) {
                    cores.extend(lo..=hi);
                }
            }
            None => {
                if let Ok(c) = part.trim().parse::<usize>() {
                    cores.push(c);
                }
            }
        }
    }
    cores
}

/// NUMA nodes ordered nearest first from `nic` by the kernel's distance row (ties by node number). `distances[m]` is the
/// distance from `nic` to node `m`.
pub(crate) fn numa_nodes_by_distance(distances: &[usize]) -> Vec<usize> {
    let mut nodes: Vec<usize> = (0..distances.len()).collect();
    nodes.sort_by_key(|&m| (distances[m], m));
    nodes
}

/// The cores of a PE that is alone on its node: the NUMA domain nearest the adapter and, only while the executor's `threads` do not
/// fit in the cores gathered so far, the next-nearest domains. `domains` is nearest first; domains without an allowed core are
/// skipped. Empty when there is no core at all.
pub(crate) fn lone_share(domains: &[Vec<usize>], threads: usize) -> Vec<usize> {
    let mut cores: Vec<usize> = Vec::new();
    for domain in domains.iter().filter(|d| !d.is_empty()) {
        if !cores.is_empty() && cores.len() >= threads {
            break;
        }
        cores.extend_from_slice(domain);
    }
    cores
}

/// The `rank`-th block of `width` cores out of `ranked` (nearest first); empty when the node has no such block.
pub(crate) fn near_slice(ranked: &[usize], rank: usize, width: usize) -> Vec<usize> {
    let width = width.max(1);
    let start = rank * width;
    if start >= ranked.len() {
        return Vec::new();
    }
    ranked[start..ranked.len().min(start + width)].to_vec()
}

fn read_sys(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// The NUMA node of the first network adapter that reports one.
fn nic_numa_node() -> Option<usize> {
    if let Some(n) = std::env::var("LAMELLAR_NIC_NUMA")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        return Some(n);
    }
    let mut devices: Vec<_> = std::fs::read_dir("/sys/class/infiniband")
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    devices.sort();
    devices.into_iter().find_map(|d| {
        read_sys(&format!("{}/device/numa_node", d.display()))
            .and_then(|s| s.trim().parse::<i64>().ok())
            .filter(|n| *n >= 0)
            .map(|n| n as usize)
    })
}

/// The allowed cores of each NUMA node, nearest the adapter first (with each node's distance). `None` when the topology cannot be read.
fn domains_nearest_nic(allowed: &[usize]) -> Option<Vec<(usize, Vec<usize>)>> {
    let nic = nic_numa_node()?;
    let distances: Vec<usize> = read_sys(&format!("/sys/devices/system/node/node{nic}/distance"))?
        .split_whitespace()
        .filter_map(|d| d.parse().ok())
        .collect();
    if distances.is_empty() {
        return None;
    }
    let mut per_node: Vec<(usize, Vec<usize>)> = Vec::new();
    for node in numa_nodes_by_distance(&distances) {
        if let Some(list) = read_sys(&format!("/sys/devices/system/node/node{node}/cpulist")) {
            per_node.push((
                distances[node],
                parse_cpulist(&list)
                    .into_iter()
                    .filter(|c| allowed.contains(c))
                    .collect(),
            ));
        }
    }
    (!per_node.is_empty()).then_some(per_node)
}

/// The allowed cores ordered by distance from the adapter (its own NUMA node first). `None` when the topology cannot be read.
fn cores_nearest_nic(allowed: &[usize]) -> Option<Vec<usize>> {
    let per_node = domains_nearest_nic(allowed)?;
    let ranked: Vec<usize> = if nic_near_mode() == Some(NicNear::Spread) {
        spread_order(&per_node)
    } else if nic_near_mode() == Some(NicNear::SpreadNode) {
        spread_order_node(&per_node)
    } else {
        per_node.into_iter().flat_map(|(_, c)| c).collect()
    };
    (!ranked.is_empty()).then_some(ranked)
}

/// Executor threads per PE (the width of a PE's block of cores): the count the world builder decided, or before it did the count
/// asked for (an explicit `LAMELLAR_THREADS` / `set_num_threads`, else the machine's cores), see `crate::env_var::threads`.
fn threads_per_pe() -> usize {
    let cfg = crate::config();
    if cfg.executor == "single_thread" {
        1
    } else {
        crate::env_var::threads().max(1)
    }
}

// ---- placement report (diagnostic) ---------------------------------------------------------------------------------------------
//
// `LAMELLAR_PLACEMENT_REPORT=1` prints, on stderr, what placement actually did: the decision of `core_ids_for` / the executor pin, and for every thread of
// the process (executor workers, progress/runtime helper threads) the cores it may run on (`Cpus_allowed_list` = launcher binding plus any thread pin) and
// the core it last ran on. One dump when the world is built and one 3 s later, when all runtime threads exist.

fn report_enabled() -> bool {
    std::env::var_os("LAMELLAR_PLACEMENT_REPORT").is_some()
}

/// A core list as the kernel prints it (`0-3,8`).
pub(crate) fn cores_text(cores: &[usize]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < cores.len() {
        let mut j = i;
        while j + 1 < cores.len() && cores[j + 1] == cores[j] + 1 {
            j += 1;
        }
        if !out.is_empty() {
            out.push(',');
        }
        if j == i {
            out.push_str(&cores[i].to_string())
        } else {
            out.push_str(&format!("{}-{}", cores[i], cores[j]))
        }
        i = j + 1;
    }
    out
}

/// Prints one line per thread of this process. `label` says when the dump was taken.
pub(crate) fn report_threads(my_pe: usize, label: &str) {
    if !report_enabled() {
        return;
    }
    let (rank, size) = node_rank_and_size(my_pe);
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let mut threads: Vec<(u64, String, String, String)> = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/proc/self/task") {
        for entry in dir.flatten() {
            let tid: u64 = entry.file_name().to_string_lossy().parse().unwrap_or(0);
            let path = entry.path();
            let comm = std::fs::read_to_string(path.join("comm"))
                .unwrap_or_default()
                .trim()
                .to_string();
            if comm == "placement-report" {
                continue;
            }
            let status = std::fs::read_to_string(path.join("status")).unwrap_or_default();
            let allowed = status
                .lines()
                .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
                .unwrap_or("?")
                .trim()
                .to_string();
            // field 39 of /proc/<pid>/task/<tid>/stat is the core the thread last ran on (comm may contain spaces, so count after the closing paren)
            let stat = std::fs::read_to_string(path.join("stat")).unwrap_or_default();
            let last = stat
                .rsplit_once(')')
                .map(|(_, rest)| rest.split_whitespace().nth(36).unwrap_or("?").to_string())
                .unwrap_or_else(|| "?".into());
            threads.push((tid, comm, allowed, last));
        }
    }
    threads.sort();
    eprintln!(
        "PLACEMENT pe={my_pe} host={} node_rank={rank}/{size} nic_near={:?} when={label} threads={}",
        host.trim(),
        nic_near_mode(),
        threads.len()
    );
    for (tid, comm, allowed, last) in threads {
        eprintln!("PLACEMENT pe={my_pe} tid={tid} name={comm} allowed={allowed} last_core={last}");
    }
}

/// Second dump after a short delay, from a helper thread that only reads /proc.
pub(crate) fn report_threads_later(my_pe: usize) {
    if report_enabled() {
        let _ = std::thread::Builder::new()
            .name("placement-report".into())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(3));
                report_threads(my_pe, "after 3s");
            });
    }
}

/// Whether placement has nothing safe to do: the node's PEs are unknown (so every PE would take the same cores) and the launcher
/// did not already confine this PE to its own cores.
pub(crate) fn must_not_pin(peers_known: bool, allowed: usize, job: usize) -> bool {
    !peers_known && allowed >= job
}

/// The cores this PE's executor threads should spread over (thread `i` uses entry `i % len`). Empty: do not pin.
pub(crate) fn core_ids_for(my_pe: usize) -> Vec<CoreId> {
    share_cores(my_pe, report_enabled())
        .into_iter()
        .map(|id| CoreId { id })
        .collect()
}

/// The cores the process may run on (`sched_getaffinity`, which includes a launcher binding and a cgroup cpuset).
fn allowed_cores() -> Vec<usize> {
    core_affinity::get_core_ids()
        .unwrap_or_default()
        .into_iter()
        .map(|c| c.id)
        .collect()
}

/// The decision of `core_ids_for`; `report` prints it (`LAMELLAR_PLACEMENT_REPORT`).
fn share_cores(my_pe: usize, report: bool) -> Vec<usize> {
    let allowed = allowed_cores();
    if allowed.is_empty() {
        return Vec::new();
    }
    let (rank, size) = node_rank_and_size(my_pe);
    let job = job_cores(allowed.len());
    // A backend that never said which PEs share the node (`record_node_pes`) leaves every PE believing it is alone, and an unbound
    // PE alone on its node takes all the cores: all the PEs of a node would then pin to the same few. Leave such PEs to the OS.
    if must_not_pin(NODE_PES.get().is_some(), allowed.len(), job) {
        if report {
            eprintln!(
                "PLACEMENT pe={my_pe} decision: policy=node peers unknown (not pinning) allowed({})={} job_cores={job}",
                allowed.len(),
                cores_text(&allowed)
            );
        }
        return Vec::new();
    }
    // A PE alone on its node and not confined by its launcher: the adapter's NUMA domain, not the whole node (see `lone_share`).
    let lone_pe_share: Option<Vec<usize>> =
        if size <= 1 && allowed.len() >= job && nic_near_mode() == Some(NicNear::Rotate) {
            domains_nearest_nic(&allowed)
                .map(|per_node| {
                    lone_share(
                        &per_node.into_iter().map(|(_, c)| c).collect::<Vec<_>>(),
                        threads_per_pe(),
                    )
                })
                .filter(|share| !share.is_empty())
        } else {
            None
        };
    // a PE the launcher confined to fewer cores than the job owns keeps them, NIC-near or not
    let (policy, chosen): (&str, Vec<usize>) = if let Some(share) = lone_pe_share {
        (
            "nic-domain (a PE alone on its node: the adapter's NUMA domain, more only if the executor needs it)",
            share,
        )
    } else if nic_near_mode() == Some(NicNear::Rotate) && allowed.len() >= job {
        match cores_rotated_to_nic(&allowed) {
            Some(rotated) => (
                "nic-rotate (even split starting at the adapter's NUMA domain)",
                core_slice(&rotated, rank, size, job),
            ),
            None => (
                "nic-rotate (topology unreadable, even split)",
                core_slice(&allowed, rank, size, job),
            ),
        }
    } else if nic_near_enabled() && allowed.len() >= job && nic_near_mode() != Some(NicNear::Rotate)
    {
        match cores_nearest_nic(&allowed) {
            Some(ranked) => ("nic-near", near_slice(&ranked, rank, threads_per_pe())),
            None => (
                "nic-near (topology unreadable, even split)",
                core_slice(&allowed, rank, size, job),
            ),
        }
    } else if size > 1 && allowed.len() < job {
        ("launcher-bound (keeps its allowed cores)", allowed.clone())
    } else {
        (
            "even split of the allowed cores",
            core_slice(&allowed, rank, size, job),
        )
    };
    if report {
        eprintln!(
            "PLACEMENT pe={my_pe} decision: policy={policy} node_rank={rank}/{size} allowed({})={} job_cores={job} threads_per_pe={} -> executor cores {}",
            allowed.len(),
            cores_text(&allowed),
            threads_per_pe(),
            cores_text(&chosen)
        );
    }
    chosen
}

/// Pins the calling thread to the first core of this PE's share when other PEs use the node (always with the NIC-near modes that
/// hand out cores one by one, so that a lone PE also sits next to the adapter). A PE alone on its node is otherwise left to the OS
/// scheduler, and so is a lone PE with `rotate`: its share is the whole node, and pinning its main thread to one core would pin
/// every helper thread it spawns afterwards (the PMIx, UCX and async-io threads inherit the mask) to that same core.
pub(crate) fn pin_current_thread_if_shared(my_pe: usize) {
    let pins_lone_pe = nic_near_enabled() && nic_near_mode() != Some(NicNear::Rotate);
    if !shares_node(my_pe) && !pins_lone_pe {
        return;
    }
    if let Some(core) = core_ids_for(my_pe).first() {
        core_affinity::set_for_current(*core);
    }
}

/// Confines every thread the process has so far to this PE's share of the node (the cores `core_ids_for` hands out).
///
/// The process manager and the network libraries start helper threads while the fabric is brought up (PMIx, UCX and libfabric
/// progress threads, ...), before the executor pins anything. An unbound PE's helpers would otherwise keep the mask of the whole node
/// and wander over the cores of the other PEs. Giving them the PE's share is what a launcher binding does, with the runtime's own
/// split of the node. The executor threads are pinned to individual cores of the share afterwards, and a thread started later
/// inherits the mask of the thread that starts it.
///
/// Does nothing when placement has nothing safe to do (`core_ids_for` is empty), and a PE the launcher already confined keeps the
/// cores it was given.
#[cfg(target_os = "linux")]
pub(crate) fn bind_existing_threads_to_share(my_pe: usize) {
    // the launcher's binding, before this function changes it (the layout warning compares with it)
    let _ = launcher_allowed_cores();
    let share = core_ids_for(my_pe);
    if share.is_empty() {
        return;
    }
    // SAFETY: an all-zero cpu_set_t is the empty set; CPU_SET only writes inside it, for ids below CPU_SETSIZE.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for core in &share {
        if core.id < libc::CPU_SETSIZE as usize {
            // SAFETY: `set` is a valid cpu_set_t and `core.id < CPU_SETSIZE` (checked), so the bit is inside it.
            unsafe { libc::CPU_SET(core.id, &mut set) };
        }
    }
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else {
        return;
    };
    for entry in dir.flatten() {
        if let Ok(tid) = entry.file_name().to_string_lossy().parse::<libc::pid_t>() {
            // SAFETY: `set` is a valid cpu_set_t of the size passed; a failing call (a thread that just exited) is ignored.
            unsafe {
                libc::sched_setaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &set);
            }
        }
    }
    report_threads(my_pe, "helper threads bound to the PE's share");
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn bind_existing_threads_to_share(_my_pe: usize) {}

// ---- launcher bindings that make a PE's threads compete (PLACE-BIND1) -------------------------------------------------------------
//
// A PE the launcher confined to fewer cores than the job owns keeps that set (`core_slice`), so a launcher binding that is too small
// for the PE's threads, or that other PEs of the node share, makes the threads compete: a plain `prterun --np N --host ...` binds each
// rank to one core, and `prterun --map-by ppr:N:node` without `--bind-to` puts several ranks of a node on the same few cores. The
// world builder warns about both, once per node (`launcher_binding_problem`).
//
// Whether other PEs share this PE's cores is read from the node's own process table, not exchanged over the network: the PEs of a
// node that one launcher started are children of the same launcher daemon (`prted`, `slurmstepd`, `hydra_pmi_proxy`, or `prterun`
// itself) and run the same executable, so their bindings are in `/proc/<pid>/task/*/status`. That costs no collective and works on
// every backend (rofi_c without `rofi-pmix` has no PMI session to exchange over). When no sibling can be found (another launcher
// layout, a restricted `/proc`), the node's PE count gives an estimate instead: `pes × cores > the node's cores` means some PEs
// must share.

static LAUNCHER_ALLOWED: OnceLock<Vec<usize>> = OnceLock::new();

/// The cores the launcher (and the cgroup cpuset) allowed this process, before placement rebinds anything: recorded on the first
/// call, which the world builder makes before it places the process (`bind_existing_threads_to_share` makes it too).
pub(crate) fn launcher_allowed_cores() -> Vec<usize> {
    LAUNCHER_ALLOWED.get_or_init(allowed_cores).clone()
}

/// How a launcher binding makes this node's PEs compete for cores (see [`binding_problem`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BindingProblem {
    /// the cores of the binding the warning is about: this PE's, or (`own == false`) another PE's of the node
    pub(crate) cores: Vec<usize>,
    /// whether `cores` is this PE's binding
    pub(crate) own: bool,
    /// how many other PEs of the node have a binding that overlaps `cores` (0: none known)
    pub(crate) shared_with: usize,
    /// the other PEs' bindings could not be read; `shared_with` is the estimate `pes × cores > the node's cores` (PEs on node - 1)
    pub(crate) estimated: bool,
    /// the PE runs more threads than `cores` (only for `own`)
    pub(crate) too_few: bool,
    /// executor threads of this PE (main thread included)
    pub(crate) threads: usize,
}

fn overlaps(a: &[usize], b: &[usize]) -> bool {
    a.iter().any(|c| b.contains(c))
}

/// Whether a launcher binding makes this PE's threads compete (PLACE-BIND1): `own` is this PE's launcher binding (sorted core ids),
/// `others` the bindings of the other PEs of the node when they could be read (`None`: unknown), `pes_on_node` how many PEs the node
/// has (1 when unknown), `threads` this PE's executor threads and `job_cores` the cores the job owns on the node.
///
/// Only a launcher-bound PE (fewer allowed cores than the job owns) can have a problem: an unbound PE gets its own slice of the node
/// from placement. It has one when it runs more threads than its cores, or when its cores overlap another PE's. When this PE's cores
/// are its own but two other PEs' overlap, the problem is reported for the first of those (this PE prints for the whole node).
pub(crate) fn binding_problem(
    own: &[usize],
    others: Option<&[Vec<usize>]>,
    pes_on_node: usize,
    threads: usize,
    job_cores: usize,
) -> Option<BindingProblem> {
    if own.is_empty() || own.len() >= job_cores {
        return None;
    }
    let too_few = threads > own.len();
    // an unbound PE (one that sees the job's cores) is not a binding: placement gives it its own slice
    let bound: Option<Vec<&Vec<usize>>> = others.map(|o| {
        o.iter()
            .filter(|c| !c.is_empty() && c.len() < job_cores)
            .collect()
    });
    let (shared_with, estimated) = match &bound {
        Some(others) => (others.iter().filter(|o| overlaps(own, o)).count(), false),
        None if pes_on_node > 1 && own.len() * pes_on_node > job_cores => (pes_on_node - 1, true),
        None => (0, false),
    };
    if too_few || shared_with > 0 {
        return Some(BindingProblem {
            cores: own.to_vec(),
            own: true,
            shared_with,
            estimated,
            too_few,
            threads,
        });
    }
    // this PE's cores are its own: are two other PEs' not?
    let bound = bound?;
    bound.iter().enumerate().find_map(|(i, o)| {
        let n = bound
            .iter()
            .enumerate()
            .filter(|(j, p)| *j != i && overlaps(o, p))
            .count();
        (n > 0).then(|| BindingProblem {
            cores: o.to_vec(),
            own: false,
            shared_with: n,
            estimated: false,
            too_few: false,
            threads,
        })
    })
}

/// The `n`-th field after the command name of a `/proc/<pid>/stat` line (0 is the state; the name may contain spaces and parens).
fn stat_field(stat: &str, n: usize) -> Option<&str> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(n)
}

/// The bindings of the other processes of this PE's launch on this node: the processes with the same parent and the same
/// executable as this one (see the section comment). Each is the union of its threads' `Cpus_allowed_list`, which is the launcher's
/// binding whether or not placement has pinned its threads yet. `None` when none can be found.
#[cfg(target_os = "linux")]
fn sibling_bindings() -> Option<Vec<Vec<usize>>> {
    let me = std::process::id();
    let parent = std::os::unix::process::parent_id();
    if parent <= 1 {
        return None;
    }
    let exe = std::fs::read_link("/proc/self/exe").ok()?;
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        if stat_field(&stat, 1).and_then(|p| p.parse::<u32>().ok()) != Some(parent) {
            continue;
        }
        if std::fs::read_link(format!("/proc/{pid}/exe")).ok().as_ref() != Some(&exe) {
            continue;
        }
        let mut cores: Vec<usize> = Vec::new();
        if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
            for task in tasks.flatten() {
                if let Ok(status) = std::fs::read_to_string(task.path().join("status"))
                    && let Some(list) = status
                        .lines()
                        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
                {
                    cores.extend(parse_cpulist(list));
                }
            }
        }
        cores.sort_unstable();
        cores.dedup();
        if !cores.is_empty() {
            found.push(cores);
        }
    }
    (!found.is_empty()).then_some(found)
}

#[cfg(not(target_os = "linux"))]
fn sibling_bindings() -> Option<Vec<Vec<usize>>> {
    None
}

/// The launcher-binding problem of this PE's node, if any (see [`binding_problem`]); `threads` is the PE's executor thread count.
/// Reads the node's process table only when this PE is launcher-bound. The world builder asks on the node's first PE only.
pub(crate) fn launcher_binding_problem(my_pe: usize, threads: usize) -> Option<BindingProblem> {
    let own = launcher_allowed_cores();
    let job = job_cores(own.len());
    if own.is_empty() || own.len() >= job {
        return None;
    }
    let (_, size) = node_rank_and_size(my_pe);
    let others = sibling_bindings();
    if report_enabled() {
        eprintln!(
            "PLACEMENT pe={my_pe} launcher binding: allowed({})={} job_cores={job} pes_on_node={size} siblings={}",
            own.len(),
            cores_text(&own),
            match &others {
                Some(o) => o
                    .iter()
                    .map(|c| cores_text(c))
                    .collect::<Vec<_>>()
                    .join(" "),
                None => "unknown".to_string(),
            }
        );
    }
    binding_problem(&own, others.as_deref(), size, threads, job)
}

// ---- the default thread count (PERF-TUNE1 B1) ------------------------------------------------------------------------------------

/// Where a PE's share of cores (the `auto` thread count, and the limit of the oversubscription warning) came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShareSource {
    /// the cores placement gives this PE's executor (`core_ids_for`, which already follows the launcher binding and the cgroup
    /// cpuset through `sched_getaffinity`)
    Placement,
    /// placement has nothing to give (the node's PEs are unknown and the launcher did not bind, or more PEs than cores):
    /// `std::thread::available_parallelism()`, the count of every earlier release
    Machine,
    /// nothing could be read
    Fallback,
}

/// The thread count when nothing about the machine can be read (as in every earlier release).
pub(crate) const FALLBACK_THREADS: usize = 4;

/// The number of cores in a PE's share, by precedence: the placement slice (`placement` cores, 0 when placement has nothing to
/// give); else the machine's `available_parallelism()`; else [`FALLBACK_THREADS`].
///
/// SMT: this counts logical CPUs, as `available_parallelism()` and the placement slice do. Placement does not know which logical
/// CPUs are siblings of one core, so on a node with SMT the siblings count as cores (and executor threads may be pinned to two
/// siblings of one core). Documented, not changed in 0.9.x.
///
/// Helper threads are not subtracted, because none of them polls. No backend has a progress thread of Lamellar's own: libfabric
/// and rofi_c use `FI_PROGRESS_MANUAL` and make progress from the executor (the command queues' receive task), and ucx, shmem
/// and local likewise. The threads the libraries start (PMIx client, UCX async, libfabric verbs/rxm connection management,
/// the shmem xpmem free thread) and the runtime's helpers (`shm_sweep`, the placement report) wait in `epoll`/`poll`/condvars
/// nearly all the time; per-thread CPU time measured on 2-node runs is in the `LAMELLAR_THREADS` entry of `env_var.rs`. A
/// helper that busy-polled would have to be counted here.
pub(crate) fn share_from(placement: usize, machine: Option<usize>) -> (usize, ShareSource) {
    if placement > 0 {
        return (placement, ShareSource::Placement);
    }
    match machine {
        Some(n) if n > 0 => (n, ShareSource::Machine),
        _ => (FALLBACK_THREADS, ShareSource::Fallback),
    }
}

/// This PE's share of cores after placement (see [`share_from`]). Called by the world builder once the PE knows its rank and the
/// node's PEs (after the fabric is up) and is bound, before the executor starts. `core_ids_for` sizes a lone PE's share (and the
/// experimental `domain` blocks) by `threads_per_pe()`, which is then the count asked for: explicit, or the machine's cores.
pub(crate) fn pe_share(my_pe: usize) -> (usize, ShareSource) {
    share_from(
        share_cores(my_pe, false).len(),
        std::thread::available_parallelism().ok().map(|n| n.get()),
    )
}

/// The cores the process may run on after binding (the oversubscription limit when placement has no share to give).
pub(crate) fn allowed_core_count() -> usize {
    allowed_cores().len()
}

/// The thread count a PE runs with, and who chose it: `set_num_threads` (`builder`), then an explicit `LAMELLAR_THREADS`, are used
/// as given (never clamped; the world builder warns when they exceed the share). `auto` takes the PE's share, at most the
/// `provisional` count placement sized the share with (the machine's cores); with no share from placement it keeps `provisional`
/// (`auto_fell_back`). Unset is `auto` only with `AUTO_THREADS_BY_DEFAULT`, otherwise `provisional` as before.
pub(crate) fn decide_threads(
    builder: Option<usize>,
    request: crate::env_var::ThreadsRequest,
    provisional: usize,
    share: (usize, ShareSource),
) -> (usize, &'static str) {
    use crate::env_var::ThreadsRequest;
    match (builder, request) {
        (Some(n), _) => (n, "set_num_threads"),
        (None, ThreadsRequest::Explicit(n)) => (n, "LAMELLAR_THREADS"),
        (None, ThreadsRequest::Auto) if share.1 == ShareSource::Placement => {
            (provisional.min(share.0).max(1), "auto (the PE's share)")
        }
        (None, ThreadsRequest::Auto) => (
            provisional,
            "auto (no share from placement: the machine's cores)",
        ),
        (None, ThreadsRequest::Default) => (provisional, "default (the machine's cores)"),
    }
}

/// This PE's rank among the PEs of its node (0 when the node's PEs are unknown): one PE per node prints the layout warning.
pub(crate) fn node_rank(my_pe: usize) -> usize {
    node_rank_and_size(my_pe).0
}

/// `LAMELLAR_PLACEMENT_REPORT`: how the PE's thread count was chosen.
pub(crate) fn report_thread_count(
    my_pe: usize,
    requested: &str,
    workers: usize,
    executor_threads: usize,
    share: (usize, ShareSource),
) {
    if report_enabled() {
        eprintln!(
            "PLACEMENT pe={my_pe} threads: requested={requested} workers={workers} executor_threads={executor_threads} share={} share_source={:?}",
            share.0, share.1
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FALLBACK_THREADS, ShareSource, core_slice, decide_threads, lone_share, share_from,
    };
    use crate::env_var::ThreadsRequest;

    #[test]
    fn explicit_counts_win_and_auto_takes_the_share() {
        let placed = (8, ShareSource::Placement);
        let unplaced = (64, ShareSource::Machine);
        // set_num_threads first, then LAMELLAR_THREADS: as given, never clamped to the share
        assert_eq!(
            decide_threads(Some(16), ThreadsRequest::Explicit(4), 64, placed).0,
            16
        );
        assert_eq!(
            decide_threads(Some(16), ThreadsRequest::Auto, 64, placed).0,
            16
        );
        assert_eq!(
            decide_threads(None, ThreadsRequest::Explicit(4), 64, placed).0,
            4
        );
        assert_eq!(
            decide_threads(None, ThreadsRequest::Explicit(32), 64, placed).0,
            32
        );
        // auto: the share (8 PEs on a 64-core node), at most the provisional count; the whole share for a lone PE
        assert_eq!(decide_threads(None, ThreadsRequest::Auto, 64, placed).0, 8);
        assert_eq!(
            decide_threads(None, ThreadsRequest::Auto, 64, (64, ShareSource::Placement)).0,
            64
        );
        assert_eq!(decide_threads(None, ThreadsRequest::Auto, 4, placed).0, 4);
        // auto without a share from placement: the machine's cores, as before (not 4)
        assert_eq!(
            decide_threads(None, ThreadsRequest::Auto, 64, unplaced).0,
            64
        );
        // unset (with auto off by default): the machine's cores, as before
        assert_eq!(
            decide_threads(None, ThreadsRequest::Default, 64, placed).0,
            64
        );
    }

    #[test]
    fn the_share_follows_its_precedence() {
        // 1. the placement slice wins (it already follows the launcher binding and the cpuset)
        assert_eq!(share_from(8, Some(64)), (8, ShareSource::Placement));
        assert_eq!(share_from(64, Some(64)), (64, ShareSource::Placement));
        // 2. placement has nothing to give: the machine, as before
        assert_eq!(share_from(0, Some(64)), (64, ShareSource::Machine));
        // 3. nothing at all: the old fallback
        assert_eq!(
            share_from(0, None),
            (FALLBACK_THREADS, ShareSource::Fallback)
        );
        assert_eq!(
            share_from(0, Some(0)),
            (FALLBACK_THREADS, ShareSource::Fallback)
        );
    }

    fn cores(n: usize) -> Vec<usize> {
        (0..n).collect()
    }

    #[test]
    fn a_lone_pe_takes_the_adapters_domain_and_more_only_when_its_threads_need_it() {
        let domains = vec![
            (0..8).collect::<Vec<usize>>(),
            (8..16).collect(),
            (16..24).collect(),
        ];
        // one executor thread, or as many threads as the first domain has cores: the adapter's domain only
        assert_eq!(lone_share(&domains, 1), (0..8).collect::<Vec<_>>());
        assert_eq!(lone_share(&domains, 8), (0..8).collect::<Vec<_>>());
        // one more thread than that domain has cores: the next domain too
        assert_eq!(lone_share(&domains, 9), (0..16).collect::<Vec<_>>());
        // more threads than the node has cores: the whole node, as before
        assert_eq!(lone_share(&domains, 100), (0..24).collect::<Vec<_>>());
    }

    #[test]
    fn a_lone_pe_skips_domains_without_allowed_cores() {
        let domains = vec![Vec::new(), vec![8, 9], vec![16, 17]];
        assert_eq!(lone_share(&domains, 1), vec![8, 9]);
        assert!(lone_share(&[Vec::new(), Vec::new()], 4).is_empty());
        assert!(lone_share(&[], 4).is_empty());
    }

    #[test]
    fn a_pe_alone_on_its_node_keeps_every_allowed_core() {
        assert_eq!(core_slice(&cores(64), 0, 1, 64), cores(64));
    }

    #[test]
    fn a_launcher_bound_pe_keeps_its_cores() {
        // 16 PEs, each already confined to 4 of the node's 64 cores
        assert_eq!(core_slice(&[8, 9, 10, 11], 2, 16, 64), vec![8, 9, 10, 11]);
    }

    #[test]
    fn unbound_pes_split_the_node() {
        assert_eq!(core_slice(&cores(64), 0, 16, 64), vec![0, 1, 2, 3]);
        assert_eq!(core_slice(&cores(64), 5, 16, 64), vec![20, 21, 22, 23]);
        assert_eq!(core_slice(&cores(64), 15, 16, 64), vec![60, 61, 62, 63]);
        // every core is given to at most one PE
        let mut seen = std::collections::HashSet::new();
        for rank in 0..64 {
            for c in core_slice(&cores(64), rank, 64, 64) {
                assert!(seen.insert(c), "core {c} given twice");
            }
        }
        assert_eq!(seen.len(), 64);
    }

    #[test]
    fn an_uneven_split_drops_the_remainder() {
        assert_eq!(
            core_slice(&cores(64), 2, 6, 64),
            vec![20, 21, 22, 23, 24, 25, 26, 27, 28, 29]
        );
    }

    #[test]
    fn more_pes_than_cores_means_no_pinning() {
        assert!(core_slice(&cores(4), 1, 8, 4).is_empty());
    }

    #[test]
    fn an_allocation_smaller_than_the_node_still_splits_when_unbound() {
        // the job owns 16 cores (cgroup), every PE sees all 16
        assert_eq!(core_slice(&cores(16), 1, 4, 16), vec![4, 5, 6, 7]);
    }

    #[test]
    fn cpulists_parse_ranges_and_singles() {
        assert_eq!(
            super::parse_cpulist("0-3,8,10-11\n"),
            vec![0, 1, 2, 3, 8, 10, 11]
        );
        assert!(super::parse_cpulist("").is_empty());
    }

    #[test]
    fn rotation_starts_the_split_at_the_adapters_domain_and_wraps() {
        // a 16-core node of four 4-core domains whose adapter is on the third domain (cores 8-11)
        let node: Vec<usize> = (0..16).collect();
        let rotated = super::rotate_to_domain(&node, &[8, 9, 10, 11]);
        assert_eq!(rotated[..6], [8, 9, 10, 11, 12, 13]);
        assert_eq!(rotated[12..], [4, 5, 6, 7]);
        // PE 0 of 4 starts on the adapter's domain; the last PE wraps round to the cores before it
        assert_eq!(super::core_slice(&rotated, 0, 4, 16), vec![8, 9, 10, 11]);
        assert_eq!(super::core_slice(&rotated, 3, 4, 16), vec![4, 5, 6, 7]);
        // every core is still used exactly once
        let mut all: Vec<usize> = (0..4)
            .flat_map(|r| super::core_slice(&rotated, r, 4, 16))
            .collect();
        all.sort();
        assert_eq!(all, node);
        // an adapter domain outside the allowed cores, or an adapter on the first domain, leaves the order alone
        assert_eq!(super::rotate_to_domain(&node, &[40, 41]), node);
        assert_eq!(super::rotate_to_domain(&node, &[0, 1, 2, 3]), node);
        // a launcher that allows only some cores: the rotation starts at the first allowed core of the domain
        assert_eq!(
            super::rotate_to_domain(&[2, 3, 9, 10], &[8, 9, 10, 11]),
            vec![9, 10, 2, 3]
        );
    }

    #[test]
    fn unknown_node_peers_mean_no_pinning_unless_the_launcher_already_bound_the_pe() {
        // unbound (the PE sees every core of the job) and nobody said who shares the node: do not pin
        assert!(super::must_not_pin(false, 64, 64));
        // the same PE with its peers known is placed normally
        assert!(!super::must_not_pin(true, 64, 64));
        // launcher-bound to its own cores: keep them, whether or not the peers are known
        assert!(!super::must_not_pin(false, 4, 64));
    }

    #[test]
    fn slurm_gtids_give_the_node_s_pes_and_this_one() {
        // `srun -N2 --ntasks-per-node=2`: the second node holds tasks 2 and 3
        assert_eq!(
            super::parse_slurm_node_pes("2,3", "3"),
            Some((vec![2, 3], 3))
        );
        // a cyclic layout puts non-consecutive tasks on a node; they are taken as listed
        assert_eq!(
            super::parse_slurm_node_pes("1,3,5", "3"),
            Some((vec![1, 3, 5], 3))
        );
        assert_eq!(super::parse_slurm_node_pes("0", "0"), Some((vec![0], 0)));
        // whitespace is tolerated
        assert_eq!(
            super::parse_slurm_node_pes(" 0, 1 ", " 1 "),
            Some((vec![0, 1], 1))
        );
        // not this task's node, or not numbers: no answer, so the caller leaves the peers unknown
        assert_eq!(super::parse_slurm_node_pes("0,1", "2"), None);
        assert_eq!(super::parse_slurm_node_pes("0,x", "0"), None);
        assert_eq!(super::parse_slurm_node_pes("", "0"), None);
        assert_eq!(super::parse_slurm_node_pes("0,1", "me"), None);
    }

    #[test]
    fn rotate_is_the_default_where_there_is_an_adapter() {
        if std::env::var_os("LAMELLAR_NIC_NEAR").is_some() {
            return; // the environment of this run chooses a mode itself
        }
        assert_eq!(super::nic_near_mode(), Some(super::NicNear::Rotate));
    }

    #[test]
    fn numa_nodes_sort_nearest_first_with_ties_by_number() {
        // distances from node 2: itself 10, node 3 (same socket) 12, nodes 0 and 1 (other socket) 32
        assert_eq!(
            super::numa_nodes_by_distance(&[32, 32, 10, 12]),
            vec![2, 3, 0, 1]
        );
    }

    #[test]
    fn spread_takes_one_core_per_near_domain_in_turn_then_the_far_domains() {
        // two near domains (distances 10 and 12) of 2 cores each, one far domain (32)
        let per_node = vec![(10, vec![40, 41]), (12, vec![44, 45]), (32, vec![0, 1])];
        assert_eq!(super::spread_order(&per_node), vec![40, 44, 41, 45, 0, 1]);
    }

    #[test]
    fn spread_node_alternates_between_the_adapters_socket_and_the_other_socket() {
        // near domains 40-41 and 44-45 (distances 10, 12); far domains 0-1 and 4-5 (both 32)
        let per_node = vec![
            (10, vec![40, 41]),
            (12, vec![44, 45]),
            (32, vec![0, 1]),
            (32, vec![4, 5]),
        ];
        assert_eq!(
            super::spread_order_node(&per_node),
            vec![40, 0, 44, 4, 41, 1, 45, 5]
        );
    }

    #[test]
    fn near_slices_hand_out_consecutive_blocks_of_the_ranked_cores() {
        let ranked = vec![40, 41, 42, 43, 44, 45, 0, 1];
        assert_eq!(super::near_slice(&ranked, 0, 1), vec![40]);
        assert_eq!(super::near_slice(&ranked, 3, 1), vec![43]);
        assert_eq!(super::near_slice(&ranked, 1, 4), vec![44, 45, 0, 1]);
        assert!(super::near_slice(&ranked, 2, 4).is_empty());
    }

    // ---- PLACE-BIND1: the launcher-binding warning, on synthetic affinity sets of a 64-core node ----

    fn block(lo: usize, n: usize) -> Vec<usize> {
        (lo..lo + n).collect()
    }

    #[test]
    fn a_binding_to_one_core_is_too_small_for_the_threads() {
        // plain `prterun --np 8 --host h:8`: rank r on core r, 4 threads each
        let others: Vec<Vec<usize>> = (1..8).map(|r| vec![r]).collect();
        let p = super::binding_problem(&[0], Some(&others), 8, 4, 64).expect("fires");
        assert!(p.own && p.too_few && p.shared_with == 0 && !p.estimated);
        assert_eq!((p.cores, p.threads), (vec![0], 4));
        // one PE per node, bound to one core
        let p = super::binding_problem(&[0], Some(&[]), 1, 4, 64).expect("fires");
        assert!(p.too_few && p.shared_with == 0);
        // and with the other PEs unknown
        assert!(
            super::binding_problem(&[0], None, 1, 4, 64)
                .unwrap()
                .too_few
        );
    }

    #[test]
    fn ranks_sharing_one_set_overlap_even_with_enough_cores() {
        // `prterun --map-by ppr:8:node` without --bind-to: ranks 0-3 on cores 0-3, ranks 4-7 on 4-7, 4 threads each
        let mut others = vec![block(0, 4); 3];
        others.extend(vec![block(4, 4); 4]);
        let p = super::binding_problem(&block(0, 4), Some(&others), 8, 4, 64).expect("fires");
        assert!(p.own && !p.too_few && !p.estimated);
        assert_eq!((p.cores, p.shared_with), (block(0, 4), 3));
        // a partial overlap counts too
        let p = super::binding_problem(&block(0, 4), Some(&[block(2, 4)]), 2, 4, 64).unwrap();
        assert_eq!(p.shared_with, 1);
    }

    #[test]
    fn own_cores_per_pe_do_not_fire() {
        // `--map-by ppr:8:node:PE=4 --bind-to core`: disjoint blocks of 4, 4 threads
        let others: Vec<Vec<usize>> = (1..8).map(|r| block(4 * r, 4)).collect();
        assert_eq!(
            super::binding_problem(&block(0, 4), Some(&others), 8, 4, 64),
            None
        );
        // the siblings' threads already pinned to single cores of their blocks: still disjoint
        let pinned: Vec<Vec<usize>> = (1..8).map(|r| vec![4 * r, 4 * r + 1]).collect();
        assert_eq!(
            super::binding_problem(&block(0, 4), Some(&pinned), 8, 4, 64),
            None
        );
        // fewer threads than cores is fine
        assert_eq!(
            super::binding_problem(&block(0, 8), Some(&[block(8, 8)]), 2, 4, 64),
            None
        );
    }

    #[test]
    fn an_unbound_pe_never_fires() {
        // `--bind-to none` / `srun --cpu-bind=none` / the built-in launchers: every PE sees the whole node (placement splits it),
        // even when the others' masks look shared or the thread count is high
        let all = block(0, 64);
        assert_eq!(
            super::binding_problem(&all, Some(&[all.clone(), all.clone()]), 3, 4, 64),
            None
        );
        assert_eq!(super::binding_problem(&all, None, 8, 128, 64), None);
        assert_eq!(super::binding_problem(&[], None, 8, 4, 64), None);
        // a cgroup cpuset of the job's size (a shared node, SLURM_CPUS_ON_NODE=16) is the job, not a binding
        assert_eq!(super::binding_problem(&block(16, 16), None, 4, 4, 16), None);
    }

    #[test]
    fn unknown_siblings_fall_back_to_the_count_estimate() {
        // 8 PEs x 16 cores cannot fit in 64 cores
        let p = super::binding_problem(&block(0, 16), None, 8, 4, 64).expect("fires");
        assert!(p.estimated && !p.too_few);
        assert_eq!(p.shared_with, 7);
        // 8 PEs x 4 cores can (the estimate cannot see the ppr:8:node overlap: that needs the siblings)
        assert_eq!(super::binding_problem(&block(0, 4), None, 8, 4, 64), None);
        // a lone PE has no one to share with
        assert_eq!(super::binding_problem(&block(0, 4), None, 1, 4, 64), None);
    }

    #[test]
    fn an_overlap_between_other_pes_is_reported_by_the_first_pe() {
        let others = vec![block(8, 4), block(10, 4), block(20, 4)];
        let p = super::binding_problem(&block(0, 4), Some(&others), 4, 4, 64).expect("fires");
        assert!(!p.own && !p.too_few);
        assert_eq!((p.cores, p.shared_with), (block(8, 4), 1));
        // unbound others are not a binding
        let all = block(0, 64);
        assert_eq!(
            super::binding_problem(&block(0, 4), Some(&[all.clone(), all]), 3, 4, 64),
            None
        );
    }

    #[test]
    fn stat_fields_follow_the_last_paren() {
        let stat = "4242 (a (b) c) S 17 4242 17 0 -1";
        assert_eq!(super::stat_field(stat, 0), Some("S"));
        assert_eq!(super::stat_field(stat, 1), Some("17"));
        assert_eq!(super::stat_field("garbage", 1), None);
    }

    #[test]
    fn the_warning_names_the_cores_the_count_and_the_fix() {
        let p =
            super::binding_problem(&block(0, 4), Some(&vec![block(0, 4); 3]), 4, 6, 64).unwrap();
        let text = crate::warnings::launcher_binding_text(&p);
        assert!(
            text.contains(
                "cores 0-3, shared with 3 other PEs on this node, and fewer than its 6 threads"
            ),
            "{text}"
        );
        assert!(
            text.contains("--bind-to none") && text.contains("ppr:N:node:PE=6 --bind-to core"),
            "{text}"
        );
        assert!(text.contains("LAMELLAR_LAYOUT_WARNING=0"), "{text}");
        let one = super::binding_problem(&[5], Some(&[]), 1, 4, 64).unwrap();
        let text = crate::warnings::launcher_binding_text(&one);
        assert!(
            text.contains("cores 5, fewer than its 4 threads."),
            "{text}"
        );
        let est = super::binding_problem(&block(0, 16), None, 8, 4, 64).unwrap();
        assert!(crate::warnings::launcher_binding_text(&est).contains("probably shared"));
    }
}
