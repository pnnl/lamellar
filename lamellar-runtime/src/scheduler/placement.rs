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

use core_affinity::CoreId;
use std::sync::OnceLock;

static NODE_PES: OnceLock<Vec<usize>> = OnceLock::new();

/// Records which PEs share this node (world PE ids, any order). The backends call this once PMI (or the launcher environment)
/// has told them; the first call wins.
pub(crate) fn record_node_pes(mut pes: Vec<usize>) {
    pes.sort_unstable();
    pes.dedup();
    let _ = NODE_PES.set(pes);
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
    if let Some(n) = std::env::var("SLURM_CPUS_ON_NODE").ok().and_then(|v| v.split(['(', ',']).next().and_then(|s| s.trim().parse::<usize>().ok())) {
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
pub(crate) fn core_slice(allowed: &[usize], rank: usize, size: usize, job_cores: usize) -> Vec<usize> {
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
}

fn nic_near_mode() -> Option<NicNear> {
    match std::env::var("LAMELLAR_NIC_NEAR").as_deref() {
        Ok("1") | Ok("true") | Ok("on") | Ok("yes") | Ok("domain") => Some(NicNear::Domain),
        Ok("spread") => Some(NicNear::Spread),
        _ => None,
    }
}

fn nic_near_enabled() -> bool {
    nic_near_mode().is_some()
}

/// Orders `per_node` (the allowed cores of each NUMA node, nearest node first, with that node's distance) for `Spread`: nodes
/// closer than the farthest distance class form the adapter's socket; one core from each of them in turn, then the far nodes in order.
pub(crate) fn spread_order(per_node: &[(usize, Vec<usize>)]) -> Vec<usize> {
    let far = per_node.iter().map(|(d, _)| *d).max().unwrap_or(0);
    let near: Vec<&Vec<usize>> = per_node.iter().filter(|(d, _)| *d < far).map(|(_, c)| c).collect();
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
    if let Some(n) = std::env::var("LAMELLAR_NIC_NUMA").ok().and_then(|v| v.trim().parse::<usize>().ok()) {
        return Some(n);
    }
    let mut devices: Vec<_> = std::fs::read_dir("/sys/class/infiniband").ok()?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    devices.sort();
    devices.into_iter().find_map(|d| read_sys(&format!("{}/device/numa_node", d.display())).and_then(|s| s.trim().parse::<i64>().ok()).filter(|n| *n >= 0).map(|n| n as usize))
}

/// The allowed cores ordered by distance from the adapter (its own NUMA node first). `None` when the topology cannot be read.
fn cores_nearest_nic(allowed: &[usize]) -> Option<Vec<usize>> {
    let nic = nic_numa_node()?;
    let distances: Vec<usize> = read_sys(&format!("/sys/devices/system/node/node{nic}/distance"))?.split_whitespace().filter_map(|d| d.parse().ok()).collect();
    if distances.is_empty() {
        return None;
    }
    let mut per_node: Vec<(usize, Vec<usize>)> = Vec::new();
    for node in numa_nodes_by_distance(&distances) {
        if let Some(list) = read_sys(&format!("/sys/devices/system/node/node{node}/cpulist")) {
            per_node.push((distances[node], parse_cpulist(&list).into_iter().filter(|c| allowed.contains(c)).collect()));
        }
    }
    let ranked: Vec<usize> = if nic_near_mode() == Some(NicNear::Spread) {
        spread_order(&per_node)
    } else {
        per_node.into_iter().flat_map(|(_, c)| c).collect()
    };
    (!ranked.is_empty()).then_some(ranked)
}

/// Executor threads per PE (the width of a PE's block of cores).
fn threads_per_pe() -> usize {
    let cfg = crate::config();
    if cfg.executor == "single_thread" { 1 } else { cfg.threads.max(1) }
}

/// The cores this PE's executor threads should spread over (thread `i` uses entry `i % len`). Empty: do not pin.
pub(crate) fn core_ids_for(my_pe: usize) -> Vec<CoreId> {
    let allowed: Vec<usize> = core_affinity::get_core_ids().unwrap_or_default().into_iter().map(|c| c.id).collect();
    if allowed.is_empty() {
        return Vec::new();
    }
    let (rank, size) = node_rank_and_size(my_pe);
    // a PE the launcher confined to fewer cores than the job owns keeps them, NIC-near or not
    if nic_near_enabled() && allowed.len() >= job_cores(allowed.len()) {
        if let Some(ranked) = cores_nearest_nic(&allowed) {
            return near_slice(&ranked, rank, threads_per_pe()).into_iter().map(|id| CoreId { id }).collect();
        }
    }
    core_slice(&allowed, rank, size, job_cores(allowed.len())).into_iter().map(|id| CoreId { id }).collect()
}

/// Pins the calling thread to the first core of this PE's share when other PEs use the node (always with NIC-near placement, so
/// that a lone PE also sits next to the adapter). A PE alone on its node is otherwise left to the OS scheduler.
pub(crate) fn pin_current_thread_if_shared(my_pe: usize) {
    if !shares_node(my_pe) && !nic_near_enabled() {
        return;
    }
    if let Some(core) = core_ids_for(my_pe).first() {
        core_affinity::set_for_current(*core);
    }
}

#[cfg(test)]
mod tests {
    use super::core_slice;

    fn cores(n: usize) -> Vec<usize> {
        (0..n).collect()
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
        assert_eq!(core_slice(&cores(64), 2, 6, 64), vec![20, 21, 22, 23, 24, 25, 26, 27, 28, 29]);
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
        assert_eq!(super::parse_cpulist("0-3,8,10-11\n"), vec![0, 1, 2, 3, 8, 10, 11]);
        assert!(super::parse_cpulist("").is_empty());
    }

    #[test]
    fn numa_nodes_sort_nearest_first_with_ties_by_number() {
        // distances from node 2: itself 10, node 3 (same socket) 12, nodes 0 and 1 (other socket) 32
        assert_eq!(super::numa_nodes_by_distance(&[32, 32, 10, 12]), vec![2, 3, 0, 1]);
    }

    #[test]
    fn spread_takes_one_core_per_near_domain_in_turn_then_the_far_domains() {
        // two near domains (distances 10 and 12) of 2 cores each, one far domain (32)
        let per_node = vec![(10, vec![40, 41]), (12, vec![44, 45]), (32, vec![0, 1])];
        assert_eq!(super::spread_order(&per_node), vec![40, 44, 41, 45, 0, 1]);
    }

    #[test]
    fn near_slices_hand_out_consecutive_blocks_of_the_ranked_cores() {
        let ranked = vec![40, 41, 42, 43, 44, 45, 0, 1];
        assert_eq!(super::near_slice(&ranked, 0, 1), vec![40]);
        assert_eq!(super::near_slice(&ranked, 3, 1), vec![43]);
        assert_eq!(super::near_slice(&ranked, 1, 4), vec![44, 45, 0, 1]);
        assert!(super::near_slice(&ranked, 2, 4).is_empty());
    }
}
