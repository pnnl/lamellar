//! The distributed CSR transpose: every entry `(i, j, w)` of the owned rows goes to the owner of row `j` of the
//! transpose (aggregated per destination by [`crate::comm::Exchange`]); the receiver counting-sorts the records by
//! local row and sorts each row by source id. The result does not depend on the arrival order of the batches, the
//! number of threads or the batch size, and equals [`super::transpose_local`] of the whole matrix restricted to the
//! owned rows.

use super::LocalCsr;
use crate::comm::{CommCounters, Exchange};
use crate::error::LsedaError;
use lamellar::LamellarTeam;
use lamellar_solvers::layout::Partition;
use std::sync::Arc;

/// Counters of one transpose on this PE.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct TransposeStats {
    /// traffic sent
    pub sent: CommCounters,
    /// records received
    pub received: u64,
}

/// **Collective.** The owned rows of `g^T` under `part` (the rows of `g` are this PE's rows of the same square
/// matrix; `part.n()` columns). Records travel in batches of `batch` entries.
pub fn transpose(
    team: &Arc<LamellarTeam>,
    g: &LocalCsr,
    part: &Partition,
    batch: usize,
) -> Result<(LocalCsr, TransposeStats), LsedaError> {
    let me = team
        .team_pe_id()
        .map_err(|_| LsedaError::Comm("not in team".into()))?;
    let mut ex = Exchange::new(team, part.clone(), batch)?;
    let mut err = None;
    for r in 0..g.n_rows() {
        let src = g.rows.start + r as u64;
        for e in g.row_range(r) {
            if let Err(x) = ex.push(g.indices[e] as u64, src as u32, g.data[e]) {
                err.get_or_insert(x);
            }
        }
    }
    let batches = ex.finish();
    let rows = part.range(me);
    let nl = (rows.end - rows.start) as usize;
    let mut cnt = vec![0u64; nl + 1];
    let mut total = 0usize;
    for b in &batches {
        for &r in &b.rows {
            if (r as usize) < nl {
                cnt[r as usize + 1] += 1;
            }
        }
        total += b.rows.len();
    }
    for i in 0..nl {
        cnt[i + 1] += cnt[i];
    }
    let mut at = cnt.clone();
    let mut indices = vec![0u32; cnt[nl] as usize];
    let mut data = vec![0f32; cnt[nl] as usize];
    for b in batches {
        for k in 0..b.rows.len() {
            let r = b.rows[k] as usize;
            if r < nl {
                let p = at[r] as usize;
                indices[p] = b.cols[k];
                data[p] = b.vals[k];
                at[r] += 1;
            }
        }
    }
    // sort each row by source id (sources are distinct within a row of the transpose)
    let mut perm: Vec<(u32, f32)> = Vec::new();
    for r in 0..nl {
        let (a, b) = (cnt[r] as usize, cnt[r + 1] as usize);
        if indices[a..b].windows(2).all(|w| w[0] < w[1]) {
            continue;
        }
        perm.clear();
        perm.extend(
            indices[a..b]
                .iter()
                .copied()
                .zip(data[a..b].iter().copied()),
        );
        perm.sort_unstable_by_key(|p| p.0);
        for (k, (c, v)) in perm.iter().enumerate() {
            indices[a + k] = *c;
            data[a + k] = *v;
        }
    }
    if total != cnt[nl] as usize {
        err.get_or_insert(LsedaError::Comm(
            "transpose: records outside the local rows".into(),
        ));
    }
    let stats = TransposeStats {
        sent: ex.counters,
        received: total as u64,
    };
    match err {
        Some(e) => Err(e),
        None => Ok((
            LocalCsr {
                rows,
                indptr: cnt,
                indices,
                data,
            },
            stats,
        )),
    }
}
