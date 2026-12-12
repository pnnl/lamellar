//! BE-COLL1: the put/get ("Manual") collective algorithms used to build their result and scratch buffers from
//! `std::mem::zeroed::<T>()`, which is undefined behaviour for an element type whose all-zero bytes are not a value
//! (here a struct holding a `NonZeroU32`). Such a type has no native collective, so every collective below takes the
//! Manual path; in a debug build the old code panicked ("attempted to zero-initialize type ..."). One PE on the shmem
//! backend, no launcher: `cargo test --test collective_nonzero_elem`.

use std::num::NonZeroU32;
use std::sync::OnceLock;

use lamellar::array::prelude::*;
use lamellar::memregion::prelude::*;

#[lamellar::AmData(Debug, ArrayOps(Arithmetic, CompExEps, MinMax), PartialEq, PartialOrd)]
struct Tagged {
    tag: NonZeroU32,
    val: u32,
}

impl Default for Tagged {
    fn default() -> Self {
        Tagged {
            tag: NonZeroU32::MIN,
            val: 0,
        }
    }
}

// The arithmetic acts on `val` only; `tag` keeps the left operand's value, so it stays non-zero.
macro_rules! val_op {
    ($tr:ident, $f:ident, $op:tt) => {
        impl std::ops::$tr for Tagged {
            fn $f(&mut self, other: Self) {
                self.val = self.val $op other.val;
            }
        }
    };
}
val_op!(AddAssign, add_assign, +);
val_op!(SubAssign, sub_assign, -);
val_op!(MulAssign, mul_assign, *);
val_op!(DivAssign, div_assign, /);
val_op!(RemAssign, rem_assign, %);

impl std::ops::Sub for Tagged {
    type Output = Self;
    fn sub(mut self, other: Self) -> Self {
        self.val -= other.val;
        self
    }
}

const LEN: usize = 4;

fn elem(i: usize) -> Tagged {
    Tagged {
        tag: NonZeroU32::new(i as u32 + 7).unwrap(),
        val: i as u32 + 1,
    }
}

fn world() -> &'static LamellarWorld {
    // Kept in a static so it is never dropped (as in the other single-PE collective tests).
    static WORLD: OnceLock<LamellarWorld> = OnceLock::new();
    WORLD.get_or_init(|| {
        // SAFETY: set before the world (and any runtime thread) exists; libtest's threads do not read it.
        unsafe { std::env::set_var("LAMELLAR_PANIC_ABORT", "0") };
        LamellarWorldBuilder::new()
            .with_lamellae(lamellar::Backend::Shmem)
            .build()
    })
}

#[test]
fn be_coll1_manual_collectives_on_nonzero_element() {
    let world = world();
    assert_eq!(world.num_pes(), 1, "a single-PE test");
    let array = GlobalLockArray::<Tagged>::new(world, LEN, Distribution::Block).block();
    array
        .dist_iter_mut()
        .enumerate()
        .for_each(|(i, e)| *e = elem(i))
        .block();
    let expect: Vec<Tagged> = (0..LEN).map(elem).collect();

    let guard = array.collective_write_local_data().block();
    // gather / all-gather / all-to-all: the owned result vectors
    assert_eq!(guard.gather_all(0, LEN).block(), expect, "gather_all");
    assert_eq!(
        guard.gather_at_pe(0, LEN, 0).block(),
        Some(expect.clone()),
        "gather_at_pe"
    );
    assert_eq!(guard.broadcast_all(0, LEN).block(), expect, "broadcast_all");
    // broadcast / scatter (results come straight from the get)
    let b = guard
        .broadcast_from_pe(BroadcastInput::Root(0), LEN)
        .block();
    assert_eq!(b, None, "broadcast_from_pe (the root keeps its data)");
    let s = guard.scatter_from_pe(ScatterInput::Root(0), LEN).block();
    assert_eq!(s, expect, "scatter_from_pe");
    // reductions: the saved copy of the window and the owned result (over one PE the result is the input)
    assert_eq!(guard.sum_all(0, LEN).block(), expect, "sum_all");
    assert_eq!(guard.max_all(0, LEN).block(), expect, "max_all");
    assert_eq!(
        guard.sum_at_pe(0, LEN, 0).block(),
        Some(expect.clone()),
        "sum_at_pe"
    );
    assert_eq!(
        guard.min_at_pe(0, LEN, 0).block(),
        Some(expect.clone()),
        "min_at_pe"
    );
    assert_eq!(guard.sum_scatter(0, LEN).block(), expect, "sum_scatter");
    // the in-place form saves and restores the window around the caller's buffer. (On more than one PE it panics for
    // a non-primitive type in the shared local_reduce, a separate issue: BE-COLL3.)
    let buf = LamellarBuffer::from_vec(world, expect.clone());
    guard.sum_all_in_place(buf).block();
    drop(guard);

    // every collective restored the array's data
    let after = array.read_local_data().block().to_vec();
    assert_eq!(after, expect, "array data after the collectives");
}
