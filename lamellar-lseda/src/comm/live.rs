//! [`LiveTable`]: a distributed f32 table that every PE reads and adds to without coordination (layout mode E3).
//!
//! Each PE owns its rows as atomic f32 bit patterns in a [`Darc`]. Reads of remote rows are one active message per
//! destination PE carrying the local offsets (as [`super::Gather`], but from the live values, not a snapshot);
//! additions to remote rows are fire-and-forget active messages applied with compare-and-swap adds on arrival,
//! possibly while the owner is working on its rows. Nothing orders a read against concurrent additions, so results
//! are not reproducible: the mode that uses it is labelled nondeterministic.

use super::CommCounters;
use crate::error::LsedaError;
use lamellar::active_messaging::prelude::*;
use lamellar::darc::prelude::*;
use lamellar::{LamellarTask, LamellarTeam};
use lamellar_solvers::layout::Partition;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// The owner side: this PE's rows.
#[derive(Debug, Default)]
pub struct LiveStore {
    vals: Vec<AtomicU32>,
}

impl LiveStore {
    #[inline]
    fn add(&self, i: usize, v: f32) {
        if let Some(a) = self.vals.get(i) {
            let mut cur = a.load(Ordering::Relaxed);
            loop {
                let new = (f32::from_bits(cur) + v).to_bits();
                match a.compare_exchange_weak(cur, new, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => break,
                    Err(x) => cur = x,
                }
            }
        }
    }
}

#[lamellar::AmData(Clone, Debug)]
struct LiveReadAm {
    store: Darc<LiveStore>,
    width: u32,
    offsets: Vec<u32>,
}

#[lamellar::am]
impl LamellarAM for LiveReadAm {
    async fn exec(self) -> Vec<f32> {
        let w = self.width as usize;
        let mut out = Vec::with_capacity(self.offsets.len() * w);
        for &o in &self.offsets {
            for d in 0..w {
                out.push(
                    self.store
                        .vals
                        .get(o as usize * w + d)
                        .map_or(f32::NAN, |a| f32::from_bits(a.load(Ordering::Relaxed))),
                );
            }
        }
        out
    }
}

#[lamellar::AmData(Clone, Debug)]
struct LiveAddAm {
    store: Darc<LiveStore>,
    width: u32,
    offsets: Vec<u32>,
    vals: Vec<f32>,
}

#[lamellar::am]
impl LamellarAM for LiveAddAm {
    async fn exec(self) {
        let w = self.width as usize;
        for (k, &o) in self.offsets.iter().enumerate() {
            for d in 0..w {
                self.store.add(o as usize * w + d, self.vals[k * w + d]);
            }
        }
    }
}

/// A distributed table of live f32 rows that every PE reads and adds to without coordination (layout mode E3).
pub struct LiveTable {
    team: Arc<LamellarTeam>,
    part: Partition,
    width: usize,
    store: Darc<LiveStore>,
    max_per_message: usize,
    pending: Vec<LamellarTask<()>>,
    /// traffic of this PE (reads and additions)
    pub counters: CommCounters,
}

impl LiveTable {
    /// **Collective.** A table over rows `part`, `width` f32 per row, this PE's rows initialized from `local`.
    pub fn new(
        team: &Arc<LamellarTeam>,
        part: Partition,
        width: usize,
        max_per_message: usize,
        local: &[f32],
    ) -> Result<Self, LsedaError> {
        let me = team
            .team_pe_id()
            .map_err(|_| LsedaError::Comm("not in team".into()))?;
        let ok = part.np() == team.num_pes() && width > 0 && local.len() == part.len_of(me) * width;
        let store = LiveStore {
            vals: local.iter().map(|v| AtomicU32::new(v.to_bits())).collect(),
        };
        let store = Darc::new(team, store)
            .block()
            .map_err(|e| LsedaError::Comm(format!("Darc: {e:?}")))?;
        team.barrier();
        if !ok {
            return Err(LsedaError::InvalidArgument(
                "live table: partition, width or local rows do not match".into(),
            ));
        }
        Ok(Self {
            team: team.clone(),
            part,
            width,
            store,
            max_per_message: max_per_message.max(1),
            pending: Vec::new(),
            counters: CommCounters::default(),
        })
    }

    /// This PE's rows now.
    pub fn load_local(&self, out: &mut [f32]) {
        for (o, a) in out.iter_mut().zip(&self.store.vals) {
            *o = f32::from_bits(a.load(Ordering::Relaxed));
        }
    }

    /// Add `delta` to this PE's rows (element-wise; atomic against concurrent remote additions).
    pub fn add_local(&self, delta: &[f32]) {
        for (i, &v) in delta.iter().enumerate() {
            if v != 0.0 {
                self.store.add(i, v);
            }
        }
    }

    /// The owner groups of `ids` (strictly increasing, remote): `(owner, first row, a, b)` for `ids[a..b]`.
    fn groups(&self, ids: &[u64]) -> Result<Vec<(usize, u64, usize, usize)>, LsedaError> {
        let mut out = Vec::new();
        let mut a = 0usize;
        while a < ids.len() {
            let p = self
                .part
                .owner(ids[a])
                .ok_or_else(|| LsedaError::InvalidArgument(format!("id {} outside", ids[a])))?;
            let r = self.part.range(p);
            let mut b = a;
            while b < ids.len() && ids[b] < r.end && b - a < self.max_per_message {
                b += 1;
            }
            out.push((p, r.start, a, b));
            a = b;
        }
        Ok(out)
    }

    /// One-sided: the current rows `ids` (global, strictly increasing, none owned by this PE), in that order.
    pub fn fetch(&mut self, ids: &[u64]) -> Result<Vec<f32>, LsedaError> {
        let w = self.width;
        let mut out = vec![0f32; ids.len() * w];
        let mut tasks = Vec::new();
        for (p, lo, a, b) in self.groups(ids)? {
            let offsets: Vec<u32> = ids[a..b].iter().map(|&g| (g - lo) as u32).collect();
            self.counters.messages += 1;
            self.counters.records += (b - a) as u64;
            self.counters.bytes += (4 * (b - a) * (1 + w)) as u64;
            let am = LiveReadAm {
                store: self.store.clone(),
                width: w as u32,
                offsets,
            };
            tasks.push((a, b, self.team.exec_am_pe(p, am).spawn()));
        }
        for (a, b, t) in tasks {
            let v = t.block();
            if v.len() != (b - a) * w {
                return Err(LsedaError::Comm(
                    "live read reply of the wrong length".into(),
                ));
            }
            out[a * w..b * w].copy_from_slice(&v);
        }
        Ok(out)
    }

    /// One-sided, fire-and-forget: add `delta` (`width` per id) to the rows `ids` (strictly increasing, remote).
    /// Rows whose delta is all zero are skipped. [`Self::flush`] waits for the additions sent so far.
    pub fn add_remote(&mut self, ids: &[u64], delta: &[f32]) -> Result<(), LsedaError> {
        let w = self.width;
        for (p, lo, a, b) in self.groups(ids)? {
            let mut offsets = Vec::new();
            let mut vals = Vec::new();
            for i in a..b {
                let row = &delta[i * w..(i + 1) * w];
                if row.iter().any(|&v| v != 0.0) {
                    offsets.push((ids[i] - lo) as u32);
                    vals.extend_from_slice(row);
                }
            }
            if offsets.is_empty() {
                continue;
            }
            self.counters.messages += 1;
            self.counters.records += offsets.len() as u64;
            self.counters.bytes += (4 * offsets.len() * (1 + w)) as u64;
            let am = LiveAddAm {
                store: self.store.clone(),
                width: w as u32,
                offsets,
                vals,
            };
            self.pending.push(self.team.exec_am_pe(p, am).spawn());
        }
        Ok(())
    }

    /// Wait until the additions this PE sent have been applied.
    pub fn flush(&mut self) {
        for t in self.pending.drain(..) {
            t.block();
        }
    }

    /// **Collective.** [`Self::flush`] and a barrier: afterwards every addition of every PE has been applied.
    pub fn quiesce(&mut self) {
        self.flush();
        self.team.barrier();
    }
}
