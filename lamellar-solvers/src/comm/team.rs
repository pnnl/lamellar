//! [`TeamComm`]: a fixed-order all-reduce over a Lamellar team by one-sided gets.

#![allow(unsafe_code)]

use super::{Comm, CommError, ReduceOp, profile};
use lamellar::array::prelude::*;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Elements per round of [`TeamComm::allreduce_sum`]; longer buffers go in rounds of this many.
pub(crate) const ROUND: usize = 1 << 16;

/// The all-gather / reduce-scatter switch of [`CommOpts::legacy`] (the default before S1-PERF-GRAM1): buffers (or
/// rounds) of at most this many elements are reduced by an all-gather of every PE's contribution and a local left
/// fold (one barrier, `P n` elements fetched per PE); longer ones by a reduce-scatter and an all-gather (two barriers,
/// about `2 n` elements fetched per PE). Both give the same bits.
pub const ALLGATHER_MAX: usize = 4096;

/// The flag-wait timeout of the default [`CommOpts`]: a PE that waits this long for its tree partner reports
/// [`CommError::Runtime`] instead of waiting for ever.
pub const DEFAULT_FLAG_TIMEOUT_S: f64 = 3600.0;

/// Per PE and slot: an input area and an output area of [`ROUND`] elements each.
const SLOT: usize = 2 * ROUND;
/// Two slots per PE.
const PER_PE: usize = 2 * SLOT;

/// The default [`CommOpts::tree_max`]: buffers of at most this many words go by the tree (64 words: 1 MiB gathered
/// at the root at 2048 PEs).
pub const TREE_MAX: usize = 64;

/// How the levels of the tree reduction wait for their inputs.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum TreeSync {
    /// A team barrier per level (`2 ceil(log2 P)` barriers per reduction).
    Barrier,
    /// 8-byte epoch flags per PE (a gather flag and a broadcast flag, written by their owner with local stores; a
    /// reader polls the flag with gets until it is `>=` the epoch, then gets the data). No barriers. `timeout_s`
    /// bounds a wait (an error, not a hang); `stress` adds a seeded delay before every flag store, for tests.
    EpochFlag {
        /// seconds before a flag wait reports [`CommError::Runtime`]
        timeout_s: f64,
        /// seeded delays before the flag stores
        stress: bool,
    },
}

/// Options of [`TeamComm::with_opts`].
///
/// The default (measured fastest in S1-PERF-GRAM1, at every P from 64 to 1024 PEs on ucx and libfabric): buffers of
/// at most [`TREE_MAX`] words by the tree with [`TreeSync::EpochFlag`] (timeout [`DEFAULT_FLAG_TIMEOUT_S`]), longer
/// ones by the reduce-scatter and all-gather (`allgather_max` = [`TREE_MAX`], which applies only when the tree is
/// switched off), by nodes as [`NodeAware::Auto`] decides. Every choice of options gives the same bits.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct CommOpts {
    /// Buffers of at most this many words are reduced by the tree (a binomial gather of the unsummed contributions,
    /// the left fold in PE order at PE 0, a binomial broadcast): the same bits as the all-gather, `2 ceil(log2 P)`
    /// hops instead of `P - 1` gets per PE. 0 switches the tree off. Default [`TREE_MAX`].
    pub tree_max: usize,
    /// the tree's synchronization. Default [`TreeSync::EpochFlag`] (no barriers).
    pub tree_sync: TreeSync,
    /// Rounds of at most this many words go by the all-gather, longer ones by the reduce-scatter and all-gather
    /// (the same bits either way). Default [`TREE_MAX`] (64); [`CommOpts::legacy`] has [`ALLGATHER_MAX`].
    pub allgather_max: usize,
    /// The reduce-scatter and all-gather by nodes (S1-PERF-GRAM1). If the PEs of each host form equal contiguous
    /// rank ranges (checked at construction; otherwise the option has no effect), rounds above `allgather_max` go in
    /// two levels: each host's first PE (its leader) gathers its host's unsummed contributions, the leaders exchange
    /// them by segment (`N - 1` gets per leader for `N` hosts), each left-folds its segment in PE order, the leaders
    /// gather the result and the other PEs fetch it from their leader. The same bits; `2 (N - 1)` inter-host gets
    /// per host instead of `2 (P - 1)` per PE. The rounds synchronize by epoch flags when `tree_sync` is
    /// [`TreeSync::EpochFlag`] (the default; same timeout) and by four team barriers when it is
    /// [`TreeSync::Barrier`]. Default [`NodeAware::Auto`].
    pub node_aware: NodeAware,
}

/// When [`TeamComm`] reduces by nodes ([`CommOpts::node_aware`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NodeAware {
    /// never (the flat reduce-scatter above `allgather_max`)
    Off,
    /// every buffer above `allgather_max`, whenever the hosts allow it
    On,
    /// the measured crossover (InfiniBand cluster, 16 PEs per node, ucx and libfabric): every buffer above `allgather_max`
    /// from [`NODE_AWARE_HOSTS`] hosts on; with fewer hosts only buffers of at most [`NODE_AWARE_SMALL`] words
    Auto,
}

/// [`NodeAware::Auto`]: the number of hosts from which every buffer above `allgather_max` goes by nodes.
pub const NODE_AWARE_HOSTS: usize = 8;
/// [`NodeAware::Auto`] with fewer than [`NODE_AWARE_HOSTS`] hosts: the longest buffer (words) that goes by nodes.
pub const NODE_AWARE_SMALL: usize = 1152;

impl Default for CommOpts {
    fn default() -> Self {
        Self {
            tree_max: TREE_MAX,
            tree_sync: TreeSync::EpochFlag {
                timeout_s: DEFAULT_FLAG_TIMEOUT_S,
                stress: false,
            },
            allgather_max: TREE_MAX,
            node_aware: NodeAware::Auto,
        }
    }
}

impl CommOpts {
    /// The tree for buffers up to [`TREE_MAX`] words, with a barrier per level, and the [`ALLGATHER_MAX`] switch.
    #[must_use]
    pub fn tree() -> Self {
        Self {
            tree_max: TREE_MAX,
            tree_sync: TreeSync::Barrier,
            allgather_max: ALLGATHER_MAX,
            node_aware: NodeAware::Off,
        }
    }
    /// The default before S1-PERF-GRAM1: no tree, the all-gather up to [`ALLGATHER_MAX`] words, the reduce-scatter
    /// above (the same bits as the default; slower from about 64 PEs on).
    #[must_use]
    pub fn legacy() -> Self {
        Self {
            tree_max: 0,
            tree_sync: TreeSync::Barrier,
            allgather_max: ALLGATHER_MAX,
            node_aware: NodeAware::Off,
        }
    }
    /// Set [`Self::tree_max`].
    #[must_use]
    pub fn with_tree_max(mut self, v: usize) -> Self {
        self.tree_max = v;
        self
    }
    /// Set [`Self::allgather_max`].
    #[must_use]
    pub fn with_allgather_max(mut self, v: usize) -> Self {
        self.allgather_max = v;
        self
    }
    /// Set [`Self::node_aware`].
    #[must_use]
    pub fn with_node_aware(mut self, v: NodeAware) -> Self {
        self.node_aware = v;
        self
    }
    /// Set [`Self::tree_sync`].
    #[must_use]
    pub fn with_tree_sync(mut self, v: TreeSync) -> Self {
        self.tree_sync = v;
        self
    }
}

/// The tree's scratch: per PE two slots of a gather area (`P * tree_max` words) and a result area (`tree_max`).
struct Tree {
    max: usize,
    sync: TreeSync,
    data: UnsafeArray<u64>,
    /// [`TreeSync::EpochFlag`]: per PE, the gather-complete and result-ready epochs
    flags: Option<UnsafeArray<u64>>,
    calls: u64,
}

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
    /// reductions that went by the tree
    pub tree_reductions: u64,
}

/// A Lamellar team as a [`Comm`], with the library's own fixed-order all-reduce.
///
/// # Algorithm
///
/// Each PE owns two slots of a scratch `UnsafeArray<u64>` (f64 values travel as bit patterns; [`Comm::allreduce_u64`] uses
/// the same transport and order) and uses them alternately. To reduce a buffer, a PE writes
/// it into its current slot and enters a team barrier. Up to [`CommOpts::allgather_max`] elements, every PE then fetches all
/// PEs' contributions by one-sided gets and adds them in PE order (a left fold). Above that, PE `p` fetches and folds
/// only segment `p` of the buffer, writes the result to its output area, and after a second barrier every PE fetches
/// all segments. Either way element `i` of the result is `((x_0[i] + x_1[i]) + ...) + x_{P-1}[i]`, bitwise identical on
/// every PE and on every backend (shmem, UCX, libfabric, ROFI), and the same as [`super::left_fold`].
///
/// The alternating slots make a barrier at the end unnecessary: a PE overwrites a slot two calls later, after the
/// barrier of the call in between, which every PE enters only after it finished reading.
///
/// # The tree ([`CommOpts::tree_max`], on by default)
///
/// Buffers of at most `tree_max` words go by a binomial tree instead: PE `p` with `p % 2s == 0` appends the `s`
/// unsummed contributions of PE `p + s` at level `s = 1, 2, 4, ...`, PE 0 left-folds all `P` in PE order, and the
/// result travels back down the same tree. The operands and their order are those of the all-gather, so the bits are
/// identical, with `2 ceil(log2 P)` hops instead of `P - 1` gets per PE. Levels wait by 8-byte epoch flags
/// ([`TreeSync::EpochFlag`], the default) or by a team barrier ([`TreeSync::Barrier`]). Two alternating slots
/// make a final barrier unnecessary: a PE rewrites a slot two calls later, after the call in between, which every
/// reader of that slot entered only after it finished reading (with flags: a child waits for its parent's result
/// of the call in between, which the parent produces only after it finished the earlier call).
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
    tree: Option<Tree>,
    /// [`profile`] on: seconds of the current all-reduce spent waiting for the other PEs
    sync_s: f64,
    /// [`CommOpts::allgather_max`]
    allgather_max: usize,
    /// [`CommOpts::node_aware`], when the hosts allow it
    hier: Option<Hier>,
    /// [`CommOpts::node_aware`] as given (sub-teams inherit it)
    node_opt: NodeAware,
}

/// Words per round of the node-aware path.
const HROUND: usize = 1 << 13;
/// The node-aware path's epoch words ([`Hier::flags`]), `g + 2 N + 1` per PE for `g` PEs per host and `N` hosts.
/// The writer of the announced data puts the epoch into the reader's word, and the reader waits on its own memory.
#[derive(Clone, Copy)]
enum HFlag {
    /// at a leader, from the member with this host rank: its input is in its scratch slot
    Input(usize),
    /// at a leader, from the leader of this host: its packed area is complete
    Packed(usize),
    /// at a leader, from the leader of this host: its own folded segment is in its result area
    Segment(usize),
    /// at a member, from its leader: the leader's result area is complete
    Result,
}

impl HFlag {
    fn offset(self, g: usize, hosts: usize) -> usize {
        match self {
            HFlag::Input(j) => j,
            HFlag::Packed(t) => g + t,
            HFlag::Segment(t) => g + hosts + t,
            HFlag::Result => g + 2 * hosts,
        }
    }
}

/// The node-aware path's scratch: per PE two slots of a packed area (`g * HROUND` words: the host's contributions,
/// grouped by segment) and a result area (`HROUND`).
struct Hier {
    /// PEs per host
    g: usize,
    /// hosts
    hosts: usize,
    /// [`NodeAware::Auto`] with fewer than [`NODE_AWARE_HOSTS`] hosts: only buffers up to [`NODE_AWARE_SMALL`] words
    small_only: bool,
    data: UnsafeArray<u64>,
    /// with [`TreeSync::EpochFlag`]: per PE `g + 2 N + 1` epoch words ([`HFlag`]) and the wait timeout; with
    /// [`TreeSync::Barrier`] the rounds synchronize by team barriers
    flags: Option<(UnsafeArray<u64>, f64)>,
    /// node-aware rounds so far (the epoch of the flags)
    calls: u64,
}

impl Hier {
    fn slot_words(&self) -> usize {
        (self.g + 1) * HROUND
    }
}

/// A hash of this process's host name (FNV-1a of /proc/sys/kernel/hostname, or of the HOSTNAME variable).
fn host_hash() -> u64 {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_default();
    name.trim().bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// PEs per host if every host's PEs form one contiguous rank range of the same length `g` with `2 <= g < np`.
fn host_groups(hashes: &[u64]) -> Option<usize> {
    let np = hashes.len();
    let g = hashes.iter().take_while(|&&h| h == hashes[0]).count();
    if g < 2 || g >= np || !np.is_multiple_of(g) {
        return None;
    }
    let ok = (0..np).all(|p| {
        hashes[p] == hashes[(p / g) * g] && (p % g != 0 || p == 0 || hashes[p] != hashes[p - 1])
    });
    ok.then_some(g)
}

impl TeamComm {
    /// **Collective** (every PE of `team` calls it or none): [`Self::with_opts`] with the default [`CommOpts`] (the
    /// scratch array, `4 * 2^16` words, 2 MiB, per PE, and the tree's, `2 (P + 1) 64 + 2` words per PE).
    pub fn new(team: &Arc<LamellarTeam>) -> Result<Self, CommError> {
        Self::with_opts(team, CommOpts::default())
    }

    /// **Collective** (every PE of `team` calls it or none, with the same options): [`Self::new`], with the tree
    /// reduction for short buffers if `opts.tree_max > 0` (its scratch: `2 (P + 1) tree_max` words per PE, and 2
    /// flag words with [`TreeSync::EpochFlag`]).
    pub fn with_opts(team: &Arc<LamellarTeam>, opts: CommOpts) -> Result<Self, CommError> {
        let me = team.team_pe_id().map_err(|_| CommError::NotInTeam)?;
        let np = team.num_pes();
        if let TreeSync::EpochFlag { timeout_s, .. } = opts.tree_sync
            && !(timeout_s.is_finite() && timeout_s > 0.0)
        {
            return Err(CommError::InvalidArgument(
                "the tree flag timeout must be finite and > 0",
            ));
        }
        let scratch = UnsafeArray::<u64>::new(team, PER_PE * np, Distribution::Block).block();
        let tree = if opts.tree_max > 0 && np > 1 {
            let per = 2 * (np + 1) * opts.tree_max;
            let data = UnsafeArray::<u64>::new(team, per * np, Distribution::Block).block();
            let flags = match opts.tree_sync {
                TreeSync::EpochFlag { .. } => {
                    Some(UnsafeArray::<u64>::new(team, 2 * np, Distribution::Block).block())
                }
                TreeSync::Barrier => None,
            };
            // the flag words start at 0 on every PE before anyone reads them
            team.barrier();
            Some(Tree {
                max: opts.tree_max,
                sync: opts.tree_sync,
                data,
                flags,
                calls: 0,
            })
        } else {
            None
        };
        Ok(Self {
            team: team.clone(),
            me,
            np,
            scratch,
            calls: 0,
            stats: CommStats::default(),
            tree,
            sync_s: 0.0,
            allgather_max: opts.allgather_max,
            hier: None,
            node_opt: opts.node_aware,
        })
        .and_then(|mut c| {
            if opts.node_aware != NodeAware::Off && np > 2 {
                // collective: every PE's host hash (identical on every PE afterwards, so every PE decides alike)
                let hashes = super::allgather_u64(&mut c, &[host_hash()])?;
                if let Some(g) = host_groups(&hashes) {
                    let per = 2 * (g + 1) * HROUND;
                    let data = UnsafeArray::<u64>::new(team, per * np, Distribution::Block).block();
                    let flags = match opts.tree_sync {
                        TreeSync::EpochFlag { timeout_s, .. } => {
                            let words = g + 2 * (np / g) + 1;
                            let f = UnsafeArray::<u64>::new(team, words * np, Distribution::Block)
                                .block();
                            // the flag words start at 0 on every PE before anyone reads them
                            team.barrier();
                            Some((f, timeout_s))
                        }
                        TreeSync::Barrier => None,
                    };
                    c.hier = Some(Hier {
                        g,
                        hosts: np / g,
                        small_only: opts.node_aware == NodeAware::Auto && np / g < NODE_AWARE_HOSTS,
                        data,
                        flags,
                        calls: 0,
                    });
                }
                // the host exchange is set-up, not a reduction of the caller's
                c.stats = CommStats::default();
            }
            Ok(c)
        })
    }

    /// PEs per host of the node-aware path, if it is in use.
    pub fn node_group(&self) -> Option<usize> {
        self.hier.as_ref().map(|h| h.g)
    }

    /// This PE's counters.
    pub fn stats(&self) -> &CommStats {
        &self.stats
    }

    /// The team.
    pub fn team(&self) -> &Arc<LamellarTeam> {
        &self.team
    }

    /// The team barrier inside an all-reduce (timed when [`profile`] is on).
    fn sync_barrier(&mut self) {
        if profile::enabled() {
            let t = Instant::now();
            self.team.barrier();
            self.sync_s += t.elapsed().as_secs_f64();
        } else {
            self.team.barrier();
        }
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
        self.sync_barrier();
        if n <= self.allgather_max {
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
            self.sync_barrier();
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

impl TeamComm {
    /// Put epoch `e` into word `which` of every PE in `pes` (after a release fence: the data it announces is
    /// stored), and wait for the puts.
    fn hier_flag(&self, pes: &[usize], which: HFlag, e: u64) {
        let Some(h) = self.hier.as_ref() else { return };
        let Some((f, _)) = h.flags.as_ref() else {
            return;
        };
        let off = which.offset(h.g, h.hosts);
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        let tasks: Vec<LamellarTask<()>> = pes
            .iter()
            // SAFETY: `off` lies in every PE's block of epoch words; this PE is the only writer of that word on PE p
            // (one word per sender and purpose), and PE p only reads it.
            .map(|&p| unsafe { f.put_pe(p, off, e) }.spawn())
            .collect();
        for t in tasks {
            t.block();
        }
    }

    /// Wait until this PE's epoch words `which` are all at least `e`.
    fn hier_wait(&mut self, which: &[HFlag], e: u64) -> Result<(), CommError> {
        let Some(h) = self.hier.as_ref() else {
            return Ok(());
        };
        let Some((f, timeout_s)) = h.flags.as_ref() else {
            return Ok(());
        };
        let offs: Vec<usize> = which.iter().map(|w| w.offset(h.g, h.hosts)).collect();
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs_f64(*timeout_s);
        // SAFETY: this PE's own block of epoch words, written only by the senders' puts; read volatile below.
        let base = unsafe { f.local_data() }.as_ptr();
        let mut res = Ok(());
        let mut spins = 0u32;
        let mut k = 0;
        while k < offs.len() {
            // SAFETY: `offs[k]` < the block length; an 8-byte aligned word that a put may change at any time.
            let v = unsafe { std::ptr::read_volatile(base.add(offs[k])) };
            if v >= e {
                k += 1;
                continue;
            }
            if Instant::now() > deadline {
                res = Err(CommError::Runtime("node-aware flag wait timed out"));
                break;
            }
            spins += 1;
            if spins.is_multiple_of(64) {
                std::thread::yield_now();
            } else {
                std::hint::spin_loop();
            }
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        self.sync_s += t0.elapsed().as_secs_f64();
        res
    }

    /// One node-aware round of at most [`HROUND`] words (see [`CommOpts::node_aware`]). Four synchronization points
    /// (contributions published / host blocks packed / segments folded / results complete at the leaders): with
    /// [`TreeSync::EpochFlag`] each is an epoch that the writer puts into the words of only the PEs which read the
    /// announced data next (a member to its leader, a leader to the other leaders or to its members), which wait
    /// on their own memory; with [`TreeSync::Barrier`] each is a
    /// team barrier.
    ///
    /// Slot reuse with flags: a PE rewrites a slot two rounds later. Every reader of it finished before the round
    /// in between could complete on the writer: a member's round completes only after its leader's result, which
    /// needs every leader's segment, which needs every leader's packed block, which needs every member's input of
    /// that round, so every PE has entered (and so finished) the earlier round.
    fn hier_round(
        &mut self,
        ch: &mut [u64],
        op: &impl Fn(u64, u64) -> u64,
    ) -> Result<(), CommError> {
        let (me, n) = (self.me, ch.len());
        let Some(h) = self.hier.as_ref() else {
            return Err(CommError::Runtime("no node groups"));
        };
        let (g, hosts, sw) = (h.g, h.hosts, h.slot_words());
        let flags = h.flags.is_some();
        let per = 2 * sw;
        let parity = (self.calls % 2) as usize;
        self.calls += 1;
        let e = match self.hier.as_mut() {
            Some(h) => {
                h.calls += 1;
                h.calls
            }
            None => return Err(CommError::Runtime("no node groups")),
        };
        let inp = parity * SLOT;
        let hs = parity * sw;
        let (host, lr) = (me / g, me % g);
        let leader = host * g;
        // segment s (owned by the leader of host s)
        let q = n.div_ceil(hosts);
        let seg = |s: usize| ((s * q).min(n), ((s + 1) * q).min(n));
        {
            // SAFETY: this PE's own block, input area of the slot; its readers (this host's leader, two calls ago)
            // finished before the barriers of the call in between, which this PE has passed.
            let loc = unsafe { self.scratch.mut_local_data() };
            loc[inp..inp + n].copy_from_slice(ch);
        }
        let mut res = Ok(());
        let leaders: Vec<usize> = (0..hosts).filter(|&t| t != host).map(|t| t * g).collect();
        if flags {
            if lr == 0 {
                let w: Vec<HFlag> = (1..g).map(HFlag::Input).collect();
                res = self.hier_wait(&w, e);
            } else {
                self.hier_flag(&[leader], HFlag::Input(lr), e);
            }
        } else {
            self.sync_barrier();
        }
        // 1. the leader packs its host's g contributions by segment: packed[s] = [x_{leader}[seg s] .. x_{leader+g-1}[seg s]]
        if lr == 0 {
            let tasks: Vec<Option<LamellarTask<Vec<u64>>>> = (0..g)
                .map(|j| {
                    (j != 0).then(|| {
                        // SAFETY: PE leader + j wrote its input area before the barrier above and does not write it
                        // again before the next call's barriers, which this PE enters after these gets completed.
                        unsafe { self.scratch.get_buffer((leader + j) * PER_PE + inp, n) }.spawn()
                    })
                })
                .collect();
            let mut parts: Vec<Vec<u64>> = Vec::with_capacity(g);
            for (j, t) in tasks.into_iter().enumerate() {
                match t {
                    Some(t) => {
                        parts.push(t.block());
                        self.stats.elements_fetched += n as u64;
                    }
                    None => {
                        let _ = j;
                        // SAFETY: this PE's own input area, written above.
                        let loc = unsafe { self.scratch.local_data() };
                        parts.push(loc[inp..inp + n].to_vec());
                    }
                }
            }
            if parts.iter().any(|p| p.len() != n) {
                res = Err(CommError::Runtime("node-aware piece of the wrong length"));
            } else if let Some(h) = self.hier.as_ref() {
                // SAFETY: this PE's own packed area of the slot; its readers (the other leaders, two calls ago)
                // finished before the barriers of the call in between.
                let loc = unsafe { h.data.mut_local_data() };
                let mut o = hs;
                for s in 0..hosts {
                    let (a, b) = seg(s);
                    for p in &parts {
                        loc[o..o + (b - a)].copy_from_slice(&p[a..b]);
                        o += b - a;
                    }
                }
            }
        }
        if flags {
            if lr == 0 {
                self.hier_flag(&leaders, HFlag::Packed(host), e);
                let w: Vec<HFlag> = (0..hosts)
                    .filter(|&t| t != host)
                    .map(HFlag::Packed)
                    .collect();
                let r = self.hier_wait(&w, e);
                if res.is_ok() {
                    res = r;
                }
            }
        } else {
            self.sync_barrier();
        }
        // 2. the leader of host s fetches segment s of every host's packed block and folds the P contributions in PE
        //    order (host by host, and within a host by rank)
        if lr == 0 {
            let (a, b) = seg(host);
            let w = b - a;
            // offset of segment s inside a packed area
            let off = |s: usize| hs + g * seg(s).0.min(n);
            let Some(hr) = self.hier.as_ref() else {
                return Err(CommError::Runtime("no node groups"));
            };
            let tasks: Vec<Option<LamellarTask<Vec<u64>>>> = (0..hosts)
                .map(|t| {
                    (t != host && w > 0).then(|| {
                        // SAFETY: leader t packed its area before the barrier above and rewrites it only in the call
                        // after next, after a barrier this PE enters once these gets completed.
                        unsafe { hr.data.get_buffer(t * g * per + off(host), g * w) }.spawn()
                    })
                })
                .collect();
            let mut acc = vec![0u64; w];
            let mut first = true;
            for (t, task) in tasks.into_iter().enumerate() {
                let blk: Vec<u64> = match task {
                    Some(task) => {
                        self.stats.elements_fetched += (g * w) as u64;
                        task.block()
                    }
                    None if t == host => {
                        // SAFETY: this PE's own packed area, written in step 1.
                        let loc = unsafe { hr.data.local_data() };
                        loc[off(host)..off(host) + g * w].to_vec()
                    }
                    None => Vec::new(),
                };
                if w == 0 {
                    continue;
                }
                if blk.len() != g * w {
                    if res.is_ok() {
                        res = Err(CommError::Runtime("node-aware block of the wrong length"));
                    }
                    continue;
                }
                for j in 0..g {
                    let x = &blk[j * w..(j + 1) * w];
                    if first {
                        acc.copy_from_slice(x);
                        first = false;
                    } else {
                        for (o, v) in acc.iter_mut().zip(x) {
                            *o = op(*o, *v);
                        }
                    }
                }
            }
            // SAFETY: this PE's own result area of the slot; its readers (two calls ago) finished before the
            // barriers of the call in between.
            let loc = unsafe { hr.data.mut_local_data() };
            loc[hs + g * HROUND + a..hs + g * HROUND + b].copy_from_slice(&acc);
        }
        if flags {
            if lr == 0 {
                self.hier_flag(&leaders, HFlag::Segment(host), e);
                let w: Vec<HFlag> = (0..hosts)
                    .filter(|&t| t != host)
                    .map(HFlag::Segment)
                    .collect();
                let r = self.hier_wait(&w, e);
                if res.is_ok() {
                    res = r;
                }
            }
        } else {
            self.sync_barrier();
        }
        // 3. every leader gathers the other segments from their leaders
        if lr == 0 {
            let Some(hr) = self.hier.as_ref() else {
                return Err(CommError::Runtime("no node groups"));
            };
            let tasks: Vec<Option<LamellarTask<Vec<u64>>>> = (0..hosts)
                .map(|t| {
                    let (a, b) = seg(t);
                    (t != host && b > a).then(|| {
                        // SAFETY: leader t wrote its segment before the barrier above and rewrites it only in the
                        // call after next.
                        unsafe { hr.data.get_buffer(t * g * per + hs + g * HROUND + a, b - a) }
                            .spawn()
                    })
                })
                .collect();
            let mut got: Vec<(usize, Vec<u64>)> = Vec::new();
            for (t, task) in tasks.into_iter().enumerate() {
                if let Some(task) = task {
                    let (a, b) = seg(t);
                    self.stats.elements_fetched += (b - a) as u64;
                    got.push((t, task.block()));
                }
            }
            // SAFETY: this PE's own result area; read by this host's PEs after the next barrier.
            let loc = unsafe { hr.data.mut_local_data() };
            for (t, v) in got {
                let (a, b) = seg(t);
                if v.len() == b - a {
                    loc[hs + g * HROUND + a..hs + g * HROUND + b].copy_from_slice(&v);
                } else if res.is_ok() {
                    res = Err(CommError::Runtime("node-aware result of the wrong length"));
                }
            }
            ch.copy_from_slice(&loc[hs + g * HROUND..hs + g * HROUND + n]);
        }
        if flags {
            if lr == 0 {
                let members: Vec<usize> = (leader + 1..leader + g).collect();
                self.hier_flag(&members, HFlag::Result, e);
            } else {
                let r = self.hier_wait(&[HFlag::Result], e);
                if res.is_ok() {
                    res = r;
                }
            }
        } else {
            self.sync_barrier();
        }
        // 4. the other PEs fetch the result from their leader
        if lr != 0 {
            let Some(hr) = self.hier.as_ref() else {
                return Err(CommError::Runtime("no node groups"));
            };
            // SAFETY: the leader completed the result before the barrier above and rewrites it only in the call
            // after next, after a barrier this PE enters once this get completed.
            let v = unsafe { hr.data.get_buffer(leader * per + hs + g * HROUND, n) }
                .spawn()
                .block();
            self.stats.elements_fetched += n as u64;
            if v.len() == n {
                ch.copy_from_slice(&v);
            } else if res.is_ok() {
                res = Err(CommError::Runtime("node-aware result of the wrong length"));
            }
        }
        res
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
    /// Wait until PE `pe`'s flag word `which` (0 = gather complete, 1 = result ready) is at least `e`.
    fn tree_wait(&self, pe: usize, which: usize, e: u64) -> Result<(), CommError> {
        let Some(t) = &self.tree else { return Ok(()) };
        let (Some(f), TreeSync::EpochFlag { timeout_s, .. }) = (&t.flags, t.sync) else {
            return Ok(());
        };
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_s);
        loop {
            // SAFETY: 2 words per PE, `which < 2`. The owner writes the word with plain local stores; a racing get
            // reads an older or the newer (8-byte aligned) value, and the values only grow, so `>=` tolerates both.
            let got = unsafe { f.blocking_get_pe(pe, which) };
            if got >= e {
                std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(CommError::Runtime("tree reduction flag wait timed out"));
            }
            std::thread::yield_now();
        }
    }

    /// Store this PE's flag word `which`, after a release fence (the data it announces is stored before).
    fn tree_flag(&self, which: usize, e: u64) {
        let Some(t) = &self.tree else { return };
        let (Some(f), TreeSync::EpochFlag { stress, .. }) = (&t.flags, t.sync) else {
            return;
        };
        if stress {
            let d = crate::seed::bits(e, self.me as u64, which as u64) % 200;
            std::thread::sleep(Duration::from_micros(d));
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
        // SAFETY: only this PE writes its own flag words; readers only get them.
        unsafe { f.mut_local_data()[which] = e };
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    }

    /// The synchronization point of one tree level: a barrier, or nothing (the flags are waited for per get).
    fn tree_level(&mut self) {
        if let Some(t) = &self.tree
            && t.sync == TreeSync::Barrier
        {
            self.sync_barrier();
        }
    }

    /// One reduction of `ch` (at most `tree_max` words) by the tree.
    fn tree_round(
        &mut self,
        ch: &mut [u64],
        op: &impl Fn(u64, u64) -> u64,
    ) -> Result<(), CommError> {
        let (me, np, n) = (self.me, self.np, ch.len());
        let Some(t) = self.tree.as_mut() else {
            return Err(CommError::Runtime("no tree"));
        };
        let max = t.max;
        let per = 2 * (np + 1) * max;
        let slot = (t.calls % 2) as usize * (np + 1) * max;
        t.calls += 1;
        let e = t.calls;
        let gather = slot;
        let result = slot + np * max;
        {
            // SAFETY: this PE's own block; the slot's previous readers (two calls ago) finished before this PE could
            // pass the synchronization of the call in between (module documentation of the tree in `CommOpts`).
            let loc = unsafe { t.data.mut_local_data() };
            loc[gather..gather + n].copy_from_slice(ch);
        }
        let mut res = Ok(());
        // binomial gather: at level s, PE p (p % 2s == 0) appends the s contributions of PE p + s
        let mut s = 1usize;
        while s < np {
            self.tree_level();
            if me.is_multiple_of(2 * s) && me + s < np {
                let child = me + s;
                let cnt = s.min(np - child);
                if res.is_ok() {
                    let tw = Instant::now();
                    res = self.tree_wait(child, 0, e);
                    self.sync_s += tw.elapsed().as_secs_f64();
                }
                if res.is_ok() {
                    let Some(t) = self.tree.as_ref() else {
                        return Err(CommError::Runtime("no tree"));
                    };
                    // SAFETY: PE `child` completed its subtree's contributions (it passed this level's barrier or
                    // set its gather flag after its own gets completed) and does not write the slot again before
                    // this PE finished this call.
                    let v = unsafe { t.data.get_buffer(child * per + gather, cnt * n) }
                        .spawn()
                        .block();
                    if v.len() == cnt * n {
                        // SAFETY: this PE's own block, a range no one reads before this call's later levels.
                        let loc = unsafe { t.data.mut_local_data() };
                        loc[gather + s * n..gather + (s + cnt) * n].copy_from_slice(&v);
                    } else {
                        res = Err(CommError::Runtime("tree piece of the wrong length"));
                    }
                    self.stats.elements_fetched += (cnt * n) as u64;
                }
            }
            s *= 2;
        }
        self.tree_flag(0, e);
        // the left fold in PE order at the root
        if me == 0 {
            let Some(t) = self.tree.as_ref() else {
                return Err(CommError::Runtime("no tree"));
            };
            // SAFETY: this PE's own block, complete after the gather.
            let loc = unsafe { t.data.mut_local_data() };
            let (g, r) = loc[gather..].split_at_mut(np * max);
            let r = &mut r[..n];
            r.copy_from_slice(&g[..n]);
            for p in 1..np {
                for (o, x) in r.iter_mut().zip(&g[p * n..(p + 1) * n]) {
                    *o = op(*o, *x);
                }
            }
            ch.copy_from_slice(r);
            self.tree_flag(1, e);
        }
        // binomial broadcast, top level first: at level s, PE p (p % 2s == s) gets the result of PE p - s
        let mut s = 1usize;
        while 2 * s < np {
            s *= 2;
        }
        while s >= 1 {
            self.tree_level();
            if me % (2 * s) == s {
                let parent = me - s;
                if res.is_ok() {
                    let tw = Instant::now();
                    res = self.tree_wait(parent, 1, e);
                    self.sync_s += tw.elapsed().as_secs_f64();
                }
                if res.is_ok() {
                    let Some(t) = self.tree.as_ref() else {
                        return Err(CommError::Runtime("no tree"));
                    };
                    // SAFETY: the parent stored the result before this level's barrier (or its result flag).
                    let v = unsafe { t.data.get_buffer(parent * per + result, n) }
                        .spawn()
                        .block();
                    if v.len() == n {
                        ch.copy_from_slice(&v);
                        // SAFETY: this PE's own result area, read by its children at the next levels.
                        let loc = unsafe { t.data.mut_local_data() };
                        loc[result..result + n].copy_from_slice(&v);
                    } else {
                        res = Err(CommError::Runtime("tree result of the wrong length"));
                    }
                    self.stats.elements_fetched += n as u64;
                }
                self.tree_flag(1, e);
            }
            s /= 2;
        }
        self.stats.tree_reductions += 1;
        res
    }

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
        self.sync_s = 0.0;
        let mut res = Ok(());
        if let Some(t) = &self.tree
            && buf.len() <= t.max
            && !buf.is_empty()
        {
            let r = self.tree_round(buf, &op);
            let dt = t0.elapsed().as_secs_f64();
            self.stats.allreduces += 1;
            self.stats.elements += buf.len() as u64;
            self.stats.t_allreduce += dt;
            profile::record_allreduce(buf.len(), dt, self.sync_s, dt - self.sync_s);
            return r;
        }
        let by_nodes = self.hier.as_ref().is_some_and(|h| {
            buf.len() > self.allgather_max && (!h.small_only || buf.len() <= NODE_AWARE_SMALL)
        });
        if by_nodes {
            for ch in buf.chunks_mut(HROUND) {
                // every PE runs every round, even after a local error, so that the barriers match
                let r = self.hier_round(ch, &op);
                if res.is_ok() {
                    res = r;
                }
            }
        } else {
            for ch in buf.chunks_mut(ROUND) {
                // every PE runs every round (same length everywhere), even after a local error, so that the barriers
                // match
                let r = self.round(ch, &op);
                if res.is_ok() {
                    res = r;
                }
            }
        }
        let dt = t0.elapsed().as_secs_f64();
        self.stats.allreduces += 1;
        self.stats.elements += buf.len() as u64;
        self.stats.t_allreduce += dt;
        profile::record_allreduce(buf.len(), dt, self.sync_s, dt - self.sync_s);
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
        if profile::enabled() {
            let t = Instant::now();
            self.team.barrier();
            profile::record_barrier(t.elapsed().as_secs_f64());
        } else {
            self.team.barrier();
        }
        Ok(())
    }
    /// A Lamellar sub-team of `members` (`LamellarTeam::create_subteam_from_arch`, collective over this team) and a
    /// [`TeamComm`] on it (collective over the members), with this communicator's options.
    fn split(&mut self, members: &[u32]) -> Result<Option<Box<dyn Comm + Send>>, CommError> {
        super::check_members(members, self.np)?;
        let arch = ListArch {
            pes: members.iter().map(|&p| p as usize).collect(),
        };
        let mine = members.binary_search(&(self.me as u32)).is_ok();
        // Collective over the parent. The runtime returns a team handle on every parent PE, members or not; on a
        // non-member its `team_pe_id` is an error and the handle is dropped here (every PE drops its handle, so the
        // team is torn down consistently).
        let sub = LamellarTeam::create_subteam_from_arch(self.team.clone(), arch);
        let member = sub.as_ref().map(|t| t.team_pe_id().is_ok());
        match (sub, mine && member == Some(true)) {
            (Some(_), false) if !mine && member == Some(false) => Ok(None),
            (Some(t), true) => {
                let opts = CommOpts {
                    tree_max: self.tree.as_ref().map_or(0, |t| t.max),
                    tree_sync: self.tree.as_ref().map_or(TreeSync::Barrier, |t| t.sync),
                    allgather_max: self.allgather_max,
                    node_aware: self.node_opt,
                };
                Ok(Some(Box::new(TeamComm::with_opts(&t, opts)?)))
            }
            (None, false) => Ok(None),
            _ => Err(CommError::Runtime(
                "sub-team membership differs from the member list",
            )),
        }
    }
}

/// The PEs of a [`Comm::split`] sub-team, as ranks of the parent team.
#[derive(Clone, Debug, Hash)]
struct ListArch {
    pes: Vec<usize>,
}

impl lamellar::LamellarArch for ListArch {
    fn num_pes(&self) -> usize {
        self.pes.len()
    }
    fn start_pe(&self) -> usize {
        self.pes.first().copied().unwrap_or(0)
    }
    fn end_pe(&self) -> usize {
        self.pes.last().copied().unwrap_or(0)
    }
    fn parent_pe_id(&self, team_pe: &usize) -> Result<usize, lamellar::IdError> {
        self.pes.get(*team_pe).copied().ok_or(lamellar::IdError {
            parent_pe: usize::MAX,
            team_pe: *team_pe,
        })
    }
    fn team_pe_id(&self, parent_pe: &usize) -> Result<usize, lamellar::IdError> {
        self.pes
            .binary_search(parent_pe)
            .map_err(|_| lamellar::IdError {
                parent_pe: *parent_pe,
                team_pe: usize::MAX,
            })
    }
}
