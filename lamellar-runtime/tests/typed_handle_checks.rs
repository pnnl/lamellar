//! H-2 and H-5 runtime misuse checks. One PE on the shmem backend, no launcher:
//! `cargo test --test typed_handle_checks`.
//!
//! - H-2: a serialized Darc handle decoded as a Darc of another item type (public serde impls, or the doc-hidden
//!   `From<__NetworkDarc>`) panics instead of reinterpreting the item. Decoding it as its own type still works,
//!   also after an `into_localrw` / `into_globalrw` / `into_darc` conversion.
//! - H-5: the doc-hidden `__UnsafeByteArray` → `UnsafeArray<T>` conversion panics when `T` does not have the array's
//!   element size, instead of building a typed view that reads past or between elements.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;

use lamellar::array::__UnsafeByteArray;
use lamellar::array::prelude::*;
use lamellar::darc::__NetworkDarc;
use lamellar::darc::prelude::*;

fn world() -> &'static LamellarWorld {
    // Kept in a static and never dropped: the decoded test handles below take reference counts outside any AM, which
    // would hold up the world's teardown.
    static WORLD: OnceLock<LamellarWorld> = OnceLock::new();
    WORLD.get_or_init(|| {
        // SAFETY: set before the world (and any runtime thread) exists; libtest's threads do not read it.
        unsafe { std::env::set_var("LAMELLAR_PANIC_ABORT", "0") };
        LamellarWorldBuilder::new()
            .with_lamellae(lamellar::Backend::Shmem)
            .build()
    })
}

// The tests share one world; run their collective calls one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn panic_message(err: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = err.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = err.downcast_ref::<&str>() {
        s.to_string()
    } else {
        String::from("<non-string panic>")
    }
}

#[test]
fn h2_darc_decode_checks_item_type() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let world = world();
    let d = Darc::new(world, 5usize).block().unwrap();
    let bytes = lamellar::serialize(&d, false).unwrap();

    // same type: fine
    let same: Darc<usize> = lamellar::deserialize(&bytes, false).unwrap();
    assert_eq!(*same, 5);

    // different type through serde: a deserialization error naming both types, no counts touched
    let wrong: Result<Darc<[u64; 8]>, _> = lamellar::deserialize(&bytes, false);
    assert!(wrong.is_err(), "a Darc<usize> decoded as a Darc<[u64; 8]>");
    // the runtime's error type drops the message; a plain serde format keeps it
    let bbytes = bincode::serde::encode_to_vec(&d, bincode::config::legacy()).unwrap();
    let wrong: Result<(Darc<[u64; 8]>, usize), _> =
        bincode::serde::decode_from_slice(&bbytes, bincode::config::legacy());
    let msg = wrong
        .err()
        .expect("decoding as another item type must fail")
        .to_string();
    assert!(msg.contains("[u64; 8]") && msg.contains("usize"), "{msg}");
    assert!(msg.contains("H-2"), "{msg}");
    let wrong: Result<LocalRwDarc<usize>, _> = lamellar::deserialize(&bytes, false);
    assert!(
        wrong.is_err(),
        "a Darc<usize> decoded as a LocalRwDarc<usize>"
    );

    // same size and alignment, different type, through the doc-hidden conversion (the BE-DARC2 route): panics
    let nd: __NetworkDarc = (&d).into();
    let err = catch_unwind(AssertUnwindSafe(|| {
        let _wrong: Darc<Cell<usize>> = nd.into();
    }))
    .expect_err("decoding as Cell<usize> must panic");
    assert!(panic_message(err).contains("Cell<usize>"));

    // a converted Darc decodes as its new item type
    drop(same);
    let l = d.into_localrw().block();
    let bytes = lamellar::serialize(&l, false).unwrap();
    let l2: LocalRwDarc<usize> = lamellar::deserialize(&bytes, false).unwrap();
    assert_eq!(*l2.read().block(), 5);
    drop(l2);
    let g = l.into_globalrw().block();
    let bytes = lamellar::serialize(&g, false).unwrap();
    let g2: GlobalRwDarc<usize> = lamellar::deserialize(&bytes, false).unwrap();
    assert_eq!(*g2.read().block(), 5);
    drop(g2);
    let d = g.into_darc().block();
    let bytes = lamellar::serialize(&d, false).unwrap();
    let d2: Darc<usize> = lamellar::deserialize(&bytes, false).unwrap();
    assert_eq!(*d2, 5);
}

#[test]
fn h5_byte_array_conversion_checks_element_size() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let world = world();
    let array = UnsafeArray::<u64>::new(world, 8, Distribution::Block).block();
    let bytes: __UnsafeByteArray = (&array).into();

    // same element type: fine
    let same: UnsafeArray<u64> = (&bytes).into();
    assert_eq!(same.len(), 8);

    // another element size: panics
    let err = catch_unwind(AssertUnwindSafe(|| {
        let _wrong: UnsafeArray<u32> = (&bytes).into();
    }))
    .expect_err("converting to another element size must panic");
    let msg = panic_message(err);
    assert!(msg.contains("u32") && msg.contains("8 bytes"), "{msg}");
    let err = catch_unwind(AssertUnwindSafe(|| {
        let _wrong: UnsafeArray<u128> = bytes.clone().into();
    }))
    .expect_err("converting to another element size must panic");
    assert!(panic_message(err).contains("H-5"));
}
