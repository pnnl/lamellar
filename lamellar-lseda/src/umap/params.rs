//! UMAP parameters (umap-learn 0.6.1 defaults) and the layout mode.

use serde::Serialize;

/// How the layout reads the positions of vertices owned by other PEs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum LayoutMode {
    /// E2, the primary mode: each round, the positions of remote neighbours whose edges fire and of the negative
    /// samples are fetched on demand (one active message per destination PE), from the owners' start-of-round
    /// snapshots. Memory and traffic per PE do not grow with `n`.
    OnDemand,
    /// E1, the small-scale reference: each round, every PE fetches the whole embedding (one-sided gets through a
    /// `lamellar_solvers::dist::Halo`). Same semantics as `OnDemand`, so the two agree bit for bit.
    Replica,
    /// E2 through the solvers' halo: the same reads as `OnDemand`, fetched with the row-granular
    /// `lamellar_solvers::dist::Published::fetch_rows` (one active message per owner carrying one row offset per
    /// row) instead of this crate's own gather active message. Same bits as `OnDemand`.
    OnDemandHalo,
    /// `e2he`: `OnDemandHalo` with the element-granular `Published::fetch_ids` (one batched load per owner, one
    /// index per f32), kept to measure the difference. Same bits as `OnDemand`.
    OnDemandHaloElems,
    /// `gs`: the reference's edge-ordered sweep over each PE's rows (Gauss-Seidel within a PE, moving both
    /// endpoints at once), remote rows fetched as in E2 at the start of each round and their moves sent back to
    /// the owners at its end, summed in a fixed order. Bitwise reproducible at fixed P (the sweep is sequential
    /// per PE, so no thread count enters); on one PE it is the serial reference sweep.
    Sweep,
    /// E3, uncoordinated updates (**nondeterministic**): the `gs` sweep, but the positions live in a
    /// [`crate::comm::LiveTable`]; remote rows are read as they are at that moment and the moves of remote
    /// vertices are fire-and-forget additions applied on arrival, also during the owner's sweep. One barrier per
    /// epoch bounds the staleness; nothing else is ordered.
    Async,
}

impl LayoutMode {
    /// Short name (`e2`, `e1`, `e2h`, `e2he`, `gs`, `e3`).
    pub fn name(self) -> &'static str {
        match self {
            LayoutMode::OnDemand => "e2",
            LayoutMode::Replica => "e1",
            LayoutMode::OnDemandHalo => "e2h",
            LayoutMode::OnDemandHaloElems => "e2he",
            LayoutMode::Sweep => "gs",
            LayoutMode::Async => "e3",
        }
    }
}

/// UMAP parameters. The defaults are umap-learn's (`n_neighbors = 15`, `min_dist = 0.1`, ...).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UmapParams {
    /// neighbours per point (the kNN input must have at least this many columns)
    pub n_neighbors: usize,
    /// embedding dimension (at most 8)
    pub n_components: usize,
    /// minimum distance of the low-dimensional curve
    pub min_dist: f64,
    /// spread of the low-dimensional curve
    pub spread: f64,
    /// layout epochs; `None` = 500 up to 10,000 points, else 200
    pub n_epochs: Option<u32>,
    /// initial learning rate
    pub learning_rate: f64,
    /// negative samples per positive sample
    pub negative_sample_rate: f64,
    /// weight of the repulsive term (gamma)
    pub repulsion_strength: f64,
    /// mix between fuzzy union (1) and intersection (0)
    pub set_op_mix_ratio: f32,
    /// nearest neighbours assumed connected
    pub local_connectivity: f64,
    /// bandwidth of the smooth kNN distance
    pub bandwidth: f64,
    /// bisection iterations
    pub n_iter: usize,
    /// `a` and `b`; `None` = fitted from `min_dist`, `spread` ([`super::ab::find_ab_params`])
    pub ab: Option<(f64, f64)>,
    /// move the other endpoint too (the compat kernel's `move_other = True`, emulated vertex-centrically: each
    /// vertex gets the attraction of both directed copies of an edge)
    pub move_other: bool,
    /// with `move_other`: apply the two attractions of a firing one after the other, re-evaluating the gradient at
    /// the moved position (closer to the reference's sequential pair of updates), instead of one doubled step
    pub attraction_sequential: bool,
    /// layout mode
    pub layout_mode: LayoutMode,
    /// snapshots per epoch (blocks of owned vertices updated between snapshots)
    pub rounds_per_epoch: u32,
    /// seed of the initialization and of the negative samples
    pub seed: u64,
}

impl Default for UmapParams {
    fn default() -> Self {
        Self {
            n_neighbors: 15,
            n_components: 2,
            min_dist: 0.1,
            spread: 1.0,
            n_epochs: None,
            learning_rate: 1.0,
            negative_sample_rate: 5.0,
            repulsion_strength: 1.0,
            set_op_mix_ratio: 1.0,
            local_connectivity: 1.0,
            bandwidth: 1.0,
            n_iter: 64,
            ab: None,
            move_other: true,
            attraction_sequential: false,
            layout_mode: LayoutMode::OnDemand,
            rounds_per_epoch: 1,
            seed: 42,
        }
    }
}

impl UmapParams {
    /// The epoch count for `n` points (umap-learn's default when `n_epochs` is `None`).
    pub fn epochs_for(&self, n: u64) -> u32 {
        self.n_epochs.unwrap_or(if n <= 10_000 { 500 } else { 200 })
    }

    /// `a, b`: the given pair or the fit.
    pub fn resolved_ab(&self) -> (f64, f64) {
        self.ab
            .unwrap_or_else(|| super::ab::find_ab_params(self.spread, self.min_dist))
    }
}
