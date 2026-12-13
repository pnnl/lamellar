//! Ordering and misuse detection for a memory region's put/get ("Manual") collectives (H-14).
//!
//! - [`CollTicketGate`] serves the region's collectives on this PE in ticket order.
//! - [`CollTicket`] is one collective's place in that order, drawn when its handle is created.
//! - [`desc`] is the word each running collective publishes in slot 1 of the region's sync allocation (slot 0 is the
//!   window index, slots `2..` the per-partner flags, the last word a receive slot). Each PE also puts its word into
//!   its ring successor's receive slot and compares the one its predecessor put into its own with its word
//!   (`algorithm.rs`, `CollCheck`), so PEs that run different collectives against each other
//!   panic with both descriptions instead of returning wrong values or hanging. A PE that finds a mismatch, or that
//!   drops a collective part-way through, overwrites slot 1 on every PE with a *poison* word; peers that are inside a
//!   collective on the region see it in their wait loops and barriers, and later collectives see it when they start.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::lamellae::{CommAlloc, CommAllocRdma, collective::ReduceOp};

/// The slot-1 word of a region's sync allocation: `0` (no collective running), a collective's descriptor, or a poison
/// word. Layout, from the top bit down: the poison flag, 7 bits of operation code (never 0), the ticket (low bits) in
/// the upper half below the code, and the length (low bits) in the lower half; a poison word holds the reason (2 bits)
/// and the reporting PE in the lower half instead of the length. Ticket and length are compared modulo their field
/// widths (on 64-bit targets 2^24 and 2^32), which a mispairing does not wrap around in practice.
pub(crate) mod desc {
    use super::ReduceOp;

    const BITS: u32 = usize::BITS;
    /// No collective is running on the region on this PE.
    pub(crate) const IDLE: usize = 0;
    pub(crate) const POISON: usize = 1 << (BITS - 1);
    const OP_SHIFT: u32 = BITS - 8;
    const HALF: u32 = BITS / 2;
    const TICKET_MASK: usize = (1 << (OP_SHIFT - HALF)) - 1;
    const LOW_MASK: usize = (1 << HALF) - 1;
    const PE_MASK: usize = (1 << (HALF - 2)) - 1;

    /// Why a PE poisoned a region.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Reason {
        /// it found a collective mismatch
        Mismatch = 0,
        /// a collective was dropped or panicked part-way through on it
        Dropped = 1,
    }

    /// Which put/get algorithm a collective runs, and with which reduction: the operation code of [`describe`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct CollOp(u8);

    fn reduce_code(op: &ReduceOp) -> u8 {
        match op {
            ReduceOp::Min => 0,
            ReduceOp::Max => 1,
            ReduceOp::Sum => 2,
            ReduceOp::Prod => 3,
            ReduceOp::BitOr => 4,
            ReduceOp::BitXor => 5,
            ReduceOp::BitAnd => 6,
        }
    }

    impl CollOp {
        const NONE: u8 = 7;
        pub(crate) const SCATTER: Self = Self(1 << 3 | Self::NONE);
        pub(crate) const GATHER: Self = Self(2 << 3 | Self::NONE);
        pub(crate) const ALL_TO_ALL: Self = Self(3 << 3 | Self::NONE);
        pub(crate) const BROADCAST: Self = Self(4 << 3 | Self::NONE);
        pub(crate) const ALL_GATHER: Self = Self(5 << 3 | Self::NONE);
        pub(crate) fn all_reduce(op: &ReduceOp) -> Self {
            Self(6 << 3 | reduce_code(op))
        }
        pub(crate) fn reduce(op: &ReduceOp) -> Self {
            Self(7 << 3 | reduce_code(op))
        }
        pub(crate) fn reduce_scatter(op: &ReduceOp) -> Self {
            Self(8 << 3 | reduce_code(op))
        }

        fn name(code: usize) -> String {
            let kind = match code >> 3 {
                1 => "scatter",
                2 => "gather",
                3 => "all-to-all",
                4 => "broadcast",
                5 => "all-gather",
                6 => "all-reduce",
                7 => "reduce",
                8 => "reduce-scatter",
                _ => return format!("unknown collective (code {code})"),
            };
            let op = ["min", "max", "sum", "prod", "bit_or", "bit_xor", "bit_and"].get(code & 7);
            match op {
                Some(op) => format!("{kind}({op})"),
                None => kind.to_string(),
            }
        }
    }

    /// The descriptor of collective `op` over `len` elements with ticket `ticket`.
    pub(crate) fn describe(op: CollOp, len: usize, ticket: usize) -> usize {
        ((op.0 as usize) << OP_SHIFT) | ((ticket & TICKET_MASK) << HALF) | (len & LOW_MASK)
    }

    /// The poison word PE `pe` writes when it gives up on the collective described by `desc` (or on no collective, when
    /// `desc` is [`IDLE`]).
    pub(crate) fn poison(desc: usize, reason: Reason, pe: usize) -> usize {
        POISON | (desc & !LOW_MASK) | ((reason as usize) << (HALF - 2)) | (pe & PE_MASK)
    }

    pub(crate) fn is_poison(word: usize) -> bool {
        word & POISON != 0
    }

    /// `word` in words, for the error messages.
    pub(crate) fn explain(word: usize) -> String {
        let code = (word & !POISON) >> OP_SHIFT;
        let ticket = (word >> HALF) & TICKET_MASK;
        if is_poison(word) {
            let pe = word & PE_MASK;
            let what = if code == 0 {
                String::new()
            } else {
                format!(" while running {} (ticket {ticket})", CollOp::name(code))
            };
            if (word >> (HALF - 2)) & 3 == Reason::Dropped as usize {
                format!(
                    "PE {pe} dropped (or panicked in) a collective on it part-way through{what}"
                )
            } else {
                format!("PE {pe} found a collective mismatch on it{what}")
            }
        } else if word == IDLE {
            "no collective on it".to_string()
        } else {
            format!(
                "{} of {} elements (ticket {ticket})",
                CollOp::name(code),
                word & LOW_MASK
            )
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn descriptors_round_trip_and_differ() {
            let a = describe(CollOp::all_reduce(&ReduceOp::Sum), 8, 0);
            let b = describe(CollOp::all_reduce(&ReduceOp::Sum), 8, 1);
            let c = describe(CollOp::GATHER, 8, 0);
            let d = describe(CollOp::all_reduce(&ReduceOp::Sum), 4, 0);
            assert!(a != b && a != c && a != d && b != c);
            assert!(a != IDLE && !is_poison(a));
            assert_eq!(explain(a), "all-reduce(sum) of 8 elements (ticket 0)");
            assert_eq!(explain(c), "gather of 8 elements (ticket 0)");
            let p = poison(b, Reason::Mismatch, 3);
            assert!(is_poison(p));
            assert_eq!(
                explain(p),
                "PE 3 found a collective mismatch on it while running all-reduce(sum) (ticket 1)"
            );
            let q = poison(c, Reason::Dropped, 0);
            assert_eq!(
                explain(q),
                "PE 0 dropped (or panicked in) a collective on it part-way through while running gather (ticket 0)"
            );
        }
    }
}

/// Serves a memregion's manual collectives in ticket order. A waiter parks its task until its
/// ticket comes up instead of yield-spinning, so many queued collectives don't flood the
/// scheduler with requeues.
///
/// Tickets are drawn in call order when a collective handle is created (see [`CollTicket`]); a ticket whose handle
/// is dropped before its turn is *skipped*, so it does not wedge the collectives queued behind it (H-14). A collective
/// dropped (or panicking) part-way through *poisons* the gate: every later collective on the region panics on this PE.
#[derive(Debug, Default)]
pub(crate) struct CollTicketGate {
    // written only under `state`'s lock; read without it on the fast path of `wait`
    now_serving: AtomicUsize,
    // 0, or the poison word (see `desc`) of the collective that left this region unusable on this PE
    poisoned: AtomicUsize,
    // this PE's world rank, for the poison word sent to the peers
    my_pe: usize,
    state: parking_lot::Mutex<GateState>,
}

#[derive(Debug, Default)]
struct GateState {
    waiters: std::collections::HashMap<usize, std::task::Waker>,
    // tickets dropped before their turn; `advance` passes over them
    skipped: std::collections::HashSet<usize>,
}

impl CollTicketGate {
    /// The gate of a region on world PE `my_pe`.
    pub(crate) fn new(my_pe: usize) -> Self {
        Self {
            my_pe,
            ..Self::default()
        }
    }

    /// Resolves once `ticket` is being served; panics if the gate is poisoned.
    fn wait(&self, ticket: usize) -> impl std::future::Future<Output = ()> + '_ {
        std::future::poll_fn(move |cx| {
            self.check_poisoned(ticket);
            if self.now_serving.load(Ordering::Acquire) == ticket {
                return std::task::Poll::Ready(());
            }
            let mut state = self.state.lock();
            // recheck under the lock: `advance` moves the counter only while holding it, and `poison` wakes the
            // waiters while holding it
            self.check_poisoned(ticket);
            if self.now_serving.load(Ordering::Acquire) == ticket {
                state.waiters.remove(&ticket);
                return std::task::Poll::Ready(());
            }
            state.waiters.insert(ticket, cx.waker().clone());
            std::task::Poll::Pending
        })
    }

    fn check_poisoned(&self, ticket: usize) {
        let word = self.poisoned.load(Ordering::Acquire);
        if word != 0 {
            panic!(
                "[LAMELLAR ERROR] collective (ticket {ticket}) cannot run on this PE: an earlier put/get-based collective \
                 on this array or memory region was dropped or panicked part-way through ({}), so the region's \
                 collective sync buffer is no longer consistent across PEs. Poll (spawn/block/await) collective \
                 handles to completion on every PE, or drop them unpolled on every PE (H-14).",
                desc::explain(word)
            );
        }
    }

    /// Marks the gate unusable (first word wins) and wakes every waiter, so they panic instead of waiting forever.
    fn poison(&self, word: usize) {
        let _ = self
            .poisoned
            .compare_exchange(0, word, Ordering::AcqRel, Ordering::Acquire);
        let waiters: Vec<_> = self.state.lock().waiters.drain().map(|(_, w)| w).collect();
        waiters.into_iter().for_each(|w| w.wake());
    }

    /// Finishes the ticket being served and wakes the holder of the next live one.
    fn release(&self) {
        let waker = self.advance(&mut self.state.lock());
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// Gives up `ticket` without running it: released now if it is being served, else passed over when its turn
    /// comes.
    fn skip(&self, ticket: usize) {
        let mut state = self.state.lock();
        let waker = if self.now_serving.load(Ordering::Acquire) == ticket {
            self.advance(&mut state)
        } else {
            state.waiters.remove(&ticket);
            state.skipped.insert(ticket);
            None
        };
        drop(state);
        if let Some(w) = waker {
            w.wake();
        }
    }

    // Moves `now_serving` past the current ticket and any skipped ones; returns the waker of the ticket now served.
    fn advance(&self, state: &mut GateState) -> Option<std::task::Waker> {
        let mut next = self.now_serving.load(Ordering::Acquire) + 1;
        while state.skipped.remove(&next) {
            next += 1;
        }
        self.now_serving.store(next, Ordering::Release);
        state.waiters.remove(&next)
    }
}

/// One manual collective's place in its memory region's [`CollTicketGate`], drawn when the collective's handle is
/// created and owned by the collective's future, so dropping the handle drops it.
///
/// On drop:
/// - never served (the handle was dropped, or the task torn down, before its turn): the ticket is skipped, so later
///   collectives on this region are not wedged;
/// - served and finished ([`CollTicket::release`]): nothing to do;
/// - served but not finished (dropped or panicked mid-operation): the other PEs are still in the protocol and keep
///   writing this PE's sync allocation, so the region cannot be reused. The gate is poisoned (every later manual
///   collective on this region panics on this PE) and, when the ticket was dropped rather than unwound by a panic, a
///   poison word is written to slot 1 of every PE's sync allocation so the peers fail too instead of hanging.
#[derive(Debug)]
pub(crate) struct CollTicket {
    gate: Arc<CollTicketGate>,
    ticket: usize,
    state: CollTicketState,
    // set by `start`: the sync allocation this collective runs on and the descriptor it published there
    published: Option<(Arc<CommAlloc>, usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CollTicketState {
    Waiting,
    Served,
    Released,
}

impl CollTicket {
    pub(crate) fn take(counter: &AtomicUsize, gate: Arc<CollTicketGate>) -> Self {
        Self {
            ticket: counter.fetch_add(1, Ordering::SeqCst),
            gate,
            state: CollTicketState::Waiting,
            published: None,
        }
    }

    /// This ticket's number (for logs).
    pub(crate) fn number(&self) -> usize {
        self.ticket
    }

    /// Waits for this ticket's turn. Panics if the gate is poisoned.
    pub(crate) async fn wait(&mut self) {
        debug_assert_eq!(self.state, CollTicketState::Waiting);
        self.gate.wait(self.ticket).await;
        self.state = CollTicketState::Served;
    }

    /// Waits for this ticket's turn, then publishes this collective's descriptor (`op` over `len` elements) in slot 1
    /// of `sync_alloc` on this PE for the peers' mismatch check. Panics if the gate is poisoned or a peer has
    /// poisoned the region.
    pub(crate) async fn start(
        &mut self,
        sync_alloc: &Arc<CommAlloc>,
        op: desc::CollOp,
        len: usize,
    ) {
        self.wait().await;
        let word = desc::describe(op, len, self.ticket);
        let comm_slice = sync_alloc.as_comm_slice::<AtomicUsize>();
        let slot = &comm_slice.as_slice()[1];
        // a CAS, not a store: a peer's poison word may land at any time and must not be overwritten
        let mut cur = slot.load(Ordering::SeqCst);
        loop {
            if desc::is_poison(cur) {
                panic!(
                    "[LAMELLAR ERROR] collective {} cannot run: {} (H-14). Every PE must issue the same collectives on \
                     an array or memory region in the same order, and poll each collective handle to completion on \
                     every PE or drop it unpolled on every PE.",
                    desc::explain(word),
                    desc::explain(cur)
                );
            }
            match slot.compare_exchange(cur, word, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(now) => cur = now,
            }
        }
        self.published = Some((sync_alloc.clone(), word));
    }

    /// Ends this ticket's turn after the collective finished, and lets the next one run.
    pub(crate) fn release(&mut self) {
        debug_assert_eq!(self.state, CollTicketState::Served);
        if let Some((sync_alloc, word)) = &self.published {
            // every PE has passed the collective's last barrier, so no peer reads this descriptor any more
            let comm_slice = sync_alloc.as_comm_slice::<AtomicUsize>();
            let slot = &comm_slice.as_slice()[1];
            if let Err(now) =
                slot.compare_exchange(*word, desc::IDLE, Ordering::SeqCst, Ordering::SeqCst)
            {
                panic!(
                    "[LAMELLAR ERROR] collective {} finished, but {} (H-14); its result cannot be trusted.",
                    desc::explain(*word),
                    desc::explain(now)
                );
            }
        }
        self.state = CollTicketState::Released;
        self.gate.release();
    }
}

impl Drop for CollTicket {
    fn drop(&mut self) {
        match self.state {
            CollTicketState::Waiting => self.gate.skip(self.ticket),
            CollTicketState::Released => {}
            CollTicketState::Served => {
                let panicking = std::thread::panicking();
                let why = if panicking { "panicked" } else { "was dropped" };
                let mine = self.published.as_ref().map_or(desc::IDLE, |(_, w)| *w);
                let word = desc::poison(mine, desc::Reason::Dropped, self.gate.my_pe);
                self.gate.poison(word);
                tracing::error!(
                    target: "collective::ticket",
                    ticket = self.ticket,
                    "manual collective {why} part-way through; its memory region's collectives are now poisoned on this PE"
                );
                eprintln!(
                    "[LAMELLAR ERROR] a collective operation {why} part-way through (ticket {}). The other PEs may still \
                     be writing this memory region's collective sync buffer, so it is not reused: every later \
                     put/get-based collective on this array or memory region panics on this PE, and the other PEs' \
                     collectives on it panic as well. Poll (spawn/block/await) collective handles to completion on \
                     every PE (H-14).",
                    self.ticket
                );
                // Tell the peers. Not while unwinding: the panic hook has already shut the runtime down (and a panic
                // raised by the mismatch check has notified the peers itself).
                if !panicking && let Some((sync_alloc, _)) = &self.published {
                    // SAFETY: slot 1 (a `usize`) of every PE's sync allocation: `team size + 3` `AtomicUsize`s per PE,
                    // `usize`-aligned, so in range and aligned. Peers read and compare-exchange that slot only with
                    // atomic operations (the flag protocol), and the value is sent by value.
                    unsafe { sync_alloc.put_all_unmanaged(word, 1) };
                }
            }
        }
    }
}

#[cfg(test)]
mod coll_ticket_tests {
    use super::{CollTicket, CollTicketGate};
    use futures_util::FutureExt;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    fn gate() -> (AtomicUsize, Arc<CollTicketGate>) {
        (AtomicUsize::new(0), Arc::new(CollTicketGate::default()))
    }

    // true when `t`'s turn has come (its wait resolves at once)
    fn served_now(t: &mut CollTicket) -> bool {
        t.wait().now_or_never().is_some()
    }

    #[test]
    fn dropped_unpolled_ticket_does_not_wedge_the_next() {
        let (ctr, g) = gate();
        let first = CollTicket::take(&ctr, g.clone());
        let mut second = CollTicket::take(&ctr, g.clone());
        drop(first); // H-14: a collective handle dropped before its first poll
        assert!(served_now(&mut second));
        second.release();
    }

    #[test]
    fn ticket_dropped_while_queued_is_skipped_when_its_turn_comes() {
        let (ctr, g) = gate();
        let mut first = CollTicket::take(&ctr, g.clone());
        let second = CollTicket::take(&ctr, g.clone());
        let mut third = CollTicket::take(&ctr, g.clone());
        assert!(served_now(&mut first));
        assert!(!served_now_peek(&g, 2));
        drop(second); // queued behind `first`
        first.release();
        assert!(served_now(&mut third));
        third.release();
        assert_eq!(g.now_serving.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn ticket_dropped_mid_operation_poisons_the_gate() {
        let (ctr, g) = gate();
        let mut first = CollTicket::take(&ctr, g.clone());
        let mut second = CollTicket::take(&ctr, g.clone());
        assert!(served_now(&mut first));
        drop(first); // served, never released: remote PEs may still be writing the sync buffer
        // H-14: the next collective panics instead of waiting forever
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| served_now(&mut second)));
        let msg = r.expect_err("a poisoned gate must panic");
        let msg = msg.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(msg.contains("cannot run on this PE"), "{msg}");
        // `second` is still waiting, so dropping it skips it rather than poisoning again
    }

    #[test]
    fn poisoning_wakes_parked_waiters() {
        let (ctr, g) = gate();
        let mut first = CollTicket::take(&ctr, g.clone());
        let mut second = CollTicket::take(&ctr, g.clone());
        assert!(served_now(&mut first));
        assert!(!served_now(&mut second)); // parked
        assert_eq!(g.state.lock().waiters.len(), 1);
        drop(first);
        assert!(g.state.lock().waiters.is_empty());
        assert_ne!(g.poisoned.load(Ordering::SeqCst), 0);
    }

    fn served_now_peek(g: &CollTicketGate, ticket: usize) -> bool {
        g.now_serving.load(std::sync::atomic::Ordering::SeqCst) == ticket
    }
}
