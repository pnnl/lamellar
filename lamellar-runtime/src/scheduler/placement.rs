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

/// The cores this PE's executor threads should spread over (thread `i` uses entry `i % len`). Empty: do not pin.
pub(crate) fn core_ids_for(my_pe: usize) -> Vec<CoreId> {
    let allowed: Vec<usize> = core_affinity::get_core_ids().unwrap_or_default().into_iter().map(|c| c.id).collect();
    if allowed.is_empty() {
        return Vec::new();
    }
    let (rank, size) = node_rank_and_size(my_pe);
    core_slice(&allowed, rank, size, job_cores(allowed.len())).into_iter().map(|id| CoreId { id }).collect()
}

/// Pins the calling thread to the first core of this PE's share when other PEs use the node. A PE alone on its node is left
/// to the OS scheduler.
pub(crate) fn pin_current_thread_if_shared(my_pe: usize) {
    if !shares_node(my_pe) {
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
}
