//! [`Redistribute`]: move a grid field between two box decompositions of the same grid over one team (feature
//! `lamellar`), the inter-layout transfer of multigrid agglomeration ([`crate::mg::Agglomeration`]).
//!
//! Every PE `p` of the team has a source box `src[p]` and a destination box `dst[p]` (either may be empty); the
//! source boxes are disjoint, and every point of a destination box lies in some source box. One exchange:
//!
//! 1. each PE packs, for every destination PE `q` (in rank order), the intersection `src[me] ∩ dst[q]` row-major into
//!    this exchange's slot of a published `UnsafeArray<f64>` (local stores);
//! 2. a team barrier;
//! 3. each PE spawns one get per source PE whose box meets its destination box, into a registered receive buffer
//!    (its own piece is copied from its slot), and blocks on all of them;
//! 4. it unpacks the pieces into its destination box, row-major.
//!
//! Publish-pull with two slots and no release barrier, the [`crate::halo`] rule: a writer rewrites slot `s` at
//! exchange `e + 2` only after the barrier of exchange `e + 1`, which every reader enters only after its gets of
//! exchange `e` completed. Values are copied, never combined, so the result is bitwise the source data.

#![allow(unsafe_code)]

use crate::grid::IndexBox;
use crate::halo::HaloStats;
use lamellar::LamellarTeam;
use lamellar::array::prelude::*;
use lamellar::memregion::prelude::{LamellarBuffer, OneSidedMemoryRegion, RemoteMemoryRegion};
use lamellar_solvers::dist::DistError;
use std::sync::Arc;
use std::time::Instant;

/// One piece: the region `b` of the grid, at word offset `off` of a slot (the sender's for a receive).
#[derive(Clone, Copy, Debug)]
struct Piece<const D: usize> {
    pe: usize,
    b: IndexBox<D>,
    off: usize,
    words: usize,
}

/// The intersection of two boxes (possibly empty).
fn inter<const D: usize>(a: &IndexBox<D>, b: &IndexBox<D>) -> IndexBox<D> {
    let lo: [u64; D] = std::array::from_fn(|d| a.lo[d].max(b.lo[d]));
    let hi: [u64; D] = std::array::from_fn(|d| a.hi[d].min(b.hi[d]).max(lo[d]));
    IndexBox { lo, hi }
}

fn strides<const D: usize>(ext: [usize; D]) -> [usize; D] {
    let mut s = [1usize; D];
    for d in (0..D.saturating_sub(1)).rev() {
        s[d] = s[d + 1] * ext[d + 1];
    }
    s
}

/// For every point of `r` (row-major), its index in the row-major data of box `outer` (which contains `r`).
fn for_each_in<const D: usize>(
    r: &IndexBox<D>,
    outer: &IndexBox<D>,
    mut f: impl FnMut(usize, usize),
) {
    let ext = r.extent();
    let n: usize = ext.iter().product();
    if n == 0 {
        return;
    }
    let rs = strides(ext);
    let os = strides(outer.extent());
    for k in 0..n {
        let mut idx = 0;
        for d in 0..D {
            let i = (k / rs[d]) % ext[d];
            idx += (r.lo[d] - outer.lo[d]) as usize * os[d] + i * os[d];
        }
        f(k, idx);
    }
}

/// The pieces PE `p` sends (to every destination in rank order) with their offsets in `p`'s slot, and the total.
fn sends_of<const D: usize>(
    p: usize,
    src: &[IndexBox<D>],
    dst: &[IndexBox<D>],
) -> (Vec<Piece<D>>, usize) {
    let mut off = 0;
    let mut v = Vec::new();
    if src[p].is_empty() {
        return (v, 0);
    }
    for (q, db) in dst.iter().enumerate() {
        let b = inter(&src[p], db);
        let words = b.len();
        if words > 0 {
            v.push(Piece {
                pe: q,
                b,
                off,
                words,
            });
            off += words;
        }
    }
    (v, off)
}

/// A box-to-box redistribution over a team (module documentation).
pub(crate) struct Redistribute<const D: usize> {
    team: Arc<LamellarTeam>,
    me: usize,
    src: IndexBox<D>,
    dst: IndexBox<D>,
    sends: Vec<Piece<D>>,
    recvs: Vec<Piece<D>>,
    slot_words: usize,
    buf: UnsafeArray<f64>,
    recv: OneSidedMemoryRegion<f64>,
    epoch: u64,
    stats: HaloStats,
}

impl<const D: usize> std::fmt::Debug for Redistribute<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redistribute")
            .field("src", &self.src)
            .field("dst", &self.dst)
            .field("recvs", &self.recvs.len())
            .finish()
    }
}

impl<const D: usize> Redistribute<D> {
    /// **Collective** over `team` (every PE, the same `src` and `dst`, one box per team rank). Checks that every
    /// destination point has a source (`Invalid` otherwise, after the collective allocation, on every PE alike: the
    /// check uses only the arguments).
    pub(crate) fn new(
        team: &Arc<LamellarTeam>,
        src: &[IndexBox<D>],
        dst: &[IndexBox<D>],
    ) -> Result<Self, DistError> {
        let me = team.team_pe_id().map_err(|_| DistError::NotInTeam)?;
        let np = team.num_pes();
        let ok = src.len() == np && dst.len() == np;
        // the largest slot of any PE (every PE computes the same)
        let slot_words = if ok {
            (0..np)
                .map(|p| sends_of(p, src, dst).1)
                .max()
                .unwrap_or(0)
                .max(1)
        } else {
            1
        };
        let buf = UnsafeArray::<f64>::new(team, np * 2 * slot_words, Distribution::Block).block();
        if !ok {
            return Err(DistError::Runtime("redistribute: one box per team PE"));
        }
        let (sends, _) = sends_of(me, src, dst);
        let mut recvs = Vec::new();
        let mut covered = 0usize;
        for p in 0..np {
            let b = inter(&src[p], &dst[me]);
            if b.is_empty() {
                continue;
            }
            let (ps, _) = sends_of(p, src, dst);
            let Some(pc) = ps.iter().find(|s| s.pe == me) else {
                return Err(DistError::Runtime("redistribute: inconsistent pieces"));
            };
            covered += pc.words;
            recvs.push(Piece {
                pe: p,
                b,
                off: pc.off,
                words: pc.words,
            });
        }
        if covered != dst[me].len() {
            return Err(DistError::Runtime(
                "redistribute: a destination point without a source",
            ));
        }
        let rw: usize = recvs.iter().map(|r| r.words).sum();
        let recv = team.alloc_one_sided_mem_region::<f64>(rw.max(1));
        team.barrier();
        Ok(Self {
            team: team.clone(),
            me,
            src: src[me],
            dst: dst[me],
            sends,
            recvs,
            slot_words,
            buf,
            recv,
            epoch: 0,
            stats: HaloStats::default(),
        })
    }

    /// The counters (pack, barrier, gets; `exchanges`, `gets`, `bytes_fetched`, `t_pack`, `t_sync`, `t_wait`).
    pub(crate) fn stats(&self) -> &HaloStats {
        &self.stats
    }

    /// **Collective** over the team: `x` is this PE's source box (row-major), `y` its destination box. A wrong
    /// length aborts (the callers' lengths come from the same boxes).
    pub(crate) fn exchange(&mut self, x: &[f64], y: &mut [f64]) {
        if x.len() != self.src.len() || y.len() != self.dst.len() {
            crate::error::fatal("redistribute: a block of the wrong length");
        }
        let e = self.epoch;
        self.epoch += 1;
        self.stats.exchanges += 1;
        let slot = (e % 2) as usize * self.slot_words;
        let t0 = Instant::now();
        {
            // SAFETY: this PE's own block, slot `slot`; its readers of exchange e - 2 finished their gets before
            // the barrier of exchange e - 1 (module documentation).
            let loc = unsafe { self.buf.mut_local_data() };
            for s in &self.sends {
                let out = &mut loc[slot + s.off..slot + s.off + s.words];
                for_each_in(&s.b, &self.src, |k, i| out[k] = x[i]);
            }
        }
        let t1 = Instant::now();
        self.stats.t_pack += (t1 - t0).as_secs_f64();
        self.team.barrier();
        let t2 = Instant::now();
        self.stats.t_sync += (t2 - t1).as_secs_f64();
        let mut tasks = Vec::new();
        {
            // SAFETY: the region is this transfer's own receive buffer; each sub-buffer is written only by its get
            // and read only after every get completed (blocked on below).
            let mut lb = unsafe { LamellarBuffer::from_one_sided_memory_region(self.recv.clone()) };
            for r in &self.recvs {
                let tail = lb.split_off(r.words);
                let head = std::mem::replace(&mut lb, tail);
                if r.pe == self.me {
                    drop(head);
                    continue;
                }
                // SAFETY: the range lies in PE r.pe's block (slot + off + words <= 2 slot_words); the sender wrote
                // it before the barrier this PE has passed and rewrites it only after the next barrier, which this
                // PE enters after these gets completed.
                let h = unsafe { self.buf.get_into_buffer_pe(r.pe, slot + r.off, head) };
                tasks.push(h.spawn());
                self.stats.gets += 1;
                self.stats.bytes_fetched += (r.words * 8) as u64;
            }
            drop(lb);
        }
        for t in tasks {
            t.block();
        }
        self.stats.t_wait += t2.elapsed().as_secs_f64();
        // SAFETY: every get into the region completed above; the own slot is read after its packing.
        let words = unsafe { self.recv.as_slice() };
        let loc = unsafe { self.buf.local_data() };
        let mut pos = 0;
        for r in &self.recvs {
            let piece = if r.pe == self.me {
                &loc[slot + r.off..slot + r.off + r.words]
            } else {
                &words[pos..pos + r.words]
            };
            for_each_in(&r.b, &self.dst, |k, i| y[i] = piece[k]);
            pos += r.words;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_cover() {
        let b = |lo: [u64; 2], hi: [u64; 2]| IndexBox { lo, hi };
        let src = vec![b([0, 0], [2, 4]), b([2, 0], [4, 4])];
        let dst = vec![b([0, 0], [4, 4]), b([0, 0], [0, 0])];
        let (s0, n0) = sends_of(0, &src, &dst);
        let (s1, n1) = sends_of(1, &src, &dst);
        assert_eq!((s0.len(), n0, s1.len(), n1), (1, 8, 1, 8));
        let mut seen = [0; 16];
        for (p, s) in [s0[0], s1[0]].iter().enumerate() {
            for_each_in(&s.b, &dst[0], |_, i| seen[i] += 1);
            let _ = p;
        }
        assert!(seen.iter().all(|&c| c == 1));
    }
}
