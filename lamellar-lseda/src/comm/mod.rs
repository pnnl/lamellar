//! Communication building blocks (feature `lamellar`), all of the "aggregate per destination, one message per
//! batch" kind; no per-element remote operation is issued anywhere in the crate.
//!
//! - [`Exchange`]: send `(row, col, value)` records to the owner of `row`; each sender buffers records per
//!   destination PE and flushes a buffer as one active message when it holds `batch` records (or at the end). The
//!   receiver appends whole batches to an inbox; the order of batches is not deterministic, so consumers sort
//!   (the transpose sorts every row by source id, which makes its result independent of arrival order).
//! - [`Gather`]: fetch rows (`width` f32 each) of a distributed table by global id. The owner publishes a snapshot
//!   of its rows ([`Gather::publish`], collective), requesters send one active message per destination PE carrying
//!   the sorted local offsets they need and receive the rows back. The layout's on-demand mode (E2) uses it for
//!   the positions of remote neighbours and negative samples.
//! - [`LiveTable`]: rows that every PE reads and adds to without coordination (atomic f32 adds on arrival), for
//!   the uncoordinated layout mode E3.
//!
//! Both are collective objects (created with a [`Darc`] on the team) and blocking SPMD calls: one thread per PE, not
//! from inside an active message.

use crate::error::LsedaError;
use lamellar::active_messaging::prelude::*;
use lamellar::darc::prelude::*;
use lamellar::{LamellarTask, LamellarTeam};
use lamellar_solvers::layout::Partition;
use std::sync::{Arc, Mutex, RwLock};

mod live;
pub use live::{LiveStore, LiveTable};

/// One batch of records for one destination PE (local row offsets at the destination).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Batch {
    /// local row offset at the destination
    pub rows: Vec<u32>,
    /// column (global id)
    pub cols: Vec<u32>,
    /// value
    pub vals: Vec<f32>,
}

impl Batch {
    fn len(&self) -> usize {
        self.rows.len()
    }
}

/// The receiving side of an [`Exchange`]: batches as they arrived.
#[derive(Debug, Default)]
pub struct Inbox {
    batches: Mutex<Vec<Batch>>,
}

#[lamellar::AmData(Clone, Debug)]
struct PushBatchAm {
    inbox: Darc<Inbox>,
    batch: Batch,
}

#[lamellar::am]
impl LamellarAM for PushBatchAm {
    async fn exec(self) {
        let b = self.batch.clone();
        if let Ok(mut v) = self.inbox.batches.lock() {
            v.push(b);
        }
    }
}

/// Traffic counters of a communication object on this PE.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct CommCounters {
    /// active messages sent
    pub messages: u64,
    /// records (or rows) sent or requested
    pub records: u64,
    /// payload bytes sent (records x record size; requests and replies for a gather)
    pub bytes: u64,
}

/// Records to the owners of their rows (see the [module documentation](self)).
pub struct Exchange {
    team: Arc<LamellarTeam>,
    part: Partition,
    inbox: Darc<Inbox>,
    bufs: Vec<Batch>,
    batch: usize,
    pending: Vec<LamellarTask<()>>,
    /// traffic of this PE
    pub counters: CommCounters,
}

impl Exchange {
    /// **Collective.** An exchange over `part` (rows by global id) with batches of `batch` records (>= 1).
    pub fn new(
        team: &Arc<LamellarTeam>,
        part: Partition,
        batch: usize,
    ) -> Result<Self, LsedaError> {
        if part.np() != team.num_pes() {
            return Err(LsedaError::InvalidArgument(
                "partition does not match the team".into(),
            ));
        }
        let inbox = Darc::new(team, Inbox::default())
            .block()
            .map_err(|e| LsedaError::Comm(format!("Darc: {e:?}")))?;
        let np = part.np();
        Ok(Self {
            team: team.clone(),
            part,
            inbox,
            bufs: (0..np).map(|_| Batch::default()).collect(),
            batch: batch.max(1),
            pending: Vec::new(),
            counters: CommCounters::default(),
        })
    }

    /// Queue record `(row, col, val)` for the owner of global row `row`.
    #[inline]
    pub fn push(&mut self, row: u64, col: u32, val: f32) -> Result<(), LsedaError> {
        let p = self.part.owner(row).ok_or_else(|| {
            LsedaError::InvalidArgument(format!("row {row} outside the partition"))
        })?;
        let lo = self.part.range(p).start;
        let b = &mut self.bufs[p];
        b.rows.push((row - lo) as u32);
        b.cols.push(col);
        b.vals.push(val);
        if b.len() >= self.batch {
            self.flush_one(p);
        }
        Ok(())
    }

    fn flush_one(&mut self, p: usize) {
        let b = std::mem::take(&mut self.bufs[p]);
        if b.len() == 0 {
            return;
        }
        self.counters.messages += 1;
        self.counters.records += b.len() as u64;
        self.counters.bytes += 12 * b.len() as u64;
        let am = PushBatchAm {
            inbox: self.inbox.clone(),
            batch: b,
        };
        self.pending.push(self.team.exec_am_pe(p, am).spawn());
    }

    /// **Collective.** Flush every buffer, wait until every PE's records have arrived, and return this PE's batches
    /// (in arrival order). The exchange can be reused afterwards.
    pub fn finish(&mut self) -> Vec<Batch> {
        for p in 0..self.bufs.len() {
            self.flush_one(p);
        }
        for t in self.pending.drain(..) {
            t.block();
        }
        self.team.barrier();
        let out = match self.inbox.batches.lock() {
            Ok(mut v) => std::mem::take(&mut *v),
            Err(_) => Vec::new(),
        };
        self.team.barrier();
        out
    }
}

/// The owner side of a [`Gather`]: a snapshot of its rows.
#[derive(Debug, Default)]
pub struct Snapshot {
    rows: RwLock<Vec<f32>>,
}

#[lamellar::AmData(Clone, Debug)]
struct GatherAm {
    snap: Darc<Snapshot>,
    width: u32,
    offsets: Vec<u32>,
}

#[lamellar::am]
impl LamellarAM for GatherAm {
    async fn exec(self) -> Vec<f32> {
        let w = self.width as usize;
        let mut out = Vec::with_capacity(self.offsets.len() * w);
        if let Ok(rows) = self.snap.rows.read() {
            for &o in &self.offsets {
                let s = o as usize * w;
                match rows.get(s..s + w) {
                    Some(r) => out.extend_from_slice(r),
                    None => out.extend(std::iter::repeat_n(f32::NAN, w)),
                }
            }
        }
        out
    }
}

/// Rows of a distributed f32 table by global id (see the [module documentation](self)).
pub struct Gather {
    team: Arc<LamellarTeam>,
    part: Partition,
    width: usize,
    snap: Darc<Snapshot>,
    max_per_message: usize,
    /// traffic of this PE (requests sent and rows received)
    pub counters: CommCounters,
}

impl Gather {
    /// **Collective.** A gather over rows `part`, `width` f32 per row; requests are split into messages of at most
    /// `max_per_message` rows.
    pub fn new(
        team: &Arc<LamellarTeam>,
        part: Partition,
        width: usize,
        max_per_message: usize,
    ) -> Result<Self, LsedaError> {
        if part.np() != team.num_pes() || width == 0 {
            return Err(LsedaError::InvalidArgument(
                "partition does not match the team, or width 0".into(),
            ));
        }
        let snap = Darc::new(team, Snapshot::default())
            .block()
            .map_err(|e| LsedaError::Comm(format!("Darc: {e:?}")))?;
        Ok(Self {
            team: team.clone(),
            part,
            width,
            snap,
            max_per_message: max_per_message.max(1),
            counters: CommCounters::default(),
        })
    }

    /// **Collective.** Publish this PE's rows (`local.len() == width * rows owned`): after the call every PE may
    /// request them, until the next `publish`. The barrier at the start makes sure that no request of the previous
    /// round is still being served.
    pub fn publish(&mut self, local: &[f32]) {
        self.team.barrier();
        if let Ok(mut v) = self.snap.rows.write() {
            v.clear();
            v.extend_from_slice(local);
        }
        self.team.barrier();
    }

    /// The published rows of this PE.
    pub fn with_local<R>(&self, f: impl FnOnce(&[f32]) -> R) -> R {
        match self.snap.rows.read() {
            Ok(v) => f(&v),
            Err(_) => f(&[]),
        }
    }

    /// One-sided (not collective): the rows `ids` (global, strictly increasing, none owned by this PE), `width`
    /// values each in the order of `ids`. One message per destination PE (or per `max_per_message` rows), all in
    /// flight together.
    pub fn fetch(&mut self, ids: &[u64]) -> Result<Vec<f32>, LsedaError> {
        let w = self.width;
        let mut out = vec![0f32; ids.len() * w];
        let mut tasks: Vec<(usize, usize, LamellarTask<Vec<f32>>)> = Vec::new();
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
            let offsets: Vec<u32> = ids[a..b].iter().map(|&g| (g - r.start) as u32).collect();
            self.counters.messages += 1;
            self.counters.records += (b - a) as u64;
            self.counters.bytes += (4 * (b - a) + 4 * w * (b - a)) as u64;
            let am = GatherAm {
                snap: self.snap.clone(),
                width: w as u32,
                offsets,
            };
            tasks.push((a, b, self.team.exec_am_pe(p, am).spawn()));
            a = b;
        }
        for (a, b, t) in tasks {
            let v = t.block();
            if v.len() != (b - a) * w {
                return Err(LsedaError::Comm("gather reply of the wrong length".into()));
            }
            out[a * w..b * w].copy_from_slice(&v);
        }
        Ok(out)
    }

    /// Rows per message.
    pub fn max_per_message(&self) -> usize {
        self.max_per_message
    }
}
