//! SeqCst atomics for loom.
//!
//! loom 0.7 treats a `SeqCst` load, store or read-modify-write as `AcqRel` (README, "Unsupported features"), so it
//! would report executions that cannot happen with the runtime's `SeqCst` accesses. That matters here: the
//! DARC-UPG2 guard, the H-1 generation check and the C3 `release_unclaimed` argument are store-then-load-of-the-other-
//! location (Dekker) patterns that are correct only under `SeqCst`. loom does model `fence(SeqCst)`, so each access
//! below is the loom access with `SeqCst` and a `SeqCst` fence before and after it. When every access of a program
//! is of this form there is an SC fence between any two of a thread's accesses, so the executions loom explores are
//! exactly the sequentially consistent ones, which is what an all-`SeqCst` program (as the extracted code is) has.
//!
//! A second loom problem, found with the litmus tests in `tests/litmus.rs`: a read-modify-write (CAS or swap) on one
//! thread racing a plain `store` on another can read the value from before the store while being ordered after it
//! (the storing thread then reads the RMW's value back, so the RMW was not atomic). Seen with loom 0.7.3 and 0.7.2,
//! with and without the fences. RMW against RMW is handled correctly. So `store` below is a `swap` whose result is
//! dropped: under SeqCst a swap that discards its result is a store, and it puts the write into loom's RMW
//! handling. The runtime's `set_dropping` CAS races the drop AM's plain store of Dropped (`broadcast_state`), which
//! is exactly this pattern: without the workaround loom reports a hang that cannot happen.
//!
//! The wrappers take the same arguments as `std`'s atomics so the extracted code reads like the runtime's; they
//! accept only `SeqCst`, the only ordering the extracted code uses.

use loom::sync::atomic::{self as la, Ordering, fence};

/// With the `loom-acqrel` feature the fences are left out, so loom's own (AcqRel) treatment of SeqCst applies; used
/// only to show which reports are artefacts of that treatment.
const FENCES: bool = !cfg!(feature = "loom-acqrel");

#[inline]
fn sc(o: Ordering) {
    assert_eq!(o, Ordering::SeqCst, "the extracted code uses SeqCst only");
    if FENCES {
        fence(Ordering::SeqCst);
    }
}

#[inline]
fn sc_after() {
    if FENCES {
        fence(Ordering::SeqCst);
    }
}

macro_rules! sc_atomic {
    ($name:ident, $inner:ty, $t:ty) => {
        #[derive(Debug)]
        pub struct $name($inner);

        impl $name {
            pub fn new(v: $t) -> Self {
                Self(<$inner>::new(v))
            }
            pub fn load(&self, o: Ordering) -> $t {
                sc(o);
                let v = self.0.load(o);
                sc_after();
                v
            }
            pub fn store(&self, v: $t, o: Ordering) {
                sc(o);
                if FENCES {
                    // a swap, not a store: see the module docs (loom lets an RMW read past a racing plain store)
                    self.0.swap(v, o);
                } else {
                    self.0.store(v, o);
                }
                sc_after();
            }
            pub fn swap(&self, v: $t, o: Ordering) -> $t {
                sc(o);
                let r = self.0.swap(v, o);
                sc_after();
                r
            }
            pub fn compare_exchange(
                &self,
                c: $t,
                n: $t,
                s: Ordering,
                f: Ordering,
            ) -> Result<$t, $t> {
                sc(s);
                assert_eq!(f, Ordering::SeqCst);
                let r = self.0.compare_exchange(c, n, s, f);
                sc_after();
                r
            }
        }
    };
}

macro_rules! sc_arith {
    ($name:ident, $t:ty) => {
        impl $name {
            pub fn fetch_add(&self, v: $t, o: Ordering) -> $t {
                sc(o);
                let r = self.0.fetch_add(v, o);
                sc_after();
                r
            }
            pub fn fetch_sub(&self, v: $t, o: Ordering) -> $t {
                sc(o);
                let r = self.0.fetch_sub(v, o);
                sc_after();
                r
            }
        }
    };
}

sc_atomic!(AtomicUsize, la::AtomicUsize, usize);
sc_atomic!(AtomicU64, la::AtomicU64, u64);
sc_atomic!(AtomicBool, la::AtomicBool, bool);
sc_arith!(AtomicUsize, usize);
sc_arith!(AtomicU64, u64);
