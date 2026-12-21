//! Extraction of one PE's Darc counters and the code that touches them concurrently on that PE:
//! `Clone`/`Drop for Darc`, `from_network_darc`, `WeakDarc::upgrade` (with the DARC-UPG2 guard and credit),
//! `WeakDarc::drop`, `send_finished`, `set_dropping`, and the drop AM (`DroppedWaitAM::exec` and
//! `block_on_outstanding_inner`). Line references to the runtime at 77320f1e are in MAPPING.md.
//!
//! This PE is PE 0 of a 2-PE team. PE 1 is an environment that has already dropped its own handles: it is in
//! Dropping, takes part in the consensus at each barrier instantly (its puts land before the barrier, as the runtime
//! guarantees with `thread_wait` + barrier), and holds `pe1_owed` credits for Darcs it sent to PE 0. PE 1's state is
//! ghost state (`std` atomics), not loom objects.
//!
//! Every runtime access is SeqCst, so are the copies here. The item is a loom `UnsafeCell`, so a read of the item
//! (Darc deref) that is not ordered after the drop AM's free is reported by loom as a data race, and one that is
//! ordered after it fails the `FREED` assertion.

use crate::harness::{ev, progress};
use crate::sc::{AtomicBool, AtomicU64, AtomicUsize};
use loom::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool as GBool, AtomicUsize as GUsize, Ordering::Relaxed as G};

use std::sync::atomic::Ordering::SeqCst;

/// `DarcMode` words used here (`repr(u64)` discriminants in darc.rs).
pub const MODE_DARC: u64 = 0;
pub const MODE_DROPPING: u64 = 11;
pub const MODE_DROPPED: u64 = 12;

const ITEM_LIVE: u64 = 42;
const ITEM_FREED: u64 = 0xdead;

/// Bound on consensus loop iterations; reaching it is reported as a bound, not as a bug.
pub const MAX_CONSENSUS_ITERS: usize = 8;

/// Which fixes are in. All true is the runtime at 77320f1e; turning one off restores the code before that fix.
#[derive(Clone, Copy, Debug)]
pub struct Fixes {
    /// DARC-UPG2 guard: `upgrade` fails once this PE's mode is Dropping or Dropped.
    pub upg2_guard: bool,
    /// DARC-UPG2 credit: a failed upgrade that takes `local_cnt` to 0 calls `send_finished`.
    pub upg2_credit: bool,
    /// C1 threshold: the drop consensus waits for exactly `local_refs` = 0 local Darcs (was 1 for every Darc).
    pub c1_exact_threshold: bool,
    /// C1 order: `from_network_darc` raises `local_cnt` before the remote reference count (was after).
    pub c1_local_first: bool,
}

impl Fixes {
    pub const ALL: Fixes = Fixes {
        upg2_guard: true,
        upg2_credit: true,
        c1_exact_threshold: true,
        c1_local_first: true,
    };
}

/// Ghost state for the properties and PE 1's environment.
#[derive(Default)]
pub struct Ghost {
    /// Darc handles alive on this PE (a handle is counted from its first counter increment to just before its
    /// decrement).
    pub live: GUsize,
    pub am_launches: GUsize,
    /// set when the consensus loop exits: from here on every PE believes no reference is left
    pub consensus_exit: GBool,
    pub header_releases: GUsize,
    pub item_freed: GBool,
    /// user threads (not the drop AM) still running; when 0, a wait that cannot finish is a hang
    pub users_running: GUsize,
    /// credits PE 1 is owed by PE 0 (PE 1's `dist_cnt` for Darcs it sent here); PE 1 frees only at 0
    pub pe1_owed: GUsize,
    /// PE 1's cumulative sends to PE 0 (its `total_dist_cnt`)
    pub pe1_sent_total: GUsize,
    /// PE 1's `mode_ref_cnt_slice[0]`: what PE 0 last put there (PE 0's cumulative receipts from PE 1)
    pub pe1_view_recv: GUsize,
    /// PE 1's cumulative receipts from PE 0 (its `total_ref_cnt_slice[0]`)
    pub pe1_recv_total: GUsize,
    pub upgrades_ok: GUsize,
    pub am: StdMutex<Option<loom::thread::JoinHandle<()>>>,
}

/// One PE's `DarcInner` (the fields this PE's threads touch), for a 2-PE team.
pub struct Inner {
    pub fixes: Fixes,
    pub local_cnt: AtomicUsize,
    pub total_local_cnt: AtomicUsize,
    pub weak_local_cnt: AtomicUsize,
    pub generation: AtomicUsize,
    pub dist_cnt: AtomicUsize,
    pub total_dist_cnt: AtomicUsize,
    pub ref_cnt: [AtomicUsize; 2],
    pub total_ref_cnt: [AtomicUsize; 2],
    pub mode: [AtomicU64; 2],
    pub mode_ref_cnt: [AtomicUsize; 2],
    pub mode_barrier: [AtomicUsize; 2],
    pub valid: AtomicBool,
    pub item: UnsafeCell<u64>,
    pub g: Ghost,
}

pub type InnerRef = Arc<Inner>;

impl Inner {
    /// A Darc created on this PE: one local `Darc`, the strong side's weak reference, mode Darc.
    pub fn new(fixes: Fixes) -> Inner {
        let i = Inner {
            fixes,
            local_cnt: AtomicUsize::new(1),
            total_local_cnt: AtomicUsize::new(1),
            weak_local_cnt: AtomicUsize::new(1),
            generation: AtomicUsize::new(0),
            dist_cnt: AtomicUsize::new(0),
            total_dist_cnt: AtomicUsize::new(0),
            ref_cnt: [AtomicUsize::new(0), AtomicUsize::new(0)],
            total_ref_cnt: [AtomicUsize::new(0), AtomicUsize::new(0)],
            mode: [AtomicU64::new(MODE_DARC), AtomicU64::new(MODE_DROPPING)],
            mode_ref_cnt: [AtomicUsize::new(0), AtomicUsize::new(0)],
            mode_barrier: [AtomicUsize::new(0), AtomicUsize::new(0)],
            valid: AtomicBool::new(true),
            item: UnsafeCell::new(ITEM_LIVE),
            g: Ghost::default(),
        };
        i.g.live.store(1, G);
        i
    }

    /// PE 1 has sent `n` references to this PE that are still in flight (counted in PE 1's `dist_cnt`).
    pub fn pe1_in_flight(&self, n: usize) {
        self.g.pe1_owed.fetch_add(n, G);
        self.g.pe1_sent_total.fetch_add(n, G);
    }

    fn drop_started(&self) -> bool {
        let m = self.mode[0].load(SeqCst);
        m == MODE_DROPPING || m == MODE_DROPPED
    }

    fn set_dropping(&self) -> u64 {
        let mut cur = self.mode[0].load(SeqCst);
        loop {
            if cur == MODE_DROPPED {
                return MODE_DROPPED;
            }
            match self.mode[0].compare_exchange(cur, MODE_DROPPING, SeqCst, SeqCst) {
                Ok(prev) => return prev,
                Err(actual) => cur = actual,
            }
        }
    }

    /// `send_finished`: returns every received reference to its sender (FinishedAm, delivered at once).
    pub fn send_finished(&self, who: &'static str) {
        for pe in 0..2 {
            let cnt = self.ref_cnt[pe].swap(0, SeqCst);
            if cnt > 0 {
                ev(who, "send_finished to pe", pe);
                if pe == 1 {
                    let owed = self.g.pe1_owed.load(G);
                    assert!(owed >= cnt, "credit returned twice to PE 1");
                    self.g.pe1_owed.store(owed - cnt, G);
                } else {
                    // FinishedAm::exec on this PE
                    self.dist_cnt.fetch_sub(cnt, SeqCst);
                }
            }
        }
    }

    fn inc_pe_ref_count(&self, pe: usize, amt: usize) -> usize {
        self.total_ref_cnt[pe].fetch_add(amt, SeqCst);
        self.ref_cnt[pe].fetch_add(amt, SeqCst)
    }

    fn any_ref_cnt(&self) -> bool {
        (0..2).any(|pe| self.ref_cnt[pe].load(SeqCst) > 0)
    }
}

/// A `Darc` handle on this PE.
pub struct Darc {
    pub inner: InnerRef,
    who: &'static str,
}

/// A `WeakDarc` handle on this PE.
pub struct WeakDarc {
    pub inner: InnerRef,
    generation: usize,
}

impl Darc {
    /// The Darc made by `Inner::new`.
    pub fn first(inner: &InnerRef, who: &'static str) -> Darc {
        Darc {
            inner: inner.clone(),
            who,
        }
    }

    pub fn deref(&self) {
        ev(self.who, "deref item", 0);
        // SAFETY: loom checks the access; the assertion catches a read ordered after the free.
        self.inner.item.with(|p| {
            assert_ne!(
                unsafe { *p },
                ITEM_FREED,
                "use after free: Darc deref after the item was freed"
            )
        });
    }

    pub fn clone_darc(&self, who: &'static str) -> Darc {
        let inner = &self.inner;
        inner.g.live.fetch_add(1, G);
        inner.local_cnt.fetch_add(1, SeqCst);
        inner.total_local_cnt.fetch_add(1, SeqCst);
        Darc {
            inner: inner.clone(),
            who,
        }
    }

    /// `Darc::from_network_darc`: a handle PE 1 sent arrives in an AM on this PE.
    pub fn from_network_darc(inner: &InnerRef, who: &'static str) -> Darc {
        assert!(
            !inner.g.consensus_exit.load(G),
            "a reference arrived after the drop consensus ended"
        );
        inner.g.live.fetch_add(1, G);
        ev(who, "from_network_darc", 0);
        if inner.fixes.c1_local_first {
            inner.local_cnt.fetch_add(1, SeqCst);
            inner.total_local_cnt.fetch_add(1, SeqCst);
            inner.inc_pe_ref_count(1, 1);
        } else {
            inner.inc_pe_ref_count(1, 1);
            ev(who, "ref_cnt[1] raised (old order)", 1);
            inner.local_cnt.fetch_add(1, SeqCst);
            inner.total_local_cnt.fetch_add(1, SeqCst);
        }
        ev(who, "from_network_darc done", 0);
        Darc {
            inner: inner.clone(),
            who,
        }
    }

    /// Sends this Darc to PE 1 in an AM (`DarcSerde::ser` -> `serialize_update_cnts`). PE 1 receives it, drops it and
    /// returns the credit. A send after the consensus ended reaches a PE that may have freed its copy.
    pub fn send_to_pe1(&self) {
        let inner = &self.inner;
        assert!(
            !inner.g.consensus_exit.load(G),
            "use after free on PE 1: a Darc was sent after the drop consensus ended"
        );
        ev(self.who, "send to pe1", 0);
        inner.dist_cnt.fetch_add(1, SeqCst);
        inner.total_dist_cnt.fetch_add(1, SeqCst);
        // PE 1 receives it (its cumulative receipts change), drops it and its FinishedAm comes back
        inner.g.pe1_recv_total.fetch_add(1, G);
        inner.dist_cnt.fetch_sub(1, SeqCst);
    }

    pub fn downgrade(&self) -> WeakDarc {
        let inner = &self.inner;
        let generation = inner.generation.load(SeqCst);
        inner.weak_local_cnt.fetch_add(1, SeqCst);
        WeakDarc {
            inner: inner.clone(),
            generation,
        }
    }

    /// `Drop for Darc`.
    pub fn drop_darc(self) {
        let inner = &self.inner;
        let who = self.who;
        ev(who, "drop Darc", 0);
        inner.g.live.fetch_sub(1, G);
        let cnt = inner.local_cnt.fetch_sub(1, SeqCst);
        if cnt == 0 {
            panic!("darc dropped too many times");
        }
        if cnt == 1 {
            if inner.any_ref_cnt() {
                inner.send_finished(who);
            }
        }
        if inner.local_cnt.load(SeqCst) == 0 {
            let cur = inner.set_dropping();
            ev(who, "set_dropping, previous mode", cur as usize);
            if !(cur == MODE_DROPPING || cur == MODE_DROPPED) {
                launch_drop(inner);
            }
        }
    }
}

impl WeakDarc {
    /// `WeakDarc::upgrade`, with the DARC-UPG2 guard and credit as switches.
    pub fn upgrade(&self, who: &'static str) -> Option<Darc> {
        let inner = &*self.inner;
        let guard = inner.fixes.upg2_guard;
        if self.generation & 1 == 1
            || inner.generation.load(SeqCst) != self.generation
            || (guard && inner.drop_started())
        {
            ev(who, "upgrade fails (fast path)", 0);
            return None;
        }
        inner.local_cnt.fetch_add(1, SeqCst);
        inner.total_local_cnt.fetch_add(1, SeqCst);
        if inner.valid.load(SeqCst)
            && inner.generation.load(SeqCst) == self.generation
            && !(guard && inner.drop_started())
        {
            ev(who, "upgrade ok", 0);
            assert!(
                !inner.g.consensus_exit.load(G),
                "upgrade made a Darc after the drop consensus ended (DARC-UPG2)"
            );
            inner.g.live.fetch_add(1, G);
            inner.g.upgrades_ok.fetch_add(1, G);
            Some(Darc {
                inner: self.inner.clone(),
                who,
            })
        } else {
            let cnt = inner.local_cnt.fetch_sub(1, SeqCst);
            if cnt == 0 {
                panic!("darc dropped too many times");
            }
            ev(who, "upgrade fails, local_cnt was", cnt);
            if inner.fixes.upg2_credit && cnt == 1 && inner.any_ref_cnt() {
                inner.send_finished(who);
            }
            None
        }
    }

    /// `Drop for WeakDarc`.
    pub fn drop_weak(self, who: &'static str) {
        if self.inner.weak_local_cnt.fetch_sub(1, SeqCst) == 1 {
            ev(who, "release header (weak)", 0);
            let n = self.inner.g.header_releases.fetch_add(1, G);
            assert_eq!(n, 0, "header released twice");
        }
    }
}

/// `launch_drop!`: puts Dropping to the other PEs (PE 1 is already Dropping) and spawns `DroppedWaitAM`.
fn launch_drop(inner: &InnerRef) {
    let n = inner.g.am_launches.fetch_add(1, G);
    assert_eq!(n, 0, "drop AM launched twice");
    ev("user", "launch drop AM", 0);
    let i2 = inner.clone();
    let h = loom::thread::spawn(move || dropped_wait_am(&i2));
    *inner.g.am.lock().unwrap() = Some(h);
}

/// A runtime wait loop (`while !done { body; yield_now().await }`). With every user thread finished, only this loop
/// can change anything; if it still cannot finish after a few rounds it never will: a hang.
fn spin_wait(
    inner: &Inner,
    what: &'static str,
    mut done: impl FnMut() -> bool,
    mut body: impl FnMut(),
) {
    let mut idle = 0;
    loop {
        if done() {
            return;
        }
        body();
        if inner.g.users_running.load(G) == 0 {
            idle += 1;
            if idle > 3 {
                panic!("hang: {what} can never finish");
            }
        }
        loom::thread::yield_now();
    }
}

/// A team barrier. PE 1 (the environment) arrives at once, so it does not wait; this PE's other threads can run at
/// any point anyway (loom may preempt the AM at every access). It is not a `yield_now`: loom deprioritises a
/// yielding thread until the others have moved, which would keep the AM from running several barriers ahead of a
/// user thread without spending preemptions.
fn barrier() {}

fn wait_on_state(inner: &Inner, state: u64, local_refs: usize) {
    ev("am", "wait_on_state", state as usize);
    for pe in 0..2 {
        spin_wait(
            inner,
            "wait_on_state",
            || inner.mode[pe].load(SeqCst) == state,
            || {
                ev("am", "mode word differs, pe", pe);
                if inner.local_cnt.load(SeqCst) == local_refs {
                    inner.send_finished("am");
                }
            },
        );
    }
}

/// `DarcInner::block_on_outstanding_inner` for the drop (`state` Dropped) on a 2-PE team, PE 1 as environment.
fn block_on_outstanding(inner: &Inner, state: u64, local_refs: usize) {
    let orig_state = inner.mode[0].load(SeqCst);
    // await_all: no lock/unlock AMs in these scenarios
    spin_wait(
        inner,
        "threshold wait",
        || inner.local_cnt.load(SeqCst) <= local_refs,
        || {},
    );
    inner.send_finished("am");
    wait_on_state(inner, orig_state, local_refs);
    barrier();
    let mut outstanding_refs = true;
    let mut prev_ref_cnts = [0usize; 2];
    let mut barrier_id = 1usize;
    // PE 1's own loop state: what it last put of its receipts from PE 0
    let mut pe1_prev_put = 0usize;
    let mut iters = 0;
    while outstanding_refs {
        let round_start = progress();
        iters += 1;
        if iters > MAX_CONSENSUS_ITERS {
            panic!("bound: consensus loop exceeded {MAX_CONSENSUS_ITERS} iterations");
        }
        ev("am", "consensus iteration", iters);
        outstanding_refs = false;
        for pe in 0..2 {
            inner.mode_barrier[pe].store(0, SeqCst);
        }
        let old_barrier_id = barrier_id;
        spin_wait(
            inner,
            "threshold wait (loop)",
            || inner.local_cnt.load(SeqCst) <= local_refs,
            || {},
        );
        ev("am", "threshold passed", 0);
        inner.send_finished("am");
        barrier(); // B1
        let old_ref_cnts = [
            inner.total_ref_cnt[0].load(SeqCst),
            inner.total_ref_cnt[1].load(SeqCst),
        ];
        let old_local_cnt = inner.total_local_cnt.load(SeqCst);
        let old_dist_cnt = inner.total_dist_cnt.load(SeqCst);
        ev("am", "snapshot total_local_cnt", old_local_cnt);
        ev("am", "snapshot total_ref_cnt[1]", old_ref_cnts[1]);
        // PE 1 takes its snapshot at the same barrier
        let pe1_old_sent = inner.g.pe1_sent_total.load(G);
        let pe1_old_recv = inner.g.pe1_recv_total.load(G);
        for pe in 0..2 {
            if prev_ref_cnts[pe] != old_ref_cnts[pe] {
                if pe == 0 {
                    inner.mode_ref_cnt[0].store(old_ref_cnts[0], SeqCst);
                } else {
                    inner.g.pe1_view_recv.store(old_ref_cnts[1], G);
                }
                outstanding_refs = true;
                barrier_id = 0;
            }
        }
        // PE 1 puts its receipts from PE 0 only if they changed
        let pe1_put_changed = pe1_prev_put != pe1_old_recv;
        if pe1_put_changed {
            inner.mode_ref_cnt[1].store(pe1_old_recv, SeqCst);
        }
        pe1_prev_put = pe1_old_recv;
        barrier(); // B2
        outstanding_refs |= old_local_cnt != inner.total_local_cnt.load(SeqCst);
        outstanding_refs |= old_dist_cnt != inner.total_dist_cnt.load(SeqCst);
        let mut barrier_sum = 0;
        for (pe, old) in old_ref_cnts.iter().enumerate() {
            outstanding_refs |= *old != inner.total_ref_cnt[pe].load(SeqCst);
            barrier_sum += inner.mode_ref_cnt[pe].load(SeqCst);
        }
        outstanding_refs |= barrier_sum != old_dist_cnt;
        if outstanding_refs {
            barrier_id = 0;
        }
        // PE 1's check: a receipt inside its snapshot-to-check window, or its barrier sum (PE 0's report of what it
        // received from PE 1, plus PE 1's own slot, 0) differing from what PE 1 sent (PE 1 holds no Darc)
        let pe1_out = pe1_put_changed
            || inner.g.pe1_recv_total.load(G) != pe1_old_recv
            || inner.g.pe1_view_recv.load(G) != pe1_old_sent;
        ev("am", "pe0 outstanding", outstanding_refs as usize);
        ev("am", "pe1 outstanding", pe1_out as usize);
        barrier(); // B3, then every PE puts its barrier_id to every PE
        inner.mode_barrier[0].store(barrier_id, SeqCst);
        inner.mode_barrier[1].store(if pe1_out { 0 } else { old_barrier_id }, SeqCst);
        barrier(); // B4
        for pe in 0..2 {
            outstanding_refs |= inner.mode_barrier[pe].load(SeqCst) == 0;
        }
        barrier_id = old_barrier_id + 1;
        prev_ref_cnts = old_ref_cnts;
        barrier(); // B5
        if outstanding_refs && progress() == round_start {
            // Weak fairness: a round in which no user thread moved changes nothing, so the next one may start only
            // after some user thread has moved (or none is left). In the runtime the next barriers wait for the
            // other PE, and the AM's task yields meanwhile. Without this, loom explores schedules in which the
            // AM repeats identical rounds while a thread with a message in flight is never scheduled.
            spin_wait(
                inner,
                "consensus round (fairness)",
                || progress() != round_start || inner.g.users_running.load(G) == 0,
                || {},
            );
        }
    }
    ev("am", "consensus exit", 0);
    inner.g.consensus_exit.store(true, G);
    // Property: the consensus may end only when no reference is left on this PE except the `local_refs` ones the
    // caller holds (none for an ordinary Darc), and none in flight from PE 1.
    let live = inner.g.live.load(G);
    assert_eq!(
        live, 0,
        "drop consensus ended with {live} live Darc(s) on this PE (C1)"
    );
    // broadcast_state(Dropped): own slot atomically; PE 1 puts its Dropped too
    inner.mode[0].store(state, SeqCst);
    inner.mode[1].store(state, SeqCst);
    barrier();
    wait_on_state(inner, state, local_refs);
}

/// `DroppedWaitAM::exec` for an ordinary (not team) Darc.
fn dropped_wait_am(inner: &Inner) {
    ev("am", "start", 0);
    let extra_cnt = 0;
    let local_refs = if inner.fixes.c1_exact_threshold { 0 } else { 1 };
    block_on_outstanding(inner, MODE_DROPPED, local_refs);
    for pe in 0..2 {
        spin_wait(
            inner,
            "wait for Dropped",
            || inner.mode[pe].load(SeqCst) == MODE_DROPPED,
            || {
                if inner.local_cnt.load(SeqCst) == 0 {
                    inner.send_finished("am");
                }
            },
        );
    }
    inner.valid.store(false, SeqCst);
    ev("am", "valid = false", 0);
    spin_wait(
        inner,
        "final count wait",
        || inner.dist_cnt.load(SeqCst) == 0 && inner.local_cnt.load(SeqCst) == extra_cnt,
        || {
            if inner.local_cnt.load(SeqCst) == extra_cnt {
                inner.send_finished("am");
            }
        },
    );
    ev("am", "free item", 0);
    inner.item.with_mut(|p| unsafe { *p = ITEM_FREED });
    inner.g.item_freed.store(true, G);
    if inner.weak_local_cnt.fetch_sub(1, SeqCst) == 1 {
        ev("am", "release header (am)", 0);
        let n = inner.g.header_releases.fetch_add(1, G);
        assert_eq!(n, 0, "header released twice");
    }
}

/// Starts a user thread (counted in `users_running` until it returns).
pub fn user<F: FnOnce() + 'static>(inner: &InnerRef, f: F) -> loom::thread::JoinHandle<()> {
    inner.g.users_running.fetch_add(1, G);
    let i2 = inner.clone();
    loom::thread::spawn(move || {
        f();
        i2.g.users_running.fetch_sub(1, G);
    })
}

/// Runs `main_work` on the model's main thread as a user thread, joins `others`, then the drop AM, and checks the
/// end state: the AM ran once and finished, the item and header were freed once, PE 1 got every credit back.
pub fn finish(
    inner: &InnerRef,
    main_work: impl FnOnce(),
    others: Vec<loom::thread::JoinHandle<()>>,
) {
    inner.g.users_running.fetch_add(1, G);
    main_work();
    inner.g.users_running.fetch_sub(1, G);
    for h in others {
        h.join().unwrap();
    }
    let am = inner.g.am.lock().unwrap().take();
    let am = am.expect("the drop AM was never launched (the last local Darc's drop missed it)");
    am.join().unwrap();
    assert!(inner.g.item_freed.load(G), "item not freed");
    assert_eq!(inner.g.header_releases.load(G), 1, "header not released");
    let owed = inner.g.pe1_owed.load(G);
    assert_eq!(
        owed, 0,
        "hang on PE 1: PE 0 freed with {owed} credit(s) unreturned, PE 1's drop waits for dist_cnt == 0 forever"
    );
}
