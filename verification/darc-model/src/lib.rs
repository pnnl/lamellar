//! A Stateright model of the cross-PE protocols of Lamellar's `Darc` (VERIFY-DARC1, phase 1).
//!
//! The model is a plain [`stateright::Model`]: one global state holding every PE's `DarcInner` fields, the tasks
//! that act on them, and the messages in flight. An action is one atomic step of one task, or the delivery of one
//! message. The checker explores every interleaving within the configured bounds.
//!
//! Code references (`// code:`) are to `lamellar-runtime/src` at hardening-0.9 `36a9c37d`: `darc.rs`,
//! `darc/global_rw_darc.rs` and `darc/handle.rs`. See `verification/README.md` for what is modelled, what is
//! abstracted, and how each property maps to the code.

use stateright::{Model, Property};
use std::fmt::Write as _;

/// Most PEs a model state can hold (arrays are fixed-size so states hash cheaply).
pub const MAXP: usize = 3;
/// Team rank 0, which holds the `DistRwLock` that all lock and unlock AMs use.
// code: global_rw_darc.rs read()/write() (~656/~721): `exec_am_pe_tg(0, LockAm{..})`
pub const R0: usize = 0;

/// The `DarcMode` values the protocols use.
// code: darc.rs `enum DarcMode` (~198). Array modes and LocalRw are not modelled; Darc and GlobalRw stand in for
// "a stable mode", and WorldTeam (team Darcs) is out of scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Mode {
    Darc,
    GlobalRw,
    Dropping,
    Dropped,
    RestartDrop,
}

impl Mode {
    // code: darc.rs `DarcMode::drop_am_launched` (~218)
    fn drop_am_launched(self) -> bool {
        matches!(self, Mode::Dropping | Mode::Dropped | Mode::RestartDrop)
    }
}

/// Switches for the known bugs. `true` = the fixed behaviour, `false` = the original (buggy) behaviour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Fixes {
    /// H-1 / CORE-1: the WeakDarc generation check. Off: `upgrade` checks only `valid`, and conversions do not
    /// touch the generation.
    // code: darc.rs WeakDarc::upgrade (~540-576), block_on_conversion (~642), end_conversion (~671)
    pub h1_generation: bool,
    /// GRWD-DROP1: `into_globalrw` swaps the item in before the closing barrier. Off: the closing barrier is inside
    /// `block_on_outstanding` and the swap comes after it.
    // code: darc.rs block_on_conversion_unreleased (~652); handle.rs IntoGlobalRwDarcHandle::poll (~1054-1086)
    pub grwd_swap_before_barrier: bool,
    /// DARC-REVIEW1 C1: the consensus waits for the exact expected local count (0 on the drop path, 1 for a
    /// conversion). Off: `local_cnt > 1 + extra_cnt` (one live Darc tolerated on the drop path).
    // code: darc.rs ~954/~984/~1057 (`> 1 + extra_cnt`) and wait_on_state ~833 (`== 1 + extra_cnt`)
    pub c1_exact_threshold: bool,
    /// DARC-REVIEW1 C1 (second part): `from_network_darc` raises `local_cnt` before `inc_pe_ref_count`. Off: the
    /// code's order (ref count first).
    // code: darc.rs from_network_darc ~2624-2625
    pub c1_local_before_ref: bool,
    /// DARC-REVIEW1 C4: warn instead of restarting the drop. Off: a PE whose `wait_on_state(state, reset=true)`
    /// times out, or that sees a RestartDrop word, restarts the protocol on its own.
    // code: darc.rs wait_on_state ~856-881, block_on_outstanding_inner ~1015-1040 and ~1214-1230
    pub c4_no_restart: bool,
    /// DARC-UPG2 (0.10 proposal, not in any branch): `upgrade` fails once this PE's drop has started (its own mode
    /// is Dropping or Dropped). Model-only switch, to see whether it closes the gap.
    // code: BACKLOG DARC-UPG2; would change WeakDarc::upgrade (~540)
    pub upg2_fail_once_dropping: bool,
}

impl Fixes {
    /// Every fix that exists in code (hardening or the in-flight darc-drop branch). DARC-UPG2 is not included.
    pub const ALL: Fixes = Fixes {
        h1_generation: true,
        grwd_swap_before_barrier: true,
        c1_exact_threshold: true,
        c1_local_before_ref: true,
        c4_no_restart: true,
        upg2_fail_once_dropping: false,
    };
    /// What hardening-0.9 `36a9c37d` does: H-1 and GRWD-DROP1 fixed, C1 and C4 not.
    pub const HARDENING_36A9C37D: Fixes = Fixes {
        h1_generation: true,
        grwd_swap_before_barrier: true,
        c1_exact_threshold: false,
        c1_local_before_ref: false,
        c4_no_restart: false,
        upg2_fail_once_dropping: false,
    };
}

/// Which user program every PE runs (SPMD).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scenario {
    /// Each PE holds one Darc, may send it in AMs and downgrade it, then drops it. Exercises the drop protocol.
    Drop,
    /// Each PE may send and downgrade, then calls `into_globalrw`; then optionally takes one read or write lock,
    /// releases it, and optionally drops the GlobalRwDarc (which runs the drop protocol).
    Convert,
}

/// Model parameters: number of PEs, the program, the bounds, the fix switches.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Config {
    pub name: &'static str,
    pub n: usize,
    pub scenario: Scenario,
    pub fixes: Fixes,
    /// Total number of Darc-carrying AMs the PEs' main programs may send (all PEs together).
    pub sends: u8,
    /// How many times a received Darc may be re-sent from an AM (per message chain).
    pub hops: u8,
    /// Which PEs' main programs may send (bit i = PE i). Restricting this shrinks the state space at N=3.
    pub senders: u8,
    /// Each PE's main program may make one WeakDarc, which may be upgraded once and dropped.
    pub weak: bool,
    /// Which PEs may make a WeakDarc (bit i = PE i).
    pub weak_pes: u8,
    /// Convert scenario: after the conversion each PE takes one lock (read or write, chosen by the checker).
    pub lock: bool,
    /// Convert scenario: after the conversion (and the lock) each PE drops its GlobalRwDarc.
    pub drop_after_convert: bool,
    /// How many `wait_on_state(.., reset=true)` timeouts may happen in total (only reachable with C4 unfixed and
    /// `visible_puts` false).
    pub timeouts: u8,
    /// `true`: a put is visible at its target once the issuing thread's `thread_wait` returns (what the
    /// consensus code assumes). `false`: `broadcast_state`'s mode puts may arrive arbitrarily late, the
    /// hypothetical stalled put that C4's 300 s timeout is for. The consensus counters are always visible at the
    /// next barrier, and `launch_drop!`'s Dropping puts are always asynchronous (they are never waited on, C7).
    pub visible_puts: bool,
}

impl Config {
    pub fn new(name: &'static str, n: usize, scenario: Scenario) -> Config {
        assert!((1..=MAXP).contains(&n));
        Config {
            name,
            n,
            scenario,
            fixes: Fixes::ALL,
            sends: 1,
            hops: 1,
            senders: 0xff,
            weak: false,
            weak_pes: 0xff,
            lock: false,
            drop_after_convert: false,
            timeouts: 0,
            visible_puts: true,
        }
    }
}

/// Lock kinds. CollectiveWrite is not modelled.
// code: global_rw_darc.rs `enum LockType` (~26)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LockKind {
    Read,
    Write,
}

/// A message in flight: an AM, an AM's return, or an RDMA put (a write into the target PE's slot).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Msg {
    /// A user AM carrying a `Darc` (serialized as `__NetworkDarc`). `ver` is the item version the sender's handle
    /// refers to (ghost), `hops` how often the receiver may re-send it.
    // code: darc.rs DarcSerde::ser (~617), From<Darc<T>> for __NetworkDarc (~2527), from_network_darc (~2580)
    Am { from: u8, to: u8, ver: u8, hops: u8 },
    /// `FinishedAm`: returns `cnt` reference credits to the sender of those references.
    // code: darc.rs FinishedAm (~291-307), sent by send_finished (~760)
    Fin { to: u8, cnt: u8 },
    /// A put of PE `from`'s mode into `to`'s `mode_slice[from]`.
    // code: darc.rs launch_drop! (~2023-2047, Dropping), broadcast_state (~890-920)
    Mode { from: u8, to: u8, mode: Mode },
    /// `LockAm` to team rank 0.
    // code: global_rw_darc.rs LockAm (~260-298)
    Lock { from: u8, kind: LockKind },
    /// The LockAm's return: the lock is granted.
    LockOk { to: u8 },
    /// `UnlockAm` to team rank 0, sent from a guard's Drop.
    // code: global_rw_darc.rs UnlockAm (~300-337), guard Drop (~375/~441)
    Unlock { from: u8, kind: LockKind },
    /// The UnlockAm's return (decrements the sender's Darc `am_counters`).
    UnlockOk { to: u8 },
}

/// The PE's main (user) program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Main {
    /// Holds the original Darc; may send it, downgrade it, then drop or convert it.
    Start { downgraded: bool },
    /// The Darc is inside `into_globalrw`'s handle (`OrigDarc`).
    // code: darc.rs into_globalrw (~1941); handle.rs IntoGlobalRwDarcHandle (~992)
    Converting,
    /// Holds the GlobalRwDarc returned by the conversion.
    Converted,
    /// Sent a LockAm and waits for its return (the read/write handle holds a Darc clone).
    // code: global_rw_darc.rs read()/write() (~656/~721)
    LockWait(LockKind),
    /// Holds the guard (and the GlobalRwDarc).
    Locked(LockKind),
    /// Released the guard; still holds the GlobalRwDarc.
    Unlocked,
    /// Holds the handle and does nothing more.
    Idle,
    /// Dropped its handle.
    Done,
}

/// A strong `Darc` held by a task other than the main program: a received user AM, or a successful upgrade.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Holder {
    /// Ghost: the item version this handle was typed for.
    pub ver: u8,
    /// How many more times it may be re-sent.
    pub hops: u8,
    /// `Some(from)`: `from_network_darc` has done one of its two increments (which one depends on
    /// `c1_local_before_ref`); `None`: live.
    pub recv_from: Option<u8>,
    /// Ghost: made by `WeakDarc::upgrade`.
    pub from_upgrade: bool,
}

/// A `WeakDarc` held by the main program.
// code: darc.rs WeakDarc (~502), downgrade (~1460), upgrade (~540), Drop (~581)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Weak {
    /// `WeakDarc::generation`, read by `downgrade` (~1470).
    pub wgen: u8,
    /// Ghost: the item version current at `downgrade`.
    pub ver: u8,
    /// Between upgrade's two steps (count raised, generation and `valid` not yet re-checked).
    pub upgrading: bool,
    /// The one upgrade attempt has been made.
    pub tried: bool,
}

/// A `LockAm` executing on team rank 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LockTask {
    pub from: u8,
    pub kind: LockKind,
    /// Write: 0 = CAS `writer`, 1 = wait `readers == 0`. Read: 0 = wait writer free then `readers += 1`,
    /// 1 = re-check writer.
    pub st: u8,
}

/// Which collective a PE's protocol task is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CollKind {
    None,
    /// `into_globalrw` (the conversion future of `IntoGlobalRwDarcHandle`).
    Conv,
    /// `DroppedWaitAM`.
    // code: darc.rs DroppedWaitAM::exec (~2345)
    Drop,
}

/// Program counter of the protocol task. `B*` states are inside `block_on_outstanding_inner` (~929); a `*W` state
/// means "arrived at that barrier, waiting for the others".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pc {
    Idle,
    /// Conversion: bump the generation to odd.  // code: block_on_conversion(_unreleased) ~642/~652
    CvStart,
    /// `await_all`: wait for this Darc's AMs (lock, unlock).  // code: ~944 inner.await_all(), ~1239
    BAwaitAll,
    /// `while local_cnt > thr { yield }`.  // code: ~984
    BWaitThr0,
    /// `send_finished()`.  // code: ~995
    BSendFin0,
    /// `wait_on_state(orig_state, reset=false)`, polling PE `widx`.  // code: ~1002, wait_on_state ~818
    BWaitOrig,
    /// The barrier after it.  // code: ~1006
    BBar0W,
    /// Loop: `while local_cnt > thr { yield }`.  // code: ~1057
    BWaitThr,
    /// Loop: `send_finished()`, then barrier 1.  // code: ~1060-1063
    BSendFin,
    /// Barrier 1; passing it takes the snapshot and puts the changed ref counts.  // code: ~1062, ~1070-1102
    BBar1W,
    /// Barrier 2; passing it checks the counters.  // code: ~1110, ~1117-1129
    BBar2W,
    /// Barrier 3; passing it puts barrier_id.  // code: ~1132, ~1140-1161
    BBar3W,
    /// Barrier 4; passing it reads the barrier_ids.  // code: ~1171, ~1180-1188
    BBar4W,
    /// Barrier 5; passing it loops or broadcasts `state`.  // code: ~1190, ~1014, ~1205
    BBar5W,
    /// The barrier after the broadcast.  // code: ~1207
    BBarFW,
    /// `wait_on_state(state, reset=true)`, polling PE `widx`.  // code: ~1214
    BWaitState,
    /// The closing barrier (`last_barrier`).  // code: ~1232-1234, conversion_barrier ~659
    BLastBarW,
    /// RestartDrop path: `wait_on_state(RestartDrop, reset=false)`, polling PE `widx`.  // code: ~1021-1028, ~1216-1221
    BRWait,
    /// `block_on_outstanding_inner` returned.
    BDone,
    /// Conversion: swap the item in.  // code: handle.rs ~1061-1077
    CvSwap,
    /// Conversion: the closing barrier after the swap (GRWD-DROP1 fix).  // code: handle.rs ~1083
    CvBarW,
    /// Drop AM: wait until every PE's mode is Dropped.  // code: ~2381-2386
    DWaitDropped,
    /// Drop AM: `valid = false`.  // code: ~2408
    DInvalidate,
    /// Drop AM: wait `dist_cnt == 0 && local_cnt == extra_cnt`, then the drop hook, then free.  // code: ~2409-2466
    DWaitCounts,
    Done,
}

/// The variables of one `block_on_outstanding_inner` call.
// code: darc.rs block_on_outstanding_inner (~929-1236)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Boo {
    /// `state`: the mode to reach (Dropped or GlobalRw).
    pub target: Mode,
    /// The local-count threshold: `1 + extra_cnt` in the code, or the exact count with the C1 fix.
    pub thr: u8,
    /// `last_barrier`.
    pub last_barrier: bool,
    /// `orig_state`: this PE's own mode when the call started (~943).
    pub orig: Mode,
    /// `prev_ref_cnts` (~973).
    pub prev_ref: [u8; MAXP],
    /// `old_ref_cnts`, `old_local_cnt`, `old_dist_cnt` (~1070-1072).
    pub old_ref: [u8; MAXP],
    pub old_local: u8,
    pub old_dist: u8,
    /// `outstanding_refs`.
    pub outstanding: bool,
    /// `barrier_id != 0` (only zero / non-zero matters, ~1184).
    pub bid_ok: bool,
    /// Which PE's mode word a `wait_on_state` loop is polling.
    pub widx: u8,
}

impl Boo {
    fn new(target: Mode, thr: u8, last_barrier: bool, orig: Mode) -> Boo {
        Boo {
            target,
            thr,
            last_barrier,
            orig,
            prev_ref: [0; MAXP],
            old_ref: [0; MAXP],
            old_local: 0,
            old_dist: 0,
            outstanding: true,
            bid_ok: true,
            widx: 0,
        }
    }
}

/// One PE: its `DarcInner` fields, its `DistRwLock` (meaningful on R0), its tasks, and ghost state.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Pe {
    // code: DarcInner (darc.rs ~310-357)
    pub local_cnt: u8,
    pub total_local: u8,
    pub dist_cnt: u8,
    pub total_dist: u8,
    /// `ref_cnt_slice[pe]`: references received from `pe` not yet returned by `send_finished`.
    pub ref_cnt: [u8; MAXP],
    /// `total_ref_cnt_slice[pe]`: references ever received from `pe`.
    pub total_ref: [u8; MAXP],
    /// `mode_slice[pe]`: this PE's view of `pe`'s mode (written by `pe`'s puts).
    pub mode: [Mode; MAXP],
    /// `mode_ref_cnt_slice[pe]`: what `pe` last reported it received from this PE.
    pub mode_ref: [u8; MAXP],
    /// `mode_barrier_slice[pe] != 0`.
    pub mode_bar: [bool; MAXP],
    pub valid: bool,
    pub generation: u8,
    /// `weak_local_cnt`, including the strong side's implicit reference (DARC-WAIT1).
    pub weak_cnt: u8,
    /// `am_counters.outstanding_reqs` of this Darc (lock and unlock AMs; FinishedAm is not counted here).
    pub am_out: u8,
    /// The Darc's per-Darc team barrier: number of arrivals so far (normalised so that the minimum over PEs is 0).
    // code: DarcInner::barrier (~352), Barrier::async_barrier
    pub bar: u8,
    /// `DistRwLock::readers` / `writer` (None = `num_pes`, free).
    // code: global_rw_darc.rs DistRwLock (~33-44)
    pub readers: u8,
    pub writer: Option<u8>,
    /// LockAms executing here.
    pub lock_tasks: Vec<LockTask>,

    // tasks
    pub main: Main,
    /// Ghost: item version the main handle refers to.
    pub main_ver: u8,
    pub weak: Option<Weak>,
    pub holders: Vec<Holder>,
    /// Pending second halves of `Darc::drop` (the `local_cnt == 0` check and `set_dropping`).
    pub tails: u8,
    pub coll: CollKind,
    pub pc: Pc,
    pub boo: Boo,

    // ghost
    /// The item in place: 0 = the original `T`, 1 = the `DistRwLock<T>` from `into_globalrw`.
    pub item_ver: u8,
    /// The drop AM freed the item, barrier, AM counters and LIVE_DARCS entry.
    pub freed: bool,
    /// `release_darc_header` ran.
    pub header_released: bool,
    pub conv_started: bool,
    pub conv_done: bool,
    pub guard: Option<LockKind>,
}

/// The whole system.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct State {
    pub pes: Vec<Pe>,
    /// Messages in flight, a multiset (kept sorted). Delivery order is arbitrary.
    pub net: Vec<Msg>,
    pub sends_left: u8,
    pub timeouts_left: u8,
    /// Violations recorded at the step where they happen (bits `V_*`). A state with a violation has no successors.
    pub viol: u16,
    /// Reachability ghosts.
    pub seen: u16,
}

/// A message arrived for a Darc its receiver had already freed (use after free).
pub const V_MSG_AFTER_FREE: u16 = 1 << 0;
/// A lock or unlock AM read team rank 0's item while it was not (yet) the DistRwLock.
pub const V_LOCK_OLD_ITEM: u16 = 1 << 1;
/// A reference count went below zero (the code panics or wraps).
pub const V_UNDERFLOW: u16 = 1 << 2;
/// A PE freed the item while some PE still held a strong handle or a Darc AM was in flight.
pub const V_FREE_WITH_REFS: u16 = 1 << 3;
/// Violations after which the code would crash or behave arbitrarily: exploration stops there. The others (a free
/// with live references) are observations the code does not notice, so the checker keeps exploring past them to
/// find their consequences.
pub const V_TERMINAL: u16 = !V_FREE_WITH_REFS;
/// writer_unlock's CAS failed (the code panics).
pub const V_UNLOCK_MISMATCH: u16 = 1 << 4;
/// The header was released while a WeakDarc still existed, or a WeakDarc was used after the release.
pub const V_HEADER: u16 = 1 << 5;
/// A received Darc resolved to an item of another type (the AM's handle is for the pre-conversion item).
pub const V_RECV_STALE: u16 = 1 << 6;

pub const S_RESEND: u16 = 1 << 0;
pub const S_UPGRADE_OK: u16 = 1 << 1;
pub const S_UPGRADE_FAIL_GEN: u16 = 1 << 2;
pub const S_CONSENSUS_REPEAT: u16 = 1 << 3;
pub const S_LOCK_GRANTED: u16 = 1 << 4;
pub const S_RESTART: u16 = 1 << 5;
pub const S_FIN_SENT: u16 = 1 << 6;
pub const S_RECV_DURING_DROP: u16 = 1 << 7;
pub const S_UPGRADE_AFTER_CONSENSUS: u16 = 1 << 8;

/// One atomic step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    /// Main program sends its Darc to `to` in an AM.  // code: spawn_am_pe(to, Am{d: d.clone()}) + ser (~617)
    MainSend(u8, u8),
    /// `Darc::downgrade`.  // code: ~1460-1478
    MainDowngrade(u8),
    /// Main program drops its Darc (first half of Darc::drop).  // code: ~2067-2085
    MainDrop(u8),
    /// `into_globalrw().await` starts.  // code: ~1941
    MainConvert(u8),
    /// `read()` / `write()`: clone the Darc into the handle, send LockAm to R0.  // code: ~656/~721
    MainLock(u8, LockKind),
    /// Drop the guard: send UnlockAm to R0, drop the guard's Darc.  // code: ~375-398 / ~441-460
    MainUnlock(u8),
    /// Main program is done and keeps its handle.
    MainIdle(u8),
    /// Second half of a Darc::drop: if `local_cnt == 0`, `set_dropping` and maybe `launch_drop!`.  // code: ~2087-2101
    Tail(u8),
    /// A holder completes `from_network_darc` (its second increment).  // code: ~2624-2625
    HolderRecv(u8, u8),
    /// A holder re-sends its Darc to `to`.
    HolderSend(u8, u8, u8),
    /// A holder drops its Darc (first half of Darc::drop).
    HolderDrop(u8, u8),
    /// `WeakDarc::upgrade` fast-path check and `local_cnt += 1`.  // code: ~549-560
    Upgrade1(u8),
    /// `WeakDarc::upgrade` re-check of `valid` and the generation; success or undo.  // code: ~561-575
    Upgrade2(u8),
    /// `WeakDarc::drop`.  // code: ~581-596
    WeakDrop(u8),
    /// The protocol task's next step.
    Coll(u8),
    /// `send_finished()` from inside a wait loop.  // code: wait_on_state ~833-835, DroppedWaitAM ~2385, ~2411
    CollSendFin(u8),
    /// `wait_on_state(.., reset=true)` times out (C4 path).  // code: ~856-873
    CollTimeout(u8),
    /// A LockAm on R0 takes its next step.
    LockStep(u8),
    /// Deliver one message.
    Deliver(Msg),
}

/// The model: a configuration plus the transition function.
#[derive(Clone, Debug)]
pub struct DarcModel {
    pub cfg: Config,
}

fn sorted_insert<T: Ord>(v: &mut Vec<T>, x: T) {
    let i = v.partition_point(|y| *y <= x);
    v.insert(i, x);
}

impl DarcModel {
    pub fn new(cfg: Config) -> DarcModel {
        DarcModel { cfg }
    }

    fn n(&self) -> usize {
        self.cfg.n
    }

    /// The local-count threshold of a `block_on_outstanding_inner` call.
    // code: `1 + extra_cnt` at ~954/~984/~1057, `== 1 + extra_cnt` at ~833. extra_cnt is 0 for an ordinary Darc
    // (DroppedWaitAM ~2367) and for the conversions (block_on_conversion passes 0, ~644/~654). The conversion
    // handle holds one Darc (OrigDarc), the drop AM none.
    fn thr(&self, kind: CollKind) -> u8 {
        match kind {
            CollKind::Conv => 1,
            _ => {
                if self.cfg.fixes.c1_exact_threshold {
                    0
                } else {
                    1
                }
            }
        }
    }

    fn init_pe(&self) -> Pe {
        Pe {
            local_cnt: 1, // code: Darc::new, the returned handle
            total_local: 1,
            dist_cnt: 0,
            total_dist: 0,
            ref_cnt: [0; MAXP],
            total_ref: [0; MAXP],
            mode: [Mode::Darc; MAXP],
            mode_ref: [0; MAXP],
            mode_bar: [false; MAXP],
            valid: true,
            generation: 0,
            weak_cnt: 1, // code: the strong side's implicit weak reference (DARC-WAIT1)
            am_out: 0,
            bar: 0,
            readers: 0,
            writer: None,
            lock_tasks: vec![],
            main: Main::Start { downgraded: false },
            main_ver: 0,
            weak: None,
            holders: vec![],
            tails: 0,
            coll: CollKind::None,
            pc: Pc::Idle,
            boo: Boo::new(Mode::Darc, 0, false, Mode::Darc),
            item_ver: 0,
            freed: false,
            header_released: false,
            conv_started: false,
            conv_done: false,
            guard: None,
        }
    }

    // ---------------------------------------------------------------- helpers on the state

    fn push(s: &mut State, m: Msg) {
        sorted_insert(&mut s.net, m);
    }

    /// `send_finished`: swap every `ref_cnt[pe]` to zero and send a FinishedAm for each non-zero one.
    // code: darc.rs send_finished (~760-816)
    fn send_finished(s: &mut State, p: usize, n: usize) {
        for q in 0..n {
            let c = s.pes[p].ref_cnt[q];
            if c > 0 {
                s.pes[p].ref_cnt[q] = 0;
                Self::push(
                    s,
                    Msg::Fin {
                        to: q as u8,
                        cnt: c,
                    },
                );
                s.seen |= S_FIN_SENT;
            }
        }
    }

    fn any_ref(pe: &Pe, n: usize) -> bool {
        pe.ref_cnt[..n].iter().any(|&c| c > 0)
    }

    /// First half of `Darc::drop`: `local_cnt -= 1`; if it was the last local reference and refs were received,
    /// `send_finished`; then the tail (the `local_cnt == 0` check) is a separate step.
    // code: darc.rs Drop for Darc (~2067-2085)
    fn darc_drop(s: &mut State, p: usize, n: usize) {
        if s.pes[p].local_cnt == 0 {
            s.viol |= V_UNDERFLOW; // code: ~2075 panic!("darc dropped too many times")
            return;
        }
        let prev = s.pes[p].local_cnt;
        s.pes[p].local_cnt -= 1;
        if prev == 1 && Self::any_ref(&s.pes[p], n) {
            Self::send_finished(s, p, n);
        }
        s.pes[p].tails += 1;
    }

    /// Clone + serialize a Darc into an AM to `to`.
    // code: Clone (~1959: local_cnt += 1, total_local_cnt += 1); DarcSerde::ser (~617: serialize_update_cnts ->
    // dist_cnt += 1, total_dist_cnt += 1, then a clone that `From<Darc>` consumes); the AM's own clone is dropped
    // after serialization. Net: local_cnt unchanged, total_local_cnt raised (only "changed or not" matters to the
    // consensus, so it is raised by one), dist_cnt and total_dist_cnt + 1.
    fn send_darc(s: &mut State, p: usize, to: usize, ver: u8, hops: u8) {
        let pe = &mut s.pes[p];
        pe.dist_cnt += 1;
        pe.total_dist += 1;
        pe.total_local += 1;
        Self::push(
            s,
            Msg::Am {
                from: p as u8,
                to: to as u8,
                ver,
                hops,
            },
        );
    }

    /// `broadcast_state`: store own mode, put it to every other PE, `thread_wait`.
    // code: darc.rs broadcast_state (~890-920)
    fn broadcast(&self, s: &mut State, p: usize, mode: Mode) {
        s.pes[p].mode[p] = mode;
        for q in 0..self.n() {
            if q == p {
                continue;
            }
            if self.cfg.visible_puts {
                if s.pes[q].freed {
                    s.viol |= V_MSG_AFTER_FREE;
                }
                s.pes[q].mode[p] = mode;
            } else {
                Self::push(
                    s,
                    Msg::Mode {
                        from: p as u8,
                        to: q as u8,
                        mode,
                    },
                );
            }
        }
    }

    fn arrive(s: &mut State, p: usize) {
        s.pes[p].bar += 1;
    }

    fn can_pass(&self, s: &State, p: usize) -> bool {
        let b = s.pes[p].bar;
        s.pes[..self.n()].iter().all(|q| q.bar >= b)
    }

    /// Start a `block_on_outstanding_inner` call.
    fn boo_start(s: &mut State, p: usize, target: Mode, thr: u8, last_barrier: bool) {
        let orig = s.pes[p].mode[p]; // code: ~943 orig_state = own mode
        s.pes[p].boo = Boo::new(target, thr, last_barrier, orig);
        s.pes[p].pc = Pc::BAwaitAll;
    }

    /// Loop top: the RestartDrop check, then zero the barrier words.
    // code: ~1015-1056
    fn loop_top(&self, s: &mut State, p: usize) {
        let n = self.n();
        if s.pes[p].mode[..n].contains(&Mode::RestartDrop) {
            self.restart(s, p);
            return;
        }
        let pe = &mut s.pes[p];
        pe.boo.outstanding = false;
        pe.mode_bar[..n].fill(false);
        pe.pc = Pc::BWaitThr;
    }

    /// The RestartDrop path: broadcast RestartDrop, then wait for every PE to show it.
    // code: ~1021-1039 and ~1215-1230
    fn restart(&self, s: &mut State, p: usize) {
        s.seen |= S_RESTART;
        self.broadcast(s, p, Mode::RestartDrop);
        s.pes[p].boo.widx = 0;
        s.pes[p].pc = Pc::BRWait;
    }

    fn boo_done(&self, s: &mut State, p: usize) {
        let pe = &mut s.pes[p];
        match pe.coll {
            CollKind::Conv => pe.pc = Pc::CvSwap,
            CollKind::Drop => {
                pe.boo.widx = 0;
                pe.pc = Pc::DWaitDropped;
            }
            CollKind::None => unreachable!(),
        }
    }

    /// The end of the conversion on this PE: the OrigDarc is dropped, the main program holds the GlobalRwDarc.
    // code: handle.rs ~1058-1060 (Poll::Ready), the handle's drop drops OrigDarc (local_cnt 2 -> 1)
    fn conv_return(s: &mut State, p: usize) {
        let pe = &mut s.pes[p];
        pe.local_cnt -= 1;
        pe.main = Main::Converted;
        pe.main_ver = pe.item_ver;
        pe.conv_done = true;
        pe.coll = CollKind::None;
        pe.pc = Pc::Idle;
    }

    /// Does any PE hold a strong reference, or is a Darc AM in flight?
    fn refs_exist(&self, s: &State) -> bool {
        let n = self.n();
        s.pes[..n].iter().any(|pe| {
            !pe.holders.is_empty()
                || matches!(
                    pe.main,
                    Main::Start { .. }
                        | Main::Converting
                        | Main::Converted
                        | Main::LockWait(_)
                        | Main::Locked(_)
                        | Main::Unlocked
                        | Main::Idle
                )
                || pe.weak.is_some_and(|w| w.upgrading)
        }) || s.net.iter().any(|m| matches!(m, Msg::Am { .. }))
    }

    // ---------------------------------------------------------------- the transition function

    /// Applies `a` to `s`; `None` if `a` is not enabled in `s`.
    pub fn step(&self, s: &State, a: Action) -> Option<State> {
        if s.viol & V_TERMINAL != 0 {
            return None;
        }
        let n = self.n();
        let fx = self.cfg.fixes;
        let mut t = s.clone();
        match a {
            Action::MainSend(p, to) => {
                let (p, to) = (p as usize, to as usize);
                if !matches!(s.pes[p].main, Main::Start { .. })
                    || s.sends_left == 0
                    || to == p
                    || (self.cfg.senders >> p) & 1 == 0
                {
                    return None;
                }
                t.sends_left -= 1;
                let ver = t.pes[p].main_ver;
                Self::send_darc(&mut t, p, to, ver, self.cfg.hops);
            }
            Action::MainDowngrade(p) => {
                let p = p as usize;
                let Main::Start { downgraded: false } = s.pes[p].main else {
                    return None;
                };
                if !self.cfg.weak || (self.cfg.weak_pes >> p) & 1 == 0 {
                    return None;
                }
                let pe = &mut t.pes[p];
                // code: ~1470 generation load, then weak_local_cnt += 1
                pe.weak = Some(Weak {
                    wgen: pe.generation,
                    ver: pe.main_ver,
                    upgrading: false,
                    tried: false,
                });
                pe.weak_cnt += 1;
                pe.main = Main::Start { downgraded: true };
            }
            Action::MainDrop(p) => {
                let p = p as usize;
                let ok = match s.pes[p].main {
                    Main::Start { .. } => self.cfg.scenario == Scenario::Drop,
                    Main::Unlocked | Main::Converted => {
                        self.cfg.drop_after_convert
                            && (s.pes[p].main == Main::Unlocked || !self.cfg.lock)
                    }
                    _ => false,
                };
                if !ok {
                    return None;
                }
                t.pes[p].main = Main::Done;
                Self::darc_drop(&mut t, p, n);
            }
            Action::MainIdle(p) => {
                let p = p as usize;
                let ok = match s.pes[p].main {
                    Main::Unlocked => !self.cfg.drop_after_convert,
                    Main::Converted => !self.cfg.lock && !self.cfg.drop_after_convert,
                    _ => false,
                };
                if !ok {
                    return None;
                }
                t.pes[p].main = Main::Idle;
            }
            Action::MainConvert(p) => {
                let p = p as usize;
                if !matches!(s.pes[p].main, Main::Start { .. })
                    || self.cfg.scenario != Scenario::Convert
                    || s.pes[p].coll != CollKind::None
                {
                    return None;
                }
                let pe = &mut t.pes[p];
                pe.main = Main::Converting;
                pe.coll = CollKind::Conv;
                pe.pc = Pc::CvStart;
            }
            Action::MainLock(p, kind) => {
                let p = p as usize;
                if s.pes[p].main != Main::Converted || !self.cfg.lock {
                    return None;
                }
                let pe = &mut t.pes[p];
                // code: read()/write(): exec_am_pe_tg(0, LockAm, Some(am_counters)); the handle holds self.clone()
                pe.local_cnt += 1;
                pe.total_local += 1;
                pe.am_out += 1;
                pe.main = Main::LockWait(kind);
                Self::push(
                    &mut t,
                    Msg::Lock {
                        from: p as u8,
                        kind,
                    },
                );
            }
            Action::MainUnlock(p) => {
                let p = p as usize;
                let Main::Locked(kind) = s.pes[p].main else {
                    return None;
                };
                // code: guard Drop: spawn_am_pe_tg(0, UnlockAm, Some(am_counters)), then the guard's GlobalRwDarc drops
                t.pes[p].am_out += 1;
                t.pes[p].guard = None;
                t.pes[p].main = Main::Unlocked;
                Self::push(
                    &mut t,
                    Msg::Unlock {
                        from: p as u8,
                        kind,
                    },
                );
                Self::darc_drop(&mut t, p, n);
            }
            Action::Tail(p) => {
                let p = p as usize;
                if s.pes[p].tails == 0 {
                    return None;
                }
                t.pes[p].tails -= 1;
                if t.pes[p].local_cnt == 0 {
                    // code: set_dropping (~731-758): CAS own slot to Dropping unless it is Dropped (DARC-UPG1)
                    let cur = t.pes[p].mode[p];
                    if cur != Mode::Dropped {
                        t.pes[p].mode[p] = Mode::Dropping;
                        if !cur.drop_am_launched() {
                            // code: launch_drop! (~2023-2063): put Dropping to every other PE (put_unmanaged, never
                            // waited on), then exec_am_local(DroppedWaitAM)
                            for q in 0..n {
                                if q != p {
                                    Self::push(
                                        &mut t,
                                        Msg::Mode {
                                            from: p as u8,
                                            to: q as u8,
                                            mode: Mode::Dropping,
                                        },
                                    );
                                }
                            }
                            assert_eq!(t.pes[p].coll, CollKind::None, "drop AM launched twice");
                            t.pes[p].coll = CollKind::Drop;
                            let thr = self.thr(CollKind::Drop);
                            Self::boo_start(&mut t, p, Mode::Dropped, thr, true);
                        }
                    }
                }
            }
            Action::HolderRecv(p, i) => {
                let (p, i) = (p as usize, i as usize);
                let h = *s.pes[p].holders.get(i)?;
                let from = h.recv_from? as usize;
                let pe = &mut t.pes[p];
                if fx.c1_local_before_ref {
                    pe.ref_cnt[from] += 1;
                    pe.total_ref[from] += 1;
                } else {
                    pe.local_cnt += 1;
                    pe.total_local += 1;
                }
                pe.holders.remove(i);
                sorted_insert(
                    &mut pe.holders,
                    Holder {
                        recv_from: None,
                        ..h
                    },
                );
            }
            Action::HolderSend(p, i, to) => {
                let (p, i, to) = (p as usize, i as usize, to as usize);
                let h = *s.pes[p].holders.get(i)?;
                if h.recv_from.is_some() || h.hops == 0 || to == p || to >= n {
                    return None;
                }
                t.pes[p].holders.remove(i);
                sorted_insert(
                    &mut t.pes[p].holders,
                    Holder {
                        hops: h.hops - 1,
                        ..h
                    },
                );
                t.seen |= S_RESEND;
                Self::send_darc(&mut t, p, to, h.ver, h.hops - 1);
            }
            Action::HolderDrop(p, i) => {
                let (p, i) = (p as usize, i as usize);
                let h = *s.pes[p].holders.get(i)?;
                if h.recv_from.is_some() {
                    return None;
                }
                t.pes[p].holders.remove(i);
                Self::darc_drop(&mut t, p, n);
            }
            Action::Upgrade1(p) => {
                let p = p as usize;
                let w = s.pes[p].weak?;
                if w.upgrading || w.tried {
                    return None;
                }
                let pe = &mut t.pes[p];
                if pe.header_released {
                    t.viol |= V_HEADER;
                    return Some(t);
                }
                let stale_gen = fx.h1_generation && (w.wgen & 1 == 1 || pe.generation != w.wgen);
                let upg2 = fx.upg2_fail_once_dropping && pe.mode[p].drop_am_launched();
                if stale_gen || upg2 {
                    // code: ~549-551 fast path: return None without touching the count
                    pe.weak = Some(Weak { tried: true, ..w });
                    if stale_gen {
                        t.seen |= S_UPGRADE_FAIL_GEN;
                    }
                } else {
                    // code: ~559-560
                    pe.local_cnt += 1;
                    pe.total_local += 1;
                    pe.weak = Some(Weak {
                        upgrading: true,
                        ..w
                    });
                }
            }
            Action::Upgrade2(p) => {
                let p = p as usize;
                let w = s.pes[p].weak?;
                if !w.upgrading {
                    return None;
                }
                let hops = self.cfg.hops;
                let pe = &mut t.pes[p];
                pe.weak = Some(Weak {
                    upgrading: false,
                    tried: true,
                    ..w
                });
                let gen_ok = !fx.h1_generation || pe.generation == w.wgen;
                let upg2 = fx.upg2_fail_once_dropping && pe.mode[p].drop_am_launched();
                // code: ~561-562 `valid && generation == self.generation`
                if pe.valid && gen_ok && !upg2 {
                    if pe.coll == CollKind::Drop
                        && !matches!(
                            pe.pc,
                            Pc::BAwaitAll
                                | Pc::BWaitThr0
                                | Pc::BSendFin0
                                | Pc::BWaitOrig
                                | Pc::BBar0W
                        )
                    {
                        t.seen |= S_UPGRADE_AFTER_CONSENSUS;
                    }
                    t.seen |= S_UPGRADE_OK;
                    sorted_insert(
                        &mut t.pes[p].holders,
                        Holder {
                            ver: w.ver,
                            hops,
                            recv_from: None,
                            from_upgrade: true,
                        },
                    );
                } else {
                    // code: ~570-575 undo: a plain fetch_sub, without Darc::drop's tail
                    if pe.local_cnt == 0 {
                        t.viol |= V_UNDERFLOW;
                    } else {
                        pe.local_cnt -= 1;
                    }
                    if !gen_ok {
                        t.seen |= S_UPGRADE_FAIL_GEN;
                    }
                }
            }
            Action::WeakDrop(p) => {
                let p = p as usize;
                let w = s.pes[p].weak?;
                if w.upgrading {
                    return None;
                }
                let pe = &mut t.pes[p];
                pe.weak = None;
                if pe.header_released || pe.weak_cnt == 0 {
                    t.viol |= V_HEADER;
                    return Some(t);
                }
                // code: ~585 fetch_sub == 1 -> release_darc_header
                pe.weak_cnt -= 1;
                if pe.weak_cnt == 0 {
                    pe.header_released = true;
                }
            }
            Action::Coll(p) => {
                let p = p as usize;
                if !self.coll_step(&mut t, p) {
                    return None;
                }
            }
            Action::CollSendFin(p) => {
                let p = p as usize;
                let pe = &s.pes[p];
                if !Self::any_ref(pe, n) {
                    return None;
                }
                let enabled = match pe.pc {
                    Pc::BWaitOrig | Pc::BWaitState | Pc::BRWait => {
                        let target = match pe.pc {
                            Pc::BWaitOrig => pe.boo.orig,
                            Pc::BWaitState => pe.boo.target,
                            _ => Mode::RestartDrop,
                        };
                        pe.mode[pe.boo.widx as usize] != target && pe.local_cnt == pe.boo.thr
                    }
                    // code: ~2384-2386 (`local_cnt == 0`), ~2412 (`local_cnt == extra_cnt`)
                    Pc::DWaitDropped => {
                        pe.mode[pe.boo.widx as usize] != Mode::Dropped && pe.local_cnt == 0
                    }
                    Pc::DWaitCounts => pe.local_cnt == 0,
                    _ => false,
                };
                if !enabled {
                    return None;
                }
                Self::send_finished(&mut t, p, n);
            }
            Action::CollTimeout(p) => {
                let p = p as usize;
                let pe = &s.pes[p];
                if fx.c4_no_restart
                    || s.timeouts_left == 0
                    || pe.pc != Pc::BWaitState
                    || pe.mode[pe.boo.widx as usize] == pe.boo.target
                {
                    return None;
                }
                t.timeouts_left -= 1;
                self.restart(&mut t, p);
            }
            Action::LockStep(i) => {
                let i = i as usize;
                let lt = *s.pes[R0].lock_tasks.get(i)?;
                let r0 = &mut t.pes[R0];
                let mut granted = false;
                match (lt.kind, lt.st) {
                    // code: async_writer_lock (~129-145): CAS writer num_pes -> pe, then wait readers == 0
                    (LockKind::Write, 0) => {
                        if r0.writer.is_some() {
                            return None;
                        }
                        r0.writer = Some(lt.from);
                        r0.lock_tasks[i].st = 1;
                    }
                    (LockKind::Write, _) => {
                        if r0.readers != 0 {
                            return None;
                        }
                        granted = true;
                    }
                    // code: async_reader_lock (~99-123)
                    (LockKind::Read, 0) => {
                        if r0.writer.is_some() {
                            return None;
                        }
                        r0.readers += 1;
                        r0.lock_tasks[i].st = 1;
                    }
                    (LockKind::Read, _) => {
                        if r0.writer.is_none() {
                            granted = true;
                        } else {
                            r0.readers -= 1;
                            r0.lock_tasks[i].st = 0;
                        }
                    }
                }
                if granted {
                    r0.lock_tasks.remove(i);
                    Self::push(&mut t, Msg::LockOk { to: lt.from });
                } else {
                    t.pes[R0].lock_tasks.sort();
                }
            }
            Action::Deliver(m) => {
                let idx = s.net.iter().position(|x| *x == m)?;
                t.net.remove(idx);
                self.deliver(&mut t, m);
            }
        }
        self.normalise(&mut t);
        Some(t)
    }

    fn deliver(&self, t: &mut State, m: Msg) {
        let fx = self.cfg.fixes;
        match m {
            Msg::Am {
                from,
                to,
                ver,
                hops,
            } => {
                let (from, p) = (from as usize, to as usize);
                if t.pes[p].freed {
                    // code: from_network_darc misses LIVE_DARCS and falls back to address translation (~2607-2616)
                    t.viol |= V_MSG_AFTER_FREE;
                    return;
                }
                if ver != t.pes[p].item_ver {
                    t.viol |= V_RECV_STALE;
                    return;
                }
                if t.pes[p].coll == CollKind::Drop {
                    t.seen |= S_RECV_DURING_DROP;
                }
                let pe = &mut t.pes[p];
                // code: ~2624 inc_pe_ref_count(orig_team_pe, 1) then ~2625 local_cnt += 1 (or the C1 order fix)
                if fx.c1_local_before_ref {
                    pe.local_cnt += 1;
                    pe.total_local += 1;
                } else {
                    pe.ref_cnt[from] += 1;
                    pe.total_ref[from] += 1;
                }
                sorted_insert(
                    &mut pe.holders,
                    Holder {
                        ver,
                        hops,
                        recv_from: Some(from as u8),
                        from_upgrade: false,
                    },
                );
            }
            Msg::Fin { to, cnt } => {
                let p = to as usize;
                if t.pes[p].freed {
                    t.viol |= V_MSG_AFTER_FREE;
                    return;
                }
                // code: FinishedAm::exec ~304 dist_cnt.fetch_sub
                if t.pes[p].dist_cnt < cnt {
                    t.viol |= V_UNDERFLOW;
                    return;
                }
                t.pes[p].dist_cnt -= cnt;
            }
            Msg::Mode { from, to, mode } => {
                let p = to as usize;
                if t.pes[p].freed {
                    t.viol |= V_MSG_AFTER_FREE;
                    return;
                }
                t.pes[p].mode[from as usize] = mode;
            }
            Msg::Lock { from, kind } => {
                let r0 = &mut t.pes[R0];
                if r0.freed {
                    t.viol |= V_MSG_AFTER_FREE;
                    return;
                }
                // code: LockAm::exec ~279 `inner.item()` read as a DistRwLock
                if r0.item_ver == 0 {
                    t.viol |= V_LOCK_OLD_ITEM;
                    return;
                }
                sorted_insert(&mut r0.lock_tasks, LockTask { from, kind, st: 0 });
            }
            Msg::LockOk { to } => {
                let pe = &mut t.pes[to as usize];
                let Main::LockWait(kind) = pe.main else {
                    unreachable!("LockOk without a waiting lock")
                };
                pe.am_out -= 1;
                pe.main = Main::Locked(kind);
                pe.guard = Some(kind);
                t.seen |= S_LOCK_GRANTED;
            }
            Msg::Unlock { from, kind } => {
                let r0 = &mut t.pes[R0];
                if r0.freed {
                    t.viol |= V_MSG_AFTER_FREE;
                    return;
                }
                if r0.item_ver == 0 {
                    t.viol |= V_LOCK_OLD_ITEM;
                    return;
                }
                match kind {
                    // code: reader_unlock ~183
                    LockKind::Read => {
                        if r0.readers == 0 {
                            t.viol |= V_UNDERFLOW;
                            return;
                        }
                        r0.readers -= 1;
                    }
                    // code: writer_unlock ~201 (CAS pe -> num_pes, panics otherwise)
                    LockKind::Write => {
                        if r0.writer != Some(from) {
                            t.viol |= V_UNLOCK_MISMATCH;
                            return;
                        }
                        r0.writer = None;
                    }
                }
                Self::push(t, Msg::UnlockOk { to: from });
            }
            Msg::UnlockOk { to } => {
                t.pes[to as usize].am_out -= 1;
            }
        }
    }

    /// One step of the protocol task (`block_on_outstanding_inner`, the conversion handle, or DroppedWaitAM).
    /// Returns false if the task is blocked or idle.
    fn coll_step(&self, t: &mut State, p: usize) -> bool {
        let n = self.n();
        let fx = self.cfg.fixes;
        let pc = t.pes[p].pc;
        match pc {
            Pc::Idle | Pc::Done => return false,
            Pc::CvStart => {
                // code: block_on_conversion(_unreleased) ~643/~653 generation.fetch_or(1)
                if fx.h1_generation {
                    t.pes[p].generation |= 1;
                }
                t.pes[p].conv_started = true;
                let thr = self.thr(CollKind::Conv);
                // GRWD-DROP1 fixed: block_on_conversion_unreleased (last_barrier false), barrier after the swap.
                Self::boo_start(t, p, Mode::GlobalRw, thr, !fx.grwd_swap_before_barrier);
            }
            Pc::BAwaitAll => {
                // code: await_all (~1239): this Darc's AMs (lock/unlock) have completed
                if t.pes[p].am_out != 0 {
                    return false;
                }
                t.pes[p].pc = Pc::BWaitThr0;
            }
            Pc::BWaitThr0 | Pc::BWaitThr => {
                if t.pes[p].local_cnt > t.pes[p].boo.thr {
                    return false;
                }
                t.pes[p].pc = if pc == Pc::BWaitThr0 {
                    Pc::BSendFin0
                } else {
                    Pc::BSendFin
                };
            }
            Pc::BSendFin0 => {
                Self::send_finished(t, p, n);
                t.pes[p].boo.widx = 0;
                t.pes[p].pc = Pc::BWaitOrig;
            }
            Pc::BWaitOrig | Pc::BWaitState | Pc::BRWait | Pc::DWaitDropped => {
                let pe = &t.pes[p];
                let target = match pc {
                    Pc::BWaitOrig => pe.boo.orig,
                    Pc::BWaitState => pe.boo.target,
                    Pc::BRWait => Mode::RestartDrop,
                    _ => Mode::Dropped,
                };
                let w = pe.boo.widx as usize;
                if pe.mode[w] != target {
                    // code: wait_on_state ~874-881: with reset, a RestartDrop word makes it return false
                    if pc == Pc::BWaitState
                        && !fx.c4_no_restart
                        && pe.mode[..n].contains(&Mode::RestartDrop)
                    {
                        self.restart(t, p);
                        return true;
                    }
                    return false;
                }
                if w + 1 < n {
                    t.pes[p].boo.widx += 1;
                    return true;
                }
                match pc {
                    Pc::BWaitOrig => {
                        Self::arrive(t, p); // code: ~1006
                        t.pes[p].pc = Pc::BBar0W;
                    }
                    Pc::BWaitState => {
                        if t.pes[p].boo.last_barrier {
                            Self::arrive(t, p); // code: ~1232-1234
                            t.pes[p].pc = Pc::BLastBarW;
                        } else {
                            t.pes[p].pc = Pc::BDone;
                            self.boo_done(t, p);
                        }
                    }
                    Pc::BRWait => {
                        // code: ~1028/~1222 broadcast orig_state, then the recursive block_on_outstanding_inner
                        let orig = t.pes[p].boo.orig;
                        self.broadcast(t, p, orig);
                        let b = t.pes[p].boo;
                        Self::boo_start(t, p, b.target, b.thr, b.last_barrier);
                    }
                    _ => {
                        t.pes[p].pc = Pc::DInvalidate;
                    }
                }
            }
            Pc::BBar0W => {
                if !self.can_pass(t, p) {
                    return false;
                }
                self.loop_top(t, p);
            }
            Pc::BSendFin => {
                Self::send_finished(t, p, n);
                Self::arrive(t, p); // code: ~1062 barrier 1
                t.pes[p].pc = Pc::BBar1W;
            }
            Pc::BBar1W => {
                if !self.can_pass(t, p) {
                    return false;
                }
                // code: ~1070-1102 snapshot, put the changed ref counts (completed by thread_wait before barrier 2)
                let snap_ref = t.pes[p].total_ref;
                let (tl, td) = (t.pes[p].total_local, t.pes[p].total_dist);
                {
                    let pe = &mut t.pes[p];
                    pe.boo.old_ref = snap_ref;
                    pe.boo.old_local = tl;
                    pe.boo.old_dist = td;
                }
                for q in 0..n {
                    if t.pes[p].boo.prev_ref[q] != snap_ref[q] {
                        if t.pes[q].freed {
                            t.viol |= V_MSG_AFTER_FREE;
                        }
                        t.pes[q].mode_ref[p] = snap_ref[q];
                        t.pes[p].boo.outstanding = true;
                        t.pes[p].boo.bid_ok = false;
                    }
                }
                Self::arrive(t, p); // code: ~1110 barrier 2
                t.pes[p].pc = Pc::BBar2W;
            }
            Pc::BBar2W => {
                if !self.can_pass(t, p) {
                    return false;
                }
                // code: ~1117-1129
                let pe = &mut t.pes[p];
                let mut out = pe.boo.outstanding;
                out |= pe.boo.old_local != pe.total_local;
                out |= pe.boo.old_dist != pe.total_dist;
                let mut sum: u16 = 0;
                for q in 0..n {
                    out |= pe.boo.old_ref[q] != pe.total_ref[q];
                    sum += pe.mode_ref[q] as u16;
                }
                out |= sum != pe.boo.old_dist as u16;
                pe.boo.outstanding = out;
                if out {
                    pe.boo.bid_ok = false;
                }
                Self::arrive(t, p); // code: ~1132 barrier 3
                t.pes[p].pc = Pc::BBar3W;
            }
            Pc::BBar3W => {
                if !self.can_pass(t, p) {
                    return false;
                }
                // code: ~1140-1161 put barrier_id to every PE (itself included)
                let bid = t.pes[p].boo.bid_ok;
                for q in 0..n {
                    if t.pes[q].freed {
                        t.viol |= V_MSG_AFTER_FREE;
                    }
                    t.pes[q].mode_bar[p] = bid;
                }
                Self::arrive(t, p); // code: ~1171 barrier 4
                t.pes[p].pc = Pc::BBar4W;
            }
            Pc::BBar4W => {
                if !self.can_pass(t, p) {
                    return false;
                }
                // code: ~1180-1188
                let pe = &mut t.pes[p];
                if pe.mode_bar[..n].iter().any(|b| !b) {
                    pe.boo.outstanding = true;
                }
                pe.boo.bid_ok = true; // barrier_id = old_barrier_id + 1, never 0
                pe.boo.prev_ref = pe.boo.old_ref;
                Self::arrive(t, p); // code: ~1190 barrier 5
                t.pes[p].pc = Pc::BBar5W;
            }
            Pc::BBar5W => {
                if !self.can_pass(t, p) {
                    return false;
                }
                if t.pes[p].boo.outstanding {
                    t.seen |= S_CONSENSUS_REPEAT;
                    self.loop_top(t, p);
                } else {
                    // code: ~1205 broadcast_state(state), ~1207 barrier
                    let target = t.pes[p].boo.target;
                    self.broadcast(t, p, target);
                    Self::arrive(t, p);
                    t.pes[p].pc = Pc::BBarFW;
                }
            }
            Pc::BBarFW => {
                if !self.can_pass(t, p) {
                    return false;
                }
                t.pes[p].boo.widx = 0;
                t.pes[p].pc = Pc::BWaitState;
            }
            Pc::BLastBarW => {
                if !self.can_pass(t, p) {
                    return false;
                }
                t.pes[p].pc = Pc::BDone;
                self.boo_done(t, p);
            }
            Pc::BDone => unreachable!(),
            Pc::CvSwap => {
                // code: handle.rs ~1061-1077: inc_local_cnt, set_item_and_drop(DistRwLock), end_conversion
                let pe = &mut t.pes[p];
                pe.local_cnt += 1;
                pe.total_local += 1;
                pe.item_ver += 1;
                if fx.h1_generation {
                    pe.generation += 1;
                }
                if fx.grwd_swap_before_barrier {
                    Self::arrive(t, p); // code: handle.rs ~1083 conversion_barrier
                    t.pes[p].pc = Pc::CvBarW;
                } else {
                    Self::conv_return(t, p);
                }
            }
            Pc::CvBarW => {
                if !self.can_pass(t, p) {
                    return false;
                }
                Self::conv_return(t, p);
            }
            Pc::DInvalidate => {
                t.pes[p].valid = false; // code: ~2408
                t.pes[p].pc = Pc::DWaitCounts;
            }
            Pc::DWaitCounts => {
                let pe = &t.pes[p];
                // code: ~2409-2410 (extra_cnt = 0 for an ordinary Darc)
                if pe.dist_cnt != 0 || pe.local_cnt != 0 {
                    return false;
                }
                // code: the drop hook (~2433-2462): GlobalRwDarc::drop waits for dirty_num_locks() == 0
                if pe.item_ver == 1 && (pe.readers != 0 || pe.writer.is_some()) {
                    return false;
                }
                if self.refs_exist(t) {
                    t.viol |= V_FREE_WITH_REFS;
                }
                // code: ~2466 free_item, ~2470-2478 barrier, AM counters, LIVE_DARCS; ~2483 weak_local_cnt -= 1
                let pe = &mut t.pes[p];
                pe.freed = true;
                pe.weak_cnt -= 1;
                if pe.weak_cnt == 0 {
                    pe.header_released = true;
                }
                pe.coll = CollKind::None;
                pe.pc = Pc::Done;
            }
        }
        true
    }

    /// Canonical form: messages and tasks sorted (done on insert), barrier counts shifted so the minimum is 0.
    fn normalise(&self, t: &mut State) {
        let n = self.n();
        let m = t.pes[..n].iter().map(|p| p.bar).min().unwrap_or(0);
        if m > 0 {
            for p in &mut t.pes[..n] {
                p.bar -= m;
            }
        }
    }

    /// Every action that is enabled in `s`.
    pub fn enabled(&self, s: &State) -> Vec<(Action, State)> {
        let mut cand = Vec::new();
        self.candidates(s, &mut cand);
        cand.into_iter()
            .filter_map(|a| self.step(s, a).map(|t| (a, t)))
            .collect()
    }

    fn candidates(&self, s: &State, out: &mut Vec<Action>) {
        if s.viol & V_TERMINAL != 0 {
            return;
        }
        let n = self.n() as u8;
        for p in 0..n {
            let pe = &s.pes[p as usize];
            match pe.main {
                Main::Start { .. } => {
                    for to in 0..n {
                        out.push(Action::MainSend(p, to));
                    }
                    out.push(Action::MainDowngrade(p));
                    out.push(Action::MainDrop(p));
                    out.push(Action::MainConvert(p));
                }
                Main::Converted => {
                    out.push(Action::MainLock(p, LockKind::Read));
                    out.push(Action::MainLock(p, LockKind::Write));
                    out.push(Action::MainDrop(p));
                    out.push(Action::MainIdle(p));
                }
                Main::Locked(_) => out.push(Action::MainUnlock(p)),
                Main::Unlocked => {
                    out.push(Action::MainDrop(p));
                    out.push(Action::MainIdle(p));
                }
                _ => {}
            }
            if pe.tails > 0 {
                out.push(Action::Tail(p));
            }
            for (i, h) in pe.holders.iter().enumerate() {
                let i = i as u8;
                if h.recv_from.is_some() {
                    out.push(Action::HolderRecv(p, i));
                } else {
                    out.push(Action::HolderDrop(p, i));
                    if h.hops > 0 {
                        for to in 0..n {
                            out.push(Action::HolderSend(p, i, to));
                        }
                    }
                }
            }
            if pe.weak.is_some() {
                out.push(Action::Upgrade1(p));
                out.push(Action::Upgrade2(p));
                out.push(Action::WeakDrop(p));
            }
            if pe.pc != Pc::Idle && pe.pc != Pc::Done {
                out.push(Action::Coll(p));
                out.push(Action::CollSendFin(p));
                out.push(Action::CollTimeout(p));
            }
            if p as usize == R0 {
                for i in 0..pe.lock_tasks.len() {
                    out.push(Action::LockStep(i as u8));
                }
            }
        }
        let mut last: Option<Msg> = None;
        for m in &s.net {
            if last != Some(*m) {
                out.push(Action::Deliver(*m));
                last = Some(*m);
            }
        }
    }

    /// Nothing left to do: every task has finished and no message is in flight.
    pub fn finished(&self, s: &State) -> bool {
        s.net.is_empty()
            && s.pes[..self.n()].iter().all(|pe| {
                matches!(pe.main, Main::Done | Main::Idle)
                    && pe.holders.is_empty()
                    && pe.tails == 0
                    && pe.lock_tasks.is_empty()
                    && matches!(pe.pc, Pc::Idle | Pc::Done)
                    && pe.weak.is_none_or(|w| !w.upgrading)
            })
    }

    // ---------------------------------------------------------------- properties (also used by the tests)

    /// No message (AM, FinishedAm, lock/unlock AM, put) reached a PE after that PE freed the Darc.
    pub fn p_no_msg_after_free(&self, s: &State) -> bool {
        s.viol & V_MSG_AFTER_FREE == 0
    }
    /// No PE freed the item while a strong handle existed on any PE or a Darc AM was in flight.
    pub fn p_free_without_refs(&self, s: &State) -> bool {
        s.viol & V_FREE_WITH_REFS == 0
    }
    /// The header (counters, mode words) is released only after the last WeakDarc on that PE is gone.
    pub fn p_header_after_weaks(&self, s: &State) -> bool {
        s.viol & V_HEADER == 0
            && s.pes[..self.n()]
                .iter()
                .all(|pe| !pe.header_released || pe.weak.is_none())
    }
    /// Lock and unlock AMs on team rank 0 always find the DistRwLock, never the pre-conversion item.
    pub fn p_lock_sees_lock(&self, s: &State) -> bool {
        s.viol & V_LOCK_OLD_ITEM == 0
    }
    /// A WeakDarc taken before a conversion never upgrades to a handle on the converted item.
    pub fn p_weak_not_stale(&self, s: &State) -> bool {
        s.pes[..self.n()].iter().all(|pe| {
            pe.holders
                .iter()
                .all(|h| !h.from_upgrade || h.ver == pe.item_ver)
        })
    }
    /// Every strong handle (and every received Darc) is typed for the item that is in place on its PE.
    pub fn p_no_stale_handle(&self, s: &State) -> bool {
        s.viol & V_RECV_STALE == 0
            && s.pes[..self.n()].iter().all(|pe| {
                pe.holders.iter().all(|h| h.ver == pe.item_ver)
                    && (!matches!(
                        pe.main,
                        Main::Converted
                            | Main::LockWait(_)
                            | Main::Locked(_)
                            | Main::Unlocked
                            | Main::Idle
                    ) || pe.main_ver == pe.item_ver)
            })
    }
    /// Lock mutual exclusion: a write guard excludes every other guard.
    pub fn p_lock_mutex(&self, s: &State) -> bool {
        let n = self.n();
        let w = s.pes[..n]
            .iter()
            .filter(|pe| pe.guard == Some(LockKind::Write))
            .count();
        let r = s.pes[..n]
            .iter()
            .filter(|pe| pe.guard == Some(LockKind::Read))
            .count();
        s.viol & V_UNLOCK_MISMATCH == 0 && (w == 0 || (w == 1 && r == 0))
    }
    /// After a PE has returned from the conversion, and until some PE starts dropping, every PE's view of every
    /// PE's mode is GlobalRw (the drop modes are allowed once a drop starts).
    pub fn p_modes_agree(&self, s: &State) -> bool {
        let n = self.n();
        let ok = |m: Mode| matches!(m, Mode::GlobalRw | Mode::Dropping | Mode::Dropped);
        if !s.pes[..n].iter().any(|pe| pe.conv_done) {
            return true;
        }
        s.pes[..n]
            .iter()
            .all(|pe| pe.mode[..n].iter().all(|&m| ok(m)))
    }
    /// Reference counts never go below zero.
    pub fn p_no_underflow(&self, s: &State) -> bool {
        s.viol & V_UNDERFLOW == 0
    }
    /// No deadlock: a state without successors is a finished one (or one that already violates a property).
    pub fn p_no_deadlock(&self, s: &State) -> bool {
        s.viol & V_TERMINAL != 0 || self.finished(s) || self.has_enabled(s)
    }

    /// Does every PE free the Darc in this scenario (the drop scenario, or a drop after the conversion)?
    pub fn expects_free(&self) -> bool {
        self.cfg.scenario == Scenario::Drop || self.cfg.drop_after_convert
    }

    /// Is any action enabled (stops at the first one)?
    pub fn has_enabled(&self, s: &State) -> bool {
        let mut cand = Vec::new();
        self.candidates(s, &mut cand);
        cand.into_iter().any(|a| self.step(s, a).is_some())
    }

    // ---------------------------------------------------------------- traces

    /// A short description of one PE.
    pub fn pe_summary(&self, s: &State, p: usize) -> String {
        let pe = &s.pes[p];
        let n = self.n();
        let mut o = String::new();
        let modes: Vec<String> = pe.mode[..n].iter().map(|m| format!("{m:?}")).collect();
        let _ = write!(
            o,
            "PE{p}: main={:?} lc={} dc={} ref={:?} modes=[{}] valid={} gen={} item={} bar={} pc={:?}",
            pe.main,
            pe.local_cnt,
            pe.dist_cnt,
            &pe.ref_cnt[..n],
            modes.join(","),
            pe.valid,
            pe.generation,
            if pe.item_ver == 0 { "T" } else { "DistRwLock" },
            pe.bar,
            pe.pc
        );
        if !pe.holders.is_empty() {
            let _ = write!(o, " holders={:?}", pe.holders);
        }
        if let Some(w) = pe.weak {
            let _ = write!(o, " weak(gen={},upgrading={})", w.wgen, w.upgrading);
        }
        if pe.freed {
            o.push_str(" FREED");
        }
        if p == R0 && (pe.readers > 0 || pe.writer.is_some()) {
            let _ = write!(o, " lock(readers={},writer={:?})", pe.readers, pe.writer);
        }
        o
    }

    /// The whole path as text: each action, followed by the state of the PE(s) it touched.
    pub fn format_path(&self, init: &State, actions: &[Action]) -> String {
        let mut o = String::new();
        let mut s = init.clone();
        let _ = writeln!(o, "config: {:?}", self.cfg);
        for p in 0..self.n() {
            let _ = writeln!(o, "  {}", self.pe_summary(&s, p));
        }
        for (i, a) in actions.iter().enumerate() {
            let t = self.step(&s, *a).expect("trace step not enabled");
            let _ = writeln!(o, "{:3}. {:?}", i + 1, a);
            for p in 0..self.n() {
                if t.pes[p] != s.pes[p] {
                    let _ = writeln!(o, "      {}", self.pe_summary(&t, p));
                }
            }
            if t.viol != s.viol {
                let _ = writeln!(o, "      VIOLATION bits {:#09b}", t.viol);
            }
            s = t;
        }
        if !s.net.is_empty() {
            let _ = writeln!(o, "in flight at the end: {:?}", s.net);
        }
        o
    }
}

impl Model for DarcModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        let pes: Vec<Pe> = (0..self.n()).map(|_| self.init_pe()).collect();
        vec![State {
            pes,
            net: vec![],
            sends_left: self.cfg.sends,
            timeouts_left: self.cfg.timeouts,
            viol: 0,
            seen: 0,
        }]
    }

    fn actions(&self, s: &State, actions: &mut Vec<Action>) {
        let mut cand = Vec::new();
        self.candidates(s, &mut cand);
        for a in cand {
            if self.step(s, a).is_some() {
                actions.push(a);
            }
        }
    }

    fn next_state(&self, s: &State, a: Action) -> Option<State> {
        self.step(s, a)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("no message after free", |m: &Self, s: &State| {
                m.p_no_msg_after_free(s)
            }),
            Property::always("free only without strong refs", |m: &Self, s: &State| {
                m.p_free_without_refs(s)
            }),
            Property::always(
                "header released after the last WeakDarc",
                |m: &Self, s: &State| m.p_header_after_weaks(s),
            ),
            Property::always("lock AM sees the DistRwLock", |m: &Self, s: &State| {
                m.p_lock_sees_lock(s)
            }),
            Property::always(
                "WeakDarc never upgrades across a conversion",
                |m: &Self, s: &State| m.p_weak_not_stale(s),
            ),
            Property::always("no stale-typed handle", |m: &Self, s: &State| {
                m.p_no_stale_handle(s)
            }),
            Property::always("lock mutual exclusion", |m: &Self, s: &State| {
                m.p_lock_mutex(s)
            }),
            Property::always("modes agree after conversion", |m: &Self, s: &State| {
                m.p_modes_agree(s)
            }),
            Property::always("no count underflow", |m: &Self, s: &State| {
                m.p_no_underflow(s)
            }),
            Property::always("no deadlock", |m: &Self, s: &State| m.p_no_deadlock(s)),
            // bounded liveness (phase 2 cross-check of the SPIN model). Stateright checks an `eventually` property
            // only at terminal states (no successors): a path that ends in a cycle is not reported (stateright
            // 0.31 lib.rs `Property::eventually`), and there is no fairness. The goals below are monotone (once
            // true they stay true), so "true at every terminal state" is what is checked, which here is
            // deadlock freedom with a goal; livelock and fairness need SPIN (verification/darc-spin).
            Property::eventually("eventually every PE freed", |m: &Self, s: &State| {
                !m.expects_free() || s.pes[..m.n()].iter().all(|pe| pe.freed)
            }),
            Property::eventually("eventually every PE converted", |m: &Self, s: &State| {
                m.cfg.scenario != Scenario::Convert || s.pes[..m.n()].iter().all(|pe| pe.conv_done)
            }),
            Property::eventually("eventually every lock granted", |m: &Self, s: &State| {
                !m.cfg.lock
                    || s.pes[..m.n()].iter().all(|pe| {
                        matches!(
                            pe.main,
                            Main::Locked(_) | Main::Unlocked | Main::Idle | Main::Done
                        )
                    })
            }),
            // reachability: the interesting states are actually reached
            Property::sometimes("reach: every PE freed", |m: &Self, s: &State| {
                s.pes[..m.n()].iter().all(|pe| pe.freed)
            }),
            Property::sometimes("reach: every PE converted", |m: &Self, s: &State| {
                s.pes[..m.n()].iter().all(|pe| pe.conv_done)
            }),
            Property::sometimes("reach: a re-sent Darc", |_: &Self, s: &State| {
                s.seen & S_RESEND != 0
            }),
            Property::sometimes("reach: consensus loop repeats", |_: &Self, s: &State| {
                s.seen & S_CONSENSUS_REPEAT != 0
            }),
            Property::sometimes(
                "reach: Darc AM received during a drop",
                |_: &Self, s: &State| s.seen & S_RECV_DURING_DROP != 0,
            ),
            Property::sometimes("reach: upgrade succeeds", |_: &Self, s: &State| {
                s.seen & S_UPGRADE_OK != 0
            }),
            Property::sometimes(
                "reach: upgrade refused by the generation",
                |_: &Self, s: &State| s.seen & S_UPGRADE_FAIL_GEN != 0,
            ),
            Property::sometimes(
                "reach: upgrade after this PE's consensus",
                |_: &Self, s: &State| s.seen & S_UPGRADE_AFTER_CONSENSUS != 0,
            ),
            Property::sometimes("reach: lock granted", |_: &Self, s: &State| {
                s.seen & S_LOCK_GRANTED != 0
            }),
            Property::sometimes(
                "reach: write lock with a reader waiting",
                |m: &Self, s: &State| {
                    s.pes[R0].writer.is_some()
                        && s.pes[R0]
                            .lock_tasks
                            .iter()
                            .any(|t| t.kind == LockKind::Read)
                        && m.n() > 1
                },
            ),
            Property::sometimes("reach: RestartDrop", |_: &Self, s: &State| {
                s.seen & S_RESTART != 0
            }),
            Property::sometimes("reach: finished", |m: &Self, s: &State| {
                m.finished(s) && s.viol == 0
            }),
        ]
    }
}

/// The named configurations used by the tests and `run.sh`.
pub mod configs {
    use super::*;

    /// Drop protocol, AMs that carry the Darc and re-send it.
    pub fn drop(n: usize) -> Config {
        let mut c = Config::new("drop", n, Scenario::Drop);
        c.sends = 1;
        c.hops = 1;
        c
    }

    /// Drop protocol with WeakDarcs.
    pub fn drop_weak(n: usize) -> Config {
        let mut c = drop(n);
        c.name = "drop-weak";
        c.weak = true;
        // the upgraded handle itself may be sent (hops); no main-program sends, to keep the state space small
        c.sends = 0;
        c
    }

    /// Conversion, then one lock per PE.
    pub fn conv_lock(n: usize) -> Config {
        let mut c = Config::new("conv-lock", n, Scenario::Convert);
        c.lock = true;
        c.sends = 0;
        c
    }

    /// Conversion with a Darc AM in flight and WeakDarcs (no lock).
    pub fn conv_weak(n: usize) -> Config {
        let mut c = Config::new("conv-weak", n, Scenario::Convert);
        c.weak = true;
        c.sends = 1;
        c.hops = 1;
        c
    }

    /// Conversion, lock, then drop of the GlobalRwDarc.
    pub fn conv_lock_drop(n: usize) -> Config {
        let mut c = conv_lock(n);
        c.name = "conv-lock-drop";
        c.drop_after_convert = true;
        c
    }

    /// Every configuration by name (for run.sh).
    pub fn by_name(name: &str, n: usize) -> Option<Config> {
        let mut c = match name {
            "drop" => drop(n),
            "drop-weak" => drop_weak(n),
            "drop-weak-upg2" => {
                let mut c = drop_weak(n);
                c.name = "drop-weak-upg2";
                c.fixes.upg2_fail_once_dropping = true;
                c
            }
            "drop-sends2" => {
                let mut c = drop(n);
                c.name = "drop-sends2";
                c.sends = 2;
                c
            }
            "conv-lock" => conv_lock(n),
            "conv-weak" => conv_weak(n),
            "conv-weak-small" => {
                let mut c = conv_weak(n);
                c.name = "conv-weak-small";
                c.sends = 0;
                c
            }
            "conv-lock-drop" => conv_lock_drop(n),
            "conv-full" => {
                let mut c = conv_lock_drop(n);
                c.name = "conv-full";
                c.weak = true;
                c
            }
            // must-fail: each known bug reintroduced alone
            "mf-h1" => {
                let mut c = conv_weak(n);
                c.name = "mf-h1";
                c.sends = 0;
                c.fixes.h1_generation = false;
                c
            }
            "mf-grwd-drop1" => {
                let mut c = conv_lock(n);
                c.name = "mf-grwd-drop1";
                c.fixes.grwd_swap_before_barrier = false;
                c
            }
            "mf-c1" => {
                let mut c = drop(n);
                c.name = "mf-c1";
                c.fixes.c1_exact_threshold = false;
                c
            }
            "mf-c1-order" => {
                let mut c = drop(n);
                c.name = "mf-c1-order";
                c.fixes.c1_local_before_ref = false;
                c
            }
            "mf-c4" => {
                let mut c = drop(n);
                c.name = "mf-c4";
                c.sends = 0;
                c.fixes.c4_no_restart = false;
                c.visible_puts = false;
                c.timeouts = 1;
                c
            }
            "mf-c4-visible" => {
                let mut c = drop(n);
                c.name = "mf-c4-visible";
                c.sends = 0;
                c.fixes.c4_no_restart = false;
                c.visible_puts = true;
                c.timeouts = 1;
                c
            }
            "c4fix-late-puts" => {
                let mut c = drop(n);
                c.name = "c4fix-late-puts";
                c.sends = 0;
                c.visible_puts = false;
                c.timeouts = 1;
                c
            }
            "hardening" => {
                let mut c = drop(n);
                c.name = "hardening";
                c.fixes = Fixes::HARDENING_36A9C37D;
                c
            }
            _ => return None,
        };
        if n == 3 {
            // keep N=3 tractable: only PE 1 sends, only PE 0 makes a WeakDarc
            c.senders = 0b010;
            c.weak_pes = 0b001;
        }
        Some(c)
    }

    pub const NAMES: &[&str] = &[
        "drop",
        "drop-weak",
        "drop-weak-upg2",
        "drop-sends2",
        "conv-lock",
        "conv-weak",
        "conv-weak-small",
        "conv-lock-drop",
        "conv-full",
        "mf-h1",
        "mf-grwd-drop1",
        "mf-c1",
        "mf-c1-order",
        "mf-c4",
        "mf-c4-visible",
        "c4fix-late-puts",
        "hardening",
    ];
}
