//! [`GridHalo`]: the halo exchange of a box-decomposed grid (feature `lamellar`): pack, publish, pull.
//!
//! # One exchange (PE `q` sends to its neighbour `p`)
//!
//! 1. `q` packs, for every neighbour direction, the region that neighbour needs (faces, and with
//!    [`Reach::All`] edges and corners, `width` layers deep) into this exchange's slot of
//!    a published `UnsafeArray<f64>` (local stores; scalars as `f64` words).
//! 2. Synchronization: a team barrier ([`HaloSync::TeamBarrier`], the default), or the 8-byte epoch flags of
//!    [`HaloSync::NeighbourFlag`].
//! 3. `p` spawns one get per neighbour direction (in pieces of at most `get_piece_bytes`) into its **registered**
//!    ghost buffer: one one-sided memory region allocated once, sub-sliced per direction, so the gets land in
//!    registered memory (no staging, no per-exchange allocation).
//! 4. The caller's `interior` runs while the gets are in flight.
//! 5. `p` blocks on every spawned get (never drops one to cancel), copies the directions whose neighbour is itself
//!    (a periodic dimension with one slab) from its own slot, and runs the caller's `shell` with a [`Ghosts`] view.
//! 6. No release barrier: the two slots alternate.
//!
//! # The two-slot argument
//!
//! A writer rewrites slot `s` at exchange `e + 2` only after the synchronization of exchange `e + 1`, which every
//! reader enters only after its gets of exchange `e` completed: (i) every PE takes part in every exchange; (ii) a PE
//! blocks on all spawned gets before its next synchronization on every path (`interior` is `FnOnce` and cannot skip
//! the wait; a wrong-length input still synchronizes and waits on zero gets); (iii) a `GridHalo` and a
//! `comm::TeamComm` never share arrays. The rule is `TeamComm`'s (no release barrier), not `dist::Halo`'s.
//!
//! # Neighbour flags ([`HaloSync::NeighbourFlag`], an option; the team barrier stays the default)
//!
//! Each PE owns two `u64` words in a flag array: `ready` and `ack`, written only by their owner with local stores
//! and read by its neighbours with one-sided gets (pull only). Exchange `e` (counting from 0): the writer first
//! waits until every reader's `ack >= e - 1` (they finished reading exchange `e - 2`, the same slot), packs, issues
//! a release fence and stores `ready = e + 1`; a reader waits for the writer's `ready >= e + 1` (never `==`: the
//! writer may already be one exchange ahead, in the other slot), issues an acquire fence, gets the data, and after
//! its gets completed stores `ack = e + 1`. Polling has a deadline (`flag_timeout_s`) and reports a timeout instead
//! of hanging. A PE whose wait timed out publishes a poison value in both words instead of `ready`/`ack`, so a
//! neighbour fails its next wait on it instead of reading an unpacked slot, and the failure spreads to every PE of
//! the team (one neighbour hop per exchange). Inside a grid operator ([`crate::stencil::StencilOperator`],
//! whose error type is `Infallible`) a failed exchange is fatal: **a timeout aborts the team** (the process aborts
//! with a message naming the timeout or the failed neighbour, and the launcher ends the job). `stress` adds a seeded delay before each `ready` store, to shake out ordering bugs in tests. The
//! runtime's point-to-point signal (0.10) is to replace the flag words.

#![allow(unsafe_code)]

use crate::grid::GridLayout;
use crate::kernels::{GridKernels, HostGrid};
use crate::stencil::Reach;
use lamellar::LamellarTeam;
use lamellar::array::prelude::*;
use lamellar::memregion::prelude::{LamellarBuffer, OneSidedMemoryRegion, RemoteMemoryRegion};
use lamellar_solvers::Scalar;
use lamellar_solvers::dist::DistError;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The synchronization of an exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum HaloSync {
    /// one team barrier per exchange (the default)
    #[default]
    TeamBarrier,
    /// 8-byte epoch flags between neighbours (module documentation); an option until it is measured
    NeighbourFlag,
}

/// The flag value a PE publishes (in both words) after a failed [`HaloSync::NeighbourFlag`] exchange; epochs never
/// reach it.
const POISON: u64 = u64::MAX;

/// Options of a [`GridHalo`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
#[must_use]
pub struct GridHaloOpts {
    /// the synchronization
    pub sync: HaloSync,
    /// run `interior` while the gets are in flight (default `true`); `false` waits for the gets first
    pub overlap: bool,
    /// largest single get in bytes (default 4 MiB), a pipelining knob
    pub get_piece_bytes: usize,
    /// [`HaloSync::NeighbourFlag`]: seconds before a flag wait reports a timeout (default 120). Inside a grid
    /// operator a timeout aborts the team (see the [module documentation](self)); after a failed exchange the
    /// halo is not to be used again.
    pub flag_timeout_s: f64,
    /// [`HaloSync::NeighbourFlag`]: a seeded delay of up to 200 microseconds before each `ready` store (tests)
    pub stress: bool,
}

impl Default for GridHaloOpts {
    fn default() -> Self {
        Self {
            sync: HaloSync::TeamBarrier,
            overlap: true,
            get_piece_bytes: 4 << 20,
            flag_timeout_s: 120.0,
            stress: false,
        }
    }
}

impl GridHaloOpts {
    /// Set [`Self::sync`].
    pub fn with_sync(mut self, s: HaloSync) -> Self {
        self.sync = s;
        self
    }
    /// Set [`Self::overlap`].
    pub fn with_overlap(mut self, v: bool) -> Self {
        self.overlap = v;
        self
    }
    /// Set [`Self::get_piece_bytes`] (at least 8).
    pub fn with_get_piece_bytes(mut self, v: usize) -> Self {
        self.get_piece_bytes = v.max(8);
        self
    }
    /// Set [`Self::stress`].
    pub fn with_stress(mut self, v: bool) -> Self {
        self.stress = v;
        self
    }
}

/// Counters and timings of a [`GridHalo`] on this PE.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct HaloStats {
    /// exchanges
    pub exchanges: u64,
    /// gets issued (pieces)
    pub gets: u64,
    /// bytes fetched from other PEs
    pub bytes_fetched: u64,
    /// seconds packing
    pub t_pack: f64,
    /// seconds in the synchronization
    pub t_sync: f64,
    /// seconds in `interior`
    pub t_interior: f64,
    /// seconds waiting for the gets after `interior`
    pub t_wait: f64,
    /// seconds in `shell`
    pub t_shell: f64,
}

/// The number of neighbour directions of a `D`-dimensional box (`3^D`, the centre included).
pub(crate) fn ndirs<const D: usize>() -> usize {
    3usize.pow(D as u32)
}

/// The offset of direction code `k` (digit `d` = `(k / 3^d) % 3 - 1`).
pub(crate) fn dir_offset<const D: usize>(k: usize) -> [i8; D] {
    let mut o = [0i8; D];
    let mut r = k;
    for v in o.iter_mut() {
        *v = (r % 3) as i8 - 1;
        r /= 3;
    }
    o
}

/// The code of an offset.
pub(crate) fn dir_code<const D: usize>(o: [i8; D]) -> usize {
    let mut k = 0;
    for d in (0..D).rev() {
        k = k * 3 + (o[d] + 1) as usize;
    }
    k
}

/// Whether the halo of `reach` includes direction `o` (not the centre).
fn wanted<const D: usize>(o: [i8; D], reach: Reach) -> bool {
    let nz = o.iter().filter(|&&v| v != 0).count();
    nz >= 1 && (reach == Reach::All || nz == 1)
}

/// The region of a box of extents `ext` that the receiver in direction `o` needs (`w` layers): rows `lo..hi`.
fn send_region<const D: usize>(ext: [usize; D], o: [i8; D], w: usize) -> ([usize; D], [usize; D]) {
    let lo = std::array::from_fn(|d| match o[d] {
        1 => ext[d] - w,
        _ => 0,
    });
    let hi = std::array::from_fn(|d| match o[d] {
        -1 => w,
        _ => ext[d],
    });
    (lo, hi)
}

/// One send region of a PE's slot.
#[derive(Clone, Debug)]
struct Send<const D: usize> {
    lo: [usize; D],
    hi: [usize; D],
    /// word offset in the slot
    off: usize,
}

/// One ghost region of this PE.
#[derive(Clone, Debug)]
pub(crate) struct Recv<const D: usize> {
    /// the neighbour (may be this PE)
    src: usize,
    /// word offset of the region in the neighbour's slot
    src_off: usize,
    /// word offset in the ghost buffer
    goff: usize,
    /// words
    words: usize,
    /// extents of the region
    rext: [usize; D],
    /// the direction
    o: [i8; D],
}

/// The pack plan of PE `p`: its send regions in direction-code order, and the slot words.
fn send_plan<const D: usize>(
    lay: &GridLayout<D>,
    p: usize,
    w: usize,
    reach: Reach,
    wpp: usize,
) -> (Vec<(usize, Send<D>)>, usize) {
    let ext = lay.box_of(p).extent();
    let mut out = Vec::new();
    let mut off = 0usize;
    for k in 0..ndirs::<D>() {
        let o = dir_offset::<D>(k);
        if !wanted(o, reach) || lay.neighbour_of(p, o).is_none() {
            continue;
        }
        let (lo, hi) = send_region(ext, o, w);
        let n: usize = (0..D).map(|d| hi[d] - lo[d]).product::<usize>() * wpp;
        out.push((k, Send { lo, hi, off }));
        off += n;
    }
    (out, off)
}

/// The ghost values of one exchange, as the `shell` callback sees them.
pub struct Ghosts<'a, S, const D: usize> {
    words: &'a [f64],
    recvs: &'a [Recv<D>],
    index: &'a [Option<usize>],
    ext: [usize; D],
    w: usize,
    cols: usize,
    _s: PhantomData<S>,
}

impl<S: Scalar, const D: usize> Ghosts<'_, S, D> {
    /// Column `col` at the point `j` (local coordinates, outside the box, at most `width` away), if this halo holds
    /// it (`None` past a non-periodic edge or outside the reach).
    #[inline]
    pub fn get(&self, j: [isize; D], col: usize) -> Option<S> {
        let mut o = [0i8; D];
        let mut k = 0usize;
        let mut li = [0usize; D];
        for d in (0..D).rev() {
            let e = self.ext[d] as isize;
            let (digit, l, re) = if j[d] < 0 {
                (-1i8, j[d] + self.w as isize, self.w)
            } else if j[d] >= e {
                (1, j[d] - e, self.w)
            } else {
                (0, j[d], self.ext[d])
            };
            if l < 0 || l as usize >= re {
                return None;
            }
            o[d] = digit;
            li[d] = l as usize;
            k = k * 3 + (digit + 1) as usize;
        }
        let r = &self.recvs[(*self.index.get(k)?)?];
        let mut idx = 0usize;
        for d in 0..D {
            idx = idx * r.rext[d] + li[d];
        }
        debug_assert_eq!(r.o, o);
        let base = r.goff + (idx * self.cols + col) * S::WORDS;
        Some(S::from_words(&self.words[base..base + S::WORDS]))
    }
}

/// The halo exchange of one (layout, width, reach, columns). See the [module documentation](self).
pub struct GridHalo<S: Scalar, const D: usize> {
    team: Arc<LamellarTeam>,
    me: usize,
    width: usize,
    cols: usize,
    ext: [usize; D],
    nl: usize,
    sends: Vec<Send<D>>,
    recvs: Vec<Recv<D>>,
    index: Vec<Option<usize>>,
    slot_words: usize,
    buf: UnsafeArray<f64>,
    ghost: OneSidedMemoryRegion<f64>,
    flags: Option<UnsafeArray<u64>>,
    readers: Vec<usize>,
    writers: Vec<usize>,
    epoch: u64,
    opts: GridHaloOpts,
    stats: HaloStats,
    _s: PhantomData<S>,
}

impl<S: Scalar, const D: usize> GridHalo<S, D> {
    /// **Collective** (every PE of `team` calls it, with the same arguments): allocate the published array (two
    /// slots per PE) and the registered ghost buffer for `cols` scalars per point. Every box must be at least
    /// `width` wide in every dimension with a neighbour (the layout's decomposition checks that through
    /// `BoxDecomp::balanced`; [`StencilOperator`](crate::stencil::StencilOperator) checks it too). A local argument
    /// error is returned after the collective allocation.
    pub fn new(
        team: &Arc<LamellarTeam>,
        lay: &GridLayout<D>,
        width: usize,
        reach: Reach,
        cols: usize,
        opts: GridHaloOpts,
    ) -> Result<Self, DistError> {
        let me = team.team_pe_id().map_err(|_| DistError::NotInTeam)?;
        let np = team.num_pes();
        let wpp = cols.max(1) * S::WORDS;
        let ok_np = np == lay.np() && me == lay.me();
        let fits = (0..np.min(lay.np())).all(|p| {
            let e = lay.box_of(p).extent();
            (0..D).all(|d| {
                e[d] >= width
                    || (lay.decomp().pes[d] == 1
                        && lay.grid().bc[d] != crate::grid::Boundary::Periodic)
            })
        });
        let ok = ok_np && fits && width >= 1 && cols >= 1;
        // the slot size: the largest pack plan of any PE
        let slot_words = if ok {
            (0..np)
                .map(|p| send_plan(lay, p, width, reach, wpp).1)
                .max()
                .unwrap_or(0)
                .max(1)
        } else {
            1
        };
        let buf = UnsafeArray::<f64>::new(team, np * 2 * slot_words, Distribution::Block).block();
        let flags = if opts.sync == HaloSync::NeighbourFlag {
            Some(UnsafeArray::<u64>::new(team, np * 2, Distribution::Block).block())
        } else {
            None
        };
        team.barrier();
        if !ok {
            return Err(DistError::BadLayout(
                "the layout does not match the team, a box is narrower than the halo width, or width/cols is 0",
            ));
        }
        let ext = lay.extent();
        let sends: Vec<Send<D>> = send_plan(lay, me, width, reach, wpp)
            .0
            .into_iter()
            .map(|(_, s)| s)
            .collect();
        let mut recvs = Vec::new();
        let mut index = vec![None; ndirs::<D>()];
        let mut goff = 0usize;
        for (k, slot) in index.iter_mut().enumerate() {
            let o = dir_offset::<D>(k);
            if !wanted(o, reach) {
                continue;
            }
            let Some(src) = lay.neighbour(o) else {
                continue;
            };
            // the neighbour sends this PE its region for its direction -o
            let back: [i8; D] = std::array::from_fn(|d| -o[d]);
            let kb = dir_code(back);
            let (plan, _) = send_plan(lay, src, width, reach, wpp);
            let Some((_, s)) = plan.into_iter().find(|(kk, _)| *kk == kb) else {
                return Err(DistError::BadLayout("inconsistent neighbour plans"));
            };
            let rext: [usize; D] = std::array::from_fn(|d| if o[d] == 0 { ext[d] } else { width });
            let words = rext.iter().product::<usize>() * wpp;
            *slot = Some(recvs.len());
            recvs.push(Recv {
                src,
                src_off: s.off,
                goff,
                words,
                rext,
                o,
            });
            goff += words;
        }
        let ghost = team.alloc_one_sided_mem_region::<f64>(goff.max(1));
        let mut writers: Vec<usize> = recvs.iter().map(|r| r.src).filter(|&p| p != me).collect();
        writers.sort_unstable();
        writers.dedup();
        // neighbour relations are symmetric (offsets come in +- pairs)
        let readers = writers.clone();
        Ok(Self {
            team: team.clone(),
            me,
            width,
            cols,
            ext,
            nl: lay.extent().iter().product(),
            sends,
            recvs,
            index,
            slot_words,
            buf,
            ghost,
            flags,
            readers,
            writers,
            epoch: 0,
            opts,
            stats: HaloStats::default(),
            _s: PhantomData,
        })
    }

    /// The counters.
    pub fn stats(&self) -> &HaloStats {
        &self.stats
    }

    /// Scalars per point.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// The halo width.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Words of one slot (per PE; two slots are published).
    pub fn slot_words(&self) -> usize {
        self.slot_words
    }

    /// Wait until `pe`'s flag word `which` (0 = ready, 1 = ack) is at least `v`.
    fn wait_flag(&self, pe: usize, which: usize, v: u64) -> Result<(), DistError> {
        let Some(f) = &self.flags else { return Ok(()) };
        let deadline =
            Instant::now() + Duration::from_secs_f64(self.opts.flag_timeout_s.max(0.001));
        loop {
            // SAFETY: the flag array has 2 words per PE; `which < 2`. The owner writes the word with plain local
            // stores; a racing get reads an older or the newer value (8-byte aligned), both of which the `>=` test
            // tolerates (monotone values).
            let got = unsafe { f.blocking_get_pe(pe, which) };
            if got == POISON {
                return Err(DistError::Runtime(
                    "halo neighbour flag: a neighbour PE failed its exchange",
                ));
            }
            if got >= v {
                std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(DistError::Runtime("halo neighbour flag wait timed out"));
            }
            std::thread::yield_now();
        }
    }

    /// Store this PE's flag word `which`.
    fn set_flag(&self, which: usize, v: u64) {
        if let Some(f) = &self.flags {
            std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
            // SAFETY: only this PE writes its own flag words; readers only get them.
            unsafe { f.mut_local_data()[which] = v };
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// **Collective** (every PE of the team, the same number of times): exchange the halo of `x` (this PE's block,
    /// `cols` scalars per point, row-major), running `interior()` while the gets are in flight and then
    /// `shell(&ghosts)`. On a wrong length of `x` the synchronization still runs (all or none), neither callback
    /// is called, and `Shape` is returned.
    pub fn exchange<R>(
        &mut self,
        x: &[S],
        interior: impl FnOnce() -> R,
        shell: impl FnOnce(&Ghosts<'_, S, D>) -> R,
    ) -> Result<(R, R), DistError> {
        let n = self.nl * self.cols;
        let ok = x.len() == n;
        let e = self.epoch;
        self.epoch += 1;
        self.stats.exchanges += 1;
        let slot = (e % 2) as usize * self.slot_words;
        let flagged = self.flags.is_some();
        let mut res: Result<(), DistError> = Ok(());
        let t0 = Instant::now();
        // neighbour flags: every reader finished reading this slot (exchange e - 2)
        if flagged && e >= 2 {
            for &r in &self.readers {
                if res.is_ok() {
                    res = self.wait_flag(r, 1, e - 1);
                }
            }
        }
        if ok {
            // SAFETY: this PE's own block, slot `slot`: its readers of exchange e - 2 finished their gets before
            // the synchronization of exchange e - 1 (barrier), or acknowledged (flags, checked above).
            let loc = unsafe { self.buf.mut_local_data() };
            for s in &self.sends {
                HostGrid.pack(x, self.ext, self.cols, s.lo, s.hi, &mut loc[slot + s.off..]);
            }
        }
        let t1 = Instant::now();
        self.stats.t_pack += (t1 - t0).as_secs_f64();
        match self.opts.sync {
            HaloSync::TeamBarrier => self.team.barrier(),
            HaloSync::NeighbourFlag => {
                if self.opts.stress {
                    let us = lamellar_solvers::seed::bits(0x5eed, self.me as u64, e) % 200;
                    std::thread::sleep(Duration::from_micros(us));
                }
                // a PE that failed (an ack wait timed out) publishes the poison value instead of `ready`: its
                // readers fail their wait rather than reading a slot that was not packed
                self.set_flag(0, if res.is_ok() { e + 1 } else { POISON });
                for &w in &self.writers {
                    if res.is_ok() {
                        res = self.wait_flag(w, 0, e + 1);
                    }
                }
            }
        }
        let t2 = Instant::now();
        self.stats.t_sync += (t2 - t1).as_secs_f64();
        let mut tasks = Vec::new();
        if ok && res.is_ok() {
            let piece = (self.opts.get_piece_bytes / 8).max(1);
            // SAFETY: the region is this halo's own ghost buffer; every sub-buffer handed to a get is written only
            // by that get, and the buffer is read only after every get completed (blocked on below).
            let mut lb =
                unsafe { LamellarBuffer::from_one_sided_memory_region(self.ghost.clone()) };
            let mut pos = 0usize;
            for r in &self.recvs {
                if r.goff > pos {
                    let tail = lb.split_off(r.goff - pos);
                    drop(std::mem::replace(&mut lb, tail));
                    pos = r.goff;
                }
                if r.src == self.me {
                    continue;
                }
                let mut done = 0usize;
                while done < r.words {
                    let k = piece.min(r.words - done);
                    let tail = lb.split_off(k);
                    let head = std::mem::replace(&mut lb, tail);
                    // SAFETY: the range lies in PE r.src's block (slot + src_off + words <= 2 slot_words). The
                    // neighbour wrote it before the synchronization this PE has passed and does not rewrite it
                    // before this PE's next synchronization (or acknowledgement), which comes after these gets
                    // completed.
                    let h = unsafe {
                        self.buf
                            .get_into_buffer_pe(r.src, slot + r.src_off + done, head)
                    };
                    tasks.push(h.spawn());
                    self.stats.gets += 1;
                    self.stats.bytes_fetched += (k * 8) as u64;
                    done += k;
                }
                pos += r.words;
            }
            drop(lb);
        }
        if !self.opts.overlap {
            for t in tasks.drain(..) {
                t.block();
            }
        }
        let t3 = Instant::now();
        let ri = if ok && res.is_ok() {
            Some(interior())
        } else {
            None
        };
        let t4 = Instant::now();
        self.stats.t_interior += (t4 - t3).as_secs_f64();
        for t in tasks {
            t.block();
        }
        if flagged {
            if res.is_ok() {
                self.set_flag(1, e + 1);
            } else {
                // the failure reaches the neighbours at their next wait on this PE (ready or ack), and from
                // them their own neighbours: every PE of the team fails within as many exchanges as the team
                // has PEs, and none reads an unpacked slot
                self.set_flag(0, POISON);
                self.set_flag(1, POISON);
            }
        }
        let t5 = Instant::now();
        self.stats.t_wait += (t5 - t4).as_secs_f64();
        res?;
        let Some(ri) = ri else {
            return Err(DistError::Shape {
                what: "halo input",
                expected: n as u64,
                got: x.len() as u64,
            });
        };
        // directions whose neighbour is this PE: copy from the own slot
        if self.recvs.iter().any(|r| r.src == self.me) {
            // SAFETY: this PE's own ghost region and slot; no get writes the self directions.
            let ghost = unsafe { self.ghost.as_mut_slice() };
            let loc = unsafe { self.buf.local_data() };
            for r in self.recvs.iter().filter(|r| r.src == self.me) {
                ghost[r.goff..r.goff + r.words]
                    .copy_from_slice(&loc[slot + r.src_off..slot + r.src_off + r.words]);
            }
        }
        // SAFETY: every get into the region completed above.
        let words = unsafe { self.ghost.as_slice() };
        let gh = Ghosts {
            words,
            recvs: &self.recvs,
            index: &self.index,
            ext: self.ext,
            w: self.width,
            cols: self.cols,
            _s: PhantomData,
        };
        let rs = shell(&gh);
        self.stats.t_shell += t5.elapsed().as_secs_f64();
        Ok((ri, rs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direction_codes() {
        for k in 0..27 {
            assert_eq!(dir_code::<3>(dir_offset::<3>(k)), k);
        }
        assert_eq!(dir_offset::<2>(4), [0, 0]);
        assert!(!wanted([1i8, 1], Reach::Faces));
        assert!(wanted([1i8, 1], Reach::All));
        assert!(wanted([0i8, -1], Reach::Faces));
    }
}
