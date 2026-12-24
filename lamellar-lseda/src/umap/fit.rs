//! The distributed UMAP pipeline from a kNN graph (feature `lamellar`): [`fuzzy_graph_dist`] (bandwidths,
//! memberships, transpose, union in place), [`layout_setup`] (pruning, schedules, kernel constants),
//! [`init_positions`] (random from global ids, or given, then the compat rescaling), and [`umap_fit_from_knn`],
//! which runs them and the layout.

use super::UmapParams;
use super::fuzzy::{finite_sum, fuzzy_rows};
use super::layout::dist::{DistLayoutOpts, optimize_dist};
use super::layout::{
    EdgeSchedule, Kernel, LayoutStats, MAX_DIM, prune, prune_threshold, random_init, rescale,
};
use super::symmetrize::fuzzy_union_in_place;
use crate::collective::{max_f32, min_f32, sum_u64};
use crate::data::{NpyArray, Perm};
use crate::error::LsedaError;
use crate::graph::{KnnRows, LocalCsr, TransposeStats, transpose};
use lamellar::LamellarTeam;
use lamellar_solvers::comm::{Comm, TeamComm};
use lamellar_solvers::layout::Partition;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

/// Output of [`fuzzy_graph_dist`].
#[derive(Clone, Debug)]
pub struct FuzzyGraph {
    /// `sigma_i` of the owned rows
    pub sigmas: Vec<f32>,
    /// `rho_i` of the owned rows
    pub rhos: Vec<f32>,
    /// the owned rows of the symmetric fuzzy graph
    pub graph: LocalCsr,
    /// transpose traffic
    pub transpose: TransposeStats,
    /// seconds: bandwidths and memberships, transpose, union
    pub seconds: [f64; 3],
    /// entries of the directed graph (this PE)
    pub nnz_directed: usize,
}

/// **Collective.** Bandwidths, memberships and the fuzzy union of the owned rows `knn` (rows `part.range(me)`,
/// neighbour ids in the partition's id space).
pub fn fuzzy_graph_dist(
    team: &Arc<LamellarTeam>,
    comm: &mut TeamComm,
    knn: &KnnRows,
    part: &Partition,
    p: &UmapParams,
    batch: usize,
) -> Result<FuzzyGraph, LsedaError> {
    let t0 = Instant::now();
    let (s, c) = finite_sum(knn);
    let mut buf = [s, c as f64];
    comm.allreduce_sum(&mut buf)?;
    let mean_all = if buf[1] > 0.0 { buf[0] / buf[1] } else { 0.0 };
    let fr = fuzzy_rows(
        knn,
        p.n_neighbors,
        p.n_iter,
        p.local_connectivity,
        p.bandwidth,
        mean_all,
    );
    let t1 = Instant::now();
    let nnz_directed = fr.graph.nnz();
    let (at, ts) = transpose(team, &fr.graph, part, batch)?;
    let t2 = Instant::now();
    let mut g = fr.graph;
    fuzzy_union_in_place(&mut g, at, p.set_op_mix_ratio)?;
    let t3 = Instant::now();
    Ok(FuzzyGraph {
        sigmas: fr.sigmas,
        rhos: fr.rhos,
        graph: g,
        transpose: ts,
        seconds: [
            (t1 - t0).as_secs_f64(),
            (t2 - t1).as_secs_f64(),
            (t3 - t2).as_secs_f64(),
        ],
        nnz_directed,
    })
}

/// What [`layout_setup`] returns.
#[derive(Clone, Debug)]
pub struct LayoutSetup {
    /// epochs
    pub n_epochs: u32,
    /// the global maximum weight
    pub w_max: f32,
    /// entries kept after pruning (all PEs)
    pub edges_kept: u64,
    /// entries before pruning (all PEs)
    pub edges_total: u64,
    /// the kernel constants
    pub kernel: Kernel,
    /// per-edge schedules
    pub sched: EdgeSchedule,
}

/// **Collective.** Prune `g` (in place) at `w_max / n_epochs`, and build the schedules and kernel constants.
pub fn layout_setup<C: Comm + ?Sized>(
    comm: &mut C,
    g: &mut LocalCsr,
    n: u64,
    p: &UmapParams,
) -> Result<LayoutSetup, LsedaError> {
    if p.n_components == 0 || p.n_components > MAX_DIM {
        return Err(LsedaError::InvalidArgument(format!(
            "n_components must be 1..={MAX_DIM}"
        )));
    }
    let n_epochs = p.epochs_for(n);
    let mut wm = [g.data.iter().copied().fold(0.0f32, f32::max)];
    max_f32(comm, &mut wm)?;
    let w_max = wm[0];
    let before = g.nnz() as u64;
    let kept = prune(g, prune_threshold(w_max, n_epochs)) as u64;
    let mut cnt = [before, kept];
    sum_u64(comm, &mut cnt)?;
    let (a, b) = p.resolved_ab();
    let sched = EdgeSchedule::new(&g.data, w_max, n_epochs, p.negative_sample_rate);
    let kernel = Kernel {
        a,
        b,
        gamma: p.repulsion_strength,
        dim: p.n_components,
        n,
        seed: p.seed,
        attraction_mult: if p.move_other { 2.0 } else { 1.0 },
        attraction_sequential: p.attraction_sequential,
    };
    Ok(LayoutSetup {
        n_epochs,
        w_max,
        edges_kept: cnt[1],
        edges_total: cnt[0],
        kernel,
        sched,
    })
}

/// The initialization.
#[derive(Clone, Debug, PartialEq)]
pub enum Init {
    /// uniform in `[-10, 10]` from `(seed, original id)`
    Random,
    /// rows of an `n x dim` `.npy` in original order
    Given(PathBuf),
}

/// **Collective.** Initial positions of the owned rows (new ids `part.range(me)`), rescaled to `[0, 10]` as the
/// compat pipeline does with every initialization.
pub fn init_positions<C: Comm + ?Sized>(
    comm: &mut C,
    part: &Partition,
    me: usize,
    perm: &Perm,
    dim: usize,
    seed: u64,
    init: &Init,
) -> Result<Vec<f32>, LsedaError> {
    let orig: Vec<u64> = part.range(me).map(|j| perm.invert(j)).collect();
    let mut pos = match init {
        Init::Random => random_init(seed, orig.iter().copied(), dim),
        Init::Given(path) => {
            let a = NpyArray::open(path)?;
            if a.rows() as u64 != part.n() || a.row_len() != dim {
                return Err(LsedaError::InvalidArgument(format!(
                    "{}: shape {:?}, want ({}, {dim})",
                    path.display(),
                    a.shape,
                    part.n()
                )));
            }
            a.read_rows_f32(&orig)?
        }
    };
    let mut lower = vec![f32::MAX; dim];
    let mut upper = vec![f32::MIN; dim];
    for row in pos.chunks_exact(dim) {
        for c in 0..dim {
            lower[c] = lower[c].min(row[c]);
            upper[c] = upper[c].max(row[c]);
        }
    }
    min_f32(comm, &mut lower)?;
    max_f32(comm, &mut upper)?;
    rescale(&mut pos, dim, &lower, &upper);
    Ok(pos)
}

/// The result of [`umap_fit_from_knn`] on this PE.
#[derive(Debug)]
pub struct UmapFit {
    /// positions of the owned rows (`dim` each)
    pub embedding: Vec<f32>,
    /// the pruned symmetric graph
    pub graph: LocalCsr,
    /// the fuzzy-set stage
    pub fuzzy: FuzzyGraph,
    /// the layout setup (schedules at the end of the run)
    pub setup: LayoutSetup,
    /// layout statistics
    pub layout: LayoutStats,
    /// seconds of setup and initialization
    pub t_setup: f64,
    /// seconds of the initialization
    pub t_init: f64,
}

/// **Collective.** UMAP of the owned kNN rows: fuzzy graph, setup, initialization and layout.
#[allow(clippy::too_many_arguments)]
pub fn umap_fit_from_knn(
    team: &Arc<LamellarTeam>,
    comm: &mut TeamComm,
    knn: &KnnRows,
    part: &Partition,
    perm: &Perm,
    p: &UmapParams,
    init: &Init,
    batch: usize,
    max_per_message: usize,
) -> Result<UmapFit, LsedaError> {
    let me = comm.rank();
    let mut fz = fuzzy_graph_dist(team, comm, knn, part, p, batch)?;
    let t0 = Instant::now();
    let mut g = std::mem::take(&mut fz.graph);
    let mut setup = layout_setup(comm, &mut g, part.n(), p)?;
    let t1 = Instant::now();
    let mut pos = init_positions(comm, part, me, perm, p.n_components, p.seed, init)?;
    let t2 = Instant::now();
    let opts = DistLayoutOpts {
        mode: p.layout_mode,
        rounds: p.rounds_per_epoch,
        max_per_message,
    };
    let layout = optimize_dist(
        team,
        part,
        &setup.kernel,
        &g,
        &mut setup.sched,
        &mut pos,
        setup.n_epochs,
        p.learning_rate,
        opts,
    )?;
    Ok(UmapFit {
        embedding: pos,
        graph: g,
        fuzzy: fz,
        setup,
        layout,
        t_setup: (t1 - t0).as_secs_f64(),
        t_init: (t2 - t1).as_secs_f64(),
    })
}
