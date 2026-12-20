//! [`TeamComm`]: a fixed-order all-reduce over a Lamellar team by one-sided gets.

#![allow(unsafe_code)]

use super::{Comm, CommError, ReduceOp};
use lamellar::array::prelude::*;
use std::sync::Arc;
use std::time::Instant;

/// Elements per round of [`TeamComm::allreduce_sum`]; longer buffers go in rounds of this many.
pub(crate) const ROUND: usize = 1 << 16;

/// Buffers (or rounds) of at most this many elements are reduced by an all-gather of every PE's contribution and a
/// local left fold (one barrier, `P n` elements fetched per PE). Longer ones use a reduce-scatter and an all-gather
/// (two barriers, about `2 n` elements fetched per PE). Both give the same bits.
pub const ALLGATHER_MAX: usize = 4096;

/// Per PE and slot: an input area and an output area of [`ROUND`] elements each.
const SLOT: usize = 2 * ROUND;
/// Two slots per PE.
const PER_PE: usize = 2 * SLOT;

/// Counters of a [`TeamComm`] (this PE).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct CommStats {
    /// calls of [`Comm::allreduce_sum`] with more than one PE
    pub allreduces: u64,
    /// elements reduced
    pub elements: u64,
    /// elements fetched from other PEs
    pub elements_fetched: u64,
    /// seconds in [`Comm::allreduce_sum`]
    pub t_allreduce: f64,
    /// calls of [`Comm::barrier`]
    pub barriers: u64,
}

/// A Lamellar team as a [`Comm`], with the library's own fixed-order all-reduce.
///
/// # Algorithm
///
/// Each PE owns two slots of a scratch `UnsafeArray<u64>` (f64 values travel as bit patterns; [`Comm::allreduce_u64`] uses
/// the same transport and order) and uses them alternately. To reduce a buffer, a PE writes
/// it into its current slot and enters a team barrier. Up to [`ALLGATHER_MAX`] elements, every PE then fetches all
/// PEs' contributions by one-sided gets and adds them in PE order (a left fold). Above that, PE `p` fetches and folds
/// only segment `p` of the buffer, writes the result to its output area, and after a second barrier every PE fetches
/// all segments. Either way element `i` of the result is `((x_0[i] + x_1[i]) + ...) + x_{P-1}[i]`, bitwise identical on
/// every PE and on every backend (shmem, UCX, libfabric, ROFI), and the same as [`super::left_fold`].
///
/// The alternating slots make a barrier at the end unnecessary: a PE overwrites a slot two calls later, after the
/// barrier of the call in between, which every PE enters only after it finished reading.
///
/// It bypasses the backends' native collectives (UCC, `fi_allreduce`, the ROFI collective), whose order may depend on
/// the message size and the backend. For speed without the ordering guarantee use `UnsafeArray::sum_all` directly.
///
/// # Rules
///
/// Collective; blocking (not from inside an active message or async task); one thread per PE at a time. Drop it on
/// every PE before the world.
pub struct TeamComm {
    team: Arc<LamellarTeam>,
    me: usize,
    np: usize,
    /// one transport for every element type: f64 values travel as their bit patterns
    scratch: UnsafeArray<u64>,
    calls: u64,
    stats: CommStats,
}

impl TeamComm {
    /// **Collective** (every PE of `team` calls it or none): allocate the scratch array (`4 * 2^16` words, 2 MiB, per
    /// PE) over `team`.
    pub fn new(team: &Arc<LamellarTeam>) -> Result<Self, CommError> {
        let me = team.team_pe_id().map_err(|_| CommError::NotInTeam)?;
        let np = team.num_pes();
        let scratch = UnsafeArray::<u64>::new(team, PER_PE * np, Distribution::Block).block();
        Ok(Self {
            team: team.clone(),
            me,
            np,
            scratch,
            calls: 0,
            stats: CommStats::default(),
        })
    }

    /// This PE's counters.
    pub fn stats(&self) -> &CommStats {
        &self.stats
    }

    /// The team.
    pub fn team(&self) -> &Arc<LamellarTeam> {
        &self.team
    }

    /// Fetch `len` elements at offset `off` of every PE's local block (this PE's from local memory), in PE order.
    fn gather_from_all(&mut self, off: usize, len: usize) -> Vec<Vec<u64>> {
        let tasks: Vec<Option<LamellarTask<Vec<u64>>>> = (0..self.np)
            .map(|p| {
                if p == self.me || len == 0 {
                    None
                } else {
                    // SAFETY: the range lies in PE p's block (off + len <= PER_PE). PE p wrote it before the barrier
                    // this PE has passed, and does not write it again before the next call's barrier, which this PE
                    // enters only after these gets completed (they are blocked on below).
                    Some(unsafe { self.scratch.get_buffer(p * PER_PE + off, len) }.spawn())
                }
            })
            .collect();
        let mut out = Vec::with_capacity(self.np);
        for (p, t) in tasks.into_iter().enumerate() {
            match t {
                Some(t) => {
                    out.push(t.block());
                    self.stats.elements_fetched += len as u64;
                }
                None if p == self.me => {
                    // SAFETY: this PE's own block; only this thread writes it, and not during this read.
                    let loc = unsafe { self.scratch.local_data() };
                    out.push(loc[off..off + len].to_vec());
                }
                None => out.push(Vec::new()),
            }
        }
        out
    }

    /// One round of at most [`ROUND`] elements.
    fn round(&mut self, ch: &mut [u64], op: &impl Fn(u64, u64) -> u64) -> Result<(), CommError> {
        let n = ch.len();
        let slot = (self.calls % 2) as usize * SLOT;
        self.calls += 1;
        {
            // SAFETY: this PE's own block, slot `slot`: the readers of its previous contents (two calls ago) finished
            // before they entered the barrier of the call in between, which this PE has passed.
            let loc = unsafe { self.scratch.mut_local_data() };
            loc[slot..slot + n].copy_from_slice(ch);
        }
        self.team.barrier();
        if n <= ALLGATHER_MAX {
            let parts = self.gather_from_all(slot, n);
            fold_into(ch, &parts, op)
        } else {
            let q = n.div_ceil(self.np);
            let seg = |p: usize| ((p * q).min(n), ((p + 1) * q).min(n));
            let (a, b) = seg(self.me);
            let parts = self.gather_from_all(slot + a, b - a);
            let mut mine = vec![0u64; b - a];
            // on an error, carry on to the second barrier (all or none of the collectives), then report it
            let mut res = fold_into(&mut mine, &parts, op);
            {
                // SAFETY: this PE's own output area of the slot; its readers (all-gather of two calls ago) finished
                // before the barrier of the call in between.
                let loc = unsafe { self.scratch.mut_local_data() };
                loc[slot + ROUND + a..slot + ROUND + b].copy_from_slice(&mine);
            }
            self.team.barrier();
            let tasks: Vec<Option<LamellarTask<Vec<u64>>>> = (0..self.np)
                .map(|p| {
                    let (a, b) = seg(p);
                    if p == self.me || b == a {
                        None
                    } else {
                        // SAFETY: PE p wrote its output segment before the barrier above and writes it again only
                        // in the call after next, after a barrier this PE enters once these gets completed.
                        Some(
                            unsafe {
                                self.scratch
                                    .get_buffer(p * PER_PE + slot + ROUND + a, b - a)
                            }
                            .spawn(),
                        )
                    }
                })
                .collect();
            for (p, t) in tasks.into_iter().enumerate() {
                let (a, b) = seg(p);
                if let Some(t) = t {
                    let v = t.block();
                    if v.len() == b - a {
                        ch[a..b].copy_from_slice(&v);
                    } else if res.is_ok() {
                        res = Err(CommError::Runtime("all-gather piece of the wrong length"));
                    }
                    self.stats.elements_fetched += (b - a) as u64;
                }
            }
            let (a, b) = seg(self.me);
            ch[a..b].copy_from_slice(&mine);
            res
        }
    }
}

/// `out[i] = op(op(parts[0][i], parts[1][i]), ...)`, a left fold in PE order.
fn fold_into(
    out: &mut [u64],
    parts: &[Vec<u64>],
    op: &impl Fn(u64, u64) -> u64,
) -> Result<(), CommError> {
    let Some((first, rest)) = parts.split_first() else {
        return Err(CommError::Runtime("no contributions"));
    };
    if first.len() != out.len() || rest.iter().any(|p| p.len() != out.len()) {
        return Err(CommError::Runtime("contribution of the wrong length"));
    }
    out.copy_from_slice(first);
    for p in rest {
        for (o, x) in out.iter_mut().zip(p) {
            *o = op(*o, *x);
        }
    }
    Ok(())
}

impl TeamComm {
    /// Every round of a reduction of `buf` (as words) with `op`.
    fn reduce_words(
        &mut self,
        buf: &mut [u64],
        op: impl Fn(u64, u64) -> u64,
    ) -> Result<(), CommError> {
        if self.np == 1 {
            return Ok(());
        }
        let t0 = Instant::now();
        let mut res = Ok(());
        for ch in buf.chunks_mut(ROUND) {
            // every PE runs every round (same length everywhere), even after a local error, so that the barriers match
            let r = self.round(ch, &op);
            if res.is_ok() {
                res = r;
            }
        }
        self.stats.allreduces += 1;
        self.stats.elements += buf.len() as u64;
        self.stats.t_allreduce += t0.elapsed().as_secs_f64();
        res
    }
}

impl Comm for TeamComm {
    fn rank(&self) -> usize {
        self.me
    }
    fn size(&self) -> usize {
        self.np
    }
    fn allreduce_sum(&mut self, buf: &mut [f64]) -> Result<(), CommError> {
        // f64 <-> u64 bit patterns: the same size and alignment, so the cast is free
        let words: &mut [u64] = bytemuck::cast_slice_mut(buf);
        self.reduce_words(words, |a, b| {
            (f64::from_bits(a) + f64::from_bits(b)).to_bits()
        })
    }
    fn allreduce_u64(&mut self, buf: &mut [u64], op: ReduceOp) -> Result<(), CommError> {
        self.reduce_words(buf, move |a, b| op.apply(a, b))
    }
    fn barrier(&mut self) -> Result<(), CommError> {
        self.stats.barriers += 1;
        self.team.barrier();
        Ok(())
    }
}
