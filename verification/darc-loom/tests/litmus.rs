//! Litmus tests for loom and the SeqCst wrappers of src/sc.rs. The `*_plain_loom` tests on a store racing an RMW
//! are expected to FAIL (a loom defect, see src/sc.rs); they are `#[ignore]`d and run with `--ignored`.
use darc_loom::sc::AtomicU64;
use loom::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;

/// A store racing a CAS that expects the old value: the final value is the store's, or the CAS failed.
#[test]
fn store_vs_cas() {
    loom::model(|| {
        let x = Arc::new(AtomicU64::new(11));
        let x2 = x.clone();
        let t = loom::thread::spawn(move || x2.compare_exchange(11, 11, SeqCst, SeqCst));
        x.store(12, SeqCst);
        let mine = x.load(SeqCst);
        let r = t.join().unwrap();
        assert_eq!(mine, 12, "own store not seen, cas {r:?}");
        assert_eq!(x.load(SeqCst), 12);
    });
}

/// Store buffering (Dekker): with SeqCst both loads cannot read 0.
#[test]
fn store_buffering() {
    loom::model(|| {
        let x = Arc::new(AtomicU64::new(0));
        let y = Arc::new(AtomicU64::new(0));
        let (x2, y2) = (x.clone(), y.clone());
        let t = loom::thread::spawn(move || {
            x2.store(1, SeqCst);
            y2.load(SeqCst)
        });
        y.store(1, SeqCst);
        let a = x.load(SeqCst);
        let b = t.join().unwrap();
        assert!(a == 1 || b == 1, "both loads read 0");
    });
}

/// The same race on a plain loom atomic (no wrapper).
#[test]
#[ignore = "documents a loom defect: fails"]
fn store_vs_cas_plain_loom() {
    loom::model(|| {
        let x = Arc::new(loom::sync::atomic::AtomicU64::new(11));
        let x2 = x.clone();
        let t = loom::thread::spawn(move || x2.compare_exchange(11, 11, SeqCst, SeqCst));
        x.store(12, SeqCst);
        let mine = x.load(SeqCst);
        let r = t.join().unwrap();
        assert_eq!(mine, 12, "own store not seen, cas {r:?}");
    });
}

/// Same with a CAS that changes the value.
#[test]
#[ignore = "documents a loom defect: fails"]
fn store_vs_cas_changing() {
    loom::model(|| {
        let x = Arc::new(loom::sync::atomic::AtomicU64::new(11));
        let x2 = x.clone();
        let t = loom::thread::spawn(move || x2.compare_exchange(11, 13, SeqCst, SeqCst));
        x.store(12, SeqCst);
        let mine = x.load(SeqCst);
        let r = t.join().unwrap();
        assert!(
            mine == 12 || (mine == 13 && r == Ok(11)),
            "mine {mine} cas {r:?}"
        );
        if r == Ok(11) {
            // the CAS read 11, so it is before the store in modification order, and the store is the last write
            assert_eq!(x.load(SeqCst), 12, "cas Ok(11) placed after the store");
        }
    });
}

/// Two read-modify-writes on one location: each reads the other's write or the initial value, never both the
/// initial value.
#[test]
fn swap_vs_cas_plain_loom() {
    loom::model(|| {
        let x = Arc::new(loom::sync::atomic::AtomicU64::new(11));
        let x2 = x.clone();
        let t = loom::thread::spawn(move || x2.compare_exchange(11, 13, SeqCst, SeqCst));
        let old = x.swap(12, SeqCst);
        let r = t.join().unwrap();
        assert!(
            !(old == 11 && r == Ok(11)),
            "both RMWs read the initial value"
        );
    });
}
