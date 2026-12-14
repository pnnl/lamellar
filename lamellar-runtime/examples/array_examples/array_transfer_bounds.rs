//! Transfer bounds, empty transfers and one-sided iterators on every array type, both distributions, any PE count.
//!
//! Usage: `array_transfer_bounds [item ...]`, items `arr6b` (transfers past the end of an array or a sub-array window
//! are rejected), `arr12c` (empty transfers complete and move nothing), `arr12b` (one-sided iterators on an empty
//! array yield nothing) and `os1` (`skip` / `step_by` on buffered one-sided iterators yield the right elements). With
//! no item all of them run.
//!
//! Every PE runs every check on its own (the transfers and iterators are one-sided). Each check prints one `FAIL`
//! line on the PE where it failed; a PE that saw a failure exits with status 1 after the final barrier. Expected:
//! `array_transfer_bounds PASSED` on every PE and status 0.
//!
//! The out-of-bounds transfers are expected to panic on the calling thread when they are issued, as the UnsafeArray
//! paths do. Those panics are caught here, and the runtime's panic hook (which shuts the runtime down on any panic)
//! is bypassed for them only; any other panic still goes to the runtime's hook.
use lamellar::array::prelude::*;
use lamellar::memregion::prelude::*;
use std::cell::Cell;
use std::fmt::Debug;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};

thread_local! {
    /// Set while a check that expects a panic runs on this thread.
    static EXPECTING_PANIC: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f`, catching a panic without passing it to the runtime's panic hook.
fn catch_expected<R>(f: impl FnOnce() -> R) -> std::thread::Result<R> {
    EXPECTING_PANIC.with(|e| e.set(true));
    let res = catch_unwind(AssertUnwindSafe(f));
    EXPECTING_PANIC.with(|e| e.set(false));
    res
}

/// The element value stored at global index `i` (initial contents of every array).
fn val<T: From<u16>>(i: usize) -> T {
    T::from(u16::try_from(i % 60_000).expect("in range"))
}

/// The element types the checks use.
trait Elem: Dist + Copy + PartialEq + Debug + From<u16> + ArrayOps + Default {}
impl<T: Dist + Copy + PartialEq + Debug + From<u16> + ArrayOps + Default> Elem for T {}

/// The transfer and iterator surface the checks need, implemented once per array type below.
trait Xfer<T: Elem>: Clone {
    const NAME: &'static str;
    const HAS_PUT: bool;
    fn convert(array: UnsafeArray<T>) -> Self;
    fn length(&self) -> usize;
    fn window(&self, range: Range<usize>) -> Self;
    fn get(&self, index: usize, num: usize) -> Vec<T>;
    fn get_into(&self, world: &LamellarWorld, index: usize, num: usize) -> Vec<T>;
    fn put(&self, index: usize, data: Vec<T>);
    /// `buffered_onesided_iter(buf)` (`onesided_iter()` for `buf == 1`) with `skip` and `step_by` applied.
    fn iter(&self, buf: usize, skip: usize, step: usize) -> Vec<T>;
    /// As `iter`, through `into_stream` (the polled path).
    fn stream(&self, world: &LamellarWorld, buf: usize, skip: usize, step: usize) -> Vec<T>;
    fn chunks(&self, size: usize) -> Vec<Vec<T>>;
}

macro_rules! impl_xfer {
    ($arr:ident, $name:literal, $has_put:tt, $convert:ident) => {
        impl<T: Elem> Xfer<T> for $arr<T>
        {
            const NAME: &'static str = $name;
            const HAS_PUT: bool = $has_put;
            fn convert(array: UnsafeArray<T>) -> Self {
                impl_xfer!(@convert array, $convert)
            }
            fn length(&self) -> usize {
                self.len()
            }
            fn window(&self, range: Range<usize>) -> Self {
                self.sub_array(range)
            }
            #[allow(unused_unsafe)]
            fn get(&self, index: usize, num: usize) -> Vec<T> {
                // SAFETY: nothing writes these arrays while the checks read them (puts happen between barriers).
                unsafe { self.get_buffer(index, num) }.block()
            }
            #[allow(unused_unsafe)]
            fn get_into(&self, world: &LamellarWorld, index: usize, num: usize) -> Vec<T> {
                if num == 0 {
                    // a memory region cannot be empty; an empty Vec-backed buffer has nothing to read back
                    let buf = LamellarBuffer::from_vec(world, Vec::<T>::new());
                    // SAFETY: as for `get`; the buffer is owned by the get.
                    unsafe { self.get_into_buffer(index, buf) }.block();
                    return vec![];
                }
                let mr = world.alloc_one_sided_mem_region::<T>(num);
                // SAFETY: `mr` is private to this call; the buffer view of it is handed to the get below.
                let buf = unsafe { LamellarBuffer::from_one_sided_memory_region(mr.clone()) };
                // SAFETY: as for `get`; `mr` is not accessed until the get has completed.
                unsafe { self.get_into_buffer(index, buf) }.block();
                // SAFETY: the get has completed, so nothing else writes `mr`.
                unsafe { mr.as_slice() }.to_vec()
            }
            fn put(&self, index: usize, data: Vec<T>) {
                impl_xfer!(@put self, index, data, $has_put)
            }
            #[allow(unused_unsafe)]
            fn iter(&self, buf: usize, skip: usize, step: usize) -> Vec<T> {
                // SAFETY: nothing writes the array while it is iterated.
                let iter = unsafe {
                    if buf == 1 {
                        self.onesided_iter()
                    } else {
                        self.buffered_onesided_iter(buf)
                    }
                };
                iter.skip(skip).step_by(step).into_iter().collect()
            }
            #[allow(unused_unsafe)]
            fn stream(&self, world: &LamellarWorld, buf: usize, skip: usize, step: usize) -> Vec<T> {
                use futures_util::StreamExt;
                // SAFETY: as for `iter`.
                let iter = unsafe {
                    if buf == 1 {
                        self.onesided_iter()
                    } else {
                        self.buffered_onesided_iter(buf)
                    }
                };
                let stream = iter.skip(skip).step_by(step).into_stream();
                world.block_on(stream.collect::<Vec<T>>())
            }
            #[allow(unused_unsafe)]
            fn chunks(&self, size: usize) -> Vec<Vec<T>> {
                // SAFETY: as for `iter`.
                let iter = unsafe { self.onesided_iter() };
                iter.chunks(size).into_iter().collect()
            }
        }
    };
    (@convert $a:ident, none) => {
        $a
    };
    (@convert $a:ident, $f:ident) => {
        $a.$f().block()
    };
    (@put $s:ident, $i:ident, $d:ident, false) => {{
        let _ = ($s, $i, $d);
        unreachable!("no put on this array type")
    }};
    (@put $s:ident, $i:ident, $d:ident, true) => {{
        #[allow(unused_unsafe)]
        // SAFETY: the checks issue puts only between barriers, while no other access to the array is in flight.
        unsafe {
            $s.put_buffer($i, $d)
        }
        .block()
    }};
}

impl_xfer!(UnsafeArray, "UnsafeArray", true, none);
impl_xfer!(ReadOnlyArray, "ReadOnlyArray", false, into_read_only);
impl_xfer!(AtomicArray, "AtomicArray", true, into_atomic);
impl_xfer!(
    NetworkAtomicArray,
    "NetworkAtomicArray",
    true,
    into_network_atomic
);
impl_xfer!(LocalLockArray, "LocalLockArray", true, into_local_lock);
impl_xfer!(GlobalLockArray, "GlobalLockArray", true, into_global_lock);

struct Checker<'a> {
    world: &'a LamellarWorld,
    failures: usize,
}

impl Checker<'_> {
    fn fail(&mut self, what: String) {
        println!("PE{}: FAIL {what}", self.world.my_pe());
        self.failures += 1;
    }

    fn expect_eq<T: PartialEq + Debug>(&mut self, what: String, got: T, want: T) {
        if got != want {
            self.fail(format!("{what}: got {got:?}, want {want:?}"));
        }
    }

    /// `f` must panic with an out-of-bounds message when it is called.
    fn expect_oob<R: Debug>(&mut self, what: String, f: impl FnOnce() -> R) {
        match catch_expected(f) {
            Ok(r) => self.fail(format!("{what}: accepted, returned {r:?}")),
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                if !msg.contains("out of bounds") {
                    self.fail(format!(
                        "{what}: panicked without a bounds message: {msg:?}"
                    ));
                }
            }
        }
    }

    /// A fresh array of `len` elements holding `val(i)` at index `i`, as type `A`.
    fn make<T, A>(&self, len: usize, dist: Distribution) -> A
    where
        T: Elem,
        A: Xfer<T>,
    {
        let array = UnsafeArray::<T>::new(self.world, len, dist).block();
        if self.world.my_pe() == 0 && len > 0 {
            let data: Vec<T> = (0..len).map(val).collect();
            // SAFETY: only PE 0 writes, before the barrier below, and nothing reads the array before it.
            unsafe { array.put_buffer(0, data) }.block();
        }
        self.world.wait_all();
        self.world.barrier();
        A::convert(array)
    }

    /// ARR-6b: transfers past the end of the array or of a sub-array window panic when issued and move nothing.
    fn arr6b<T, A>(&mut self, dist: Distribution)
    where
        T: Elem,
        A: Xfer<T>,
    {
        let num_pes = self.world.num_pes();
        let len = 4 * num_pes + 3;
        let array: A = self.make(len, dist);
        let all: Vec<T> = (0..len).map(val).collect();
        let tag = format!("arr6b {} {dist:?} len {len}", A::NAME);
        let w = len / 2 - 1..len / 2 + 2;
        let window = array.window(w.clone());

        // controls
        self.expect_eq(
            format!("{tag}: get(0, {len})"),
            array.get(0, len),
            all.clone(),
        );
        self.expect_eq(
            format!("{tag}: window {w:?} get(0, 3)"),
            window.get(0, 3),
            all[w.clone()].to_vec(),
        );

        self.expect_oob(format!("{tag}: get({}, 10)", len - 5), || {
            array.get(len - 5, 10)
        });
        self.expect_oob(format!("{tag}: get({len}, 1)"), || array.get(len, 1));
        self.expect_oob(format!("{tag}: get_into({}, 10)", len - 5), || {
            array.get_into(self.world, len - 5, 10)
        });
        self.expect_oob(format!("{tag}: window {w:?} get(0, 10)"), || {
            window.get(0, 10)
        });
        self.expect_oob(format!("{tag}: window {w:?} get_into(1, 3)"), || {
            window.get_into(self.world, 1, 3)
        });
        if A::HAS_PUT {
            self.expect_oob(format!("{tag}: put({}, [7; 10])", len - 5), || {
                array.put(len - 5, vec![val(7); 10])
            });
            self.expect_oob(format!("{tag}: window {w:?} put(0, [7; 10])"), || {
                window.put(0, vec![val(7); 10])
            });
        }
        self.world.wait_all();
        self.world.barrier();
        self.expect_eq(
            format!("{tag}: contents after the rejected transfers"),
            array.get(0, len),
            all,
        );
        self.world.barrier();
    }

    /// ARR-12c: empty transfers at any index up to the length complete and move nothing; one past the length panics.
    fn arr12c<T, A>(&mut self, dist: Distribution)
    where
        T: Elem,
        A: Xfer<T>,
    {
        let num_pes = self.world.num_pes();
        for len in [4 * num_pes + 3, 0] {
            let array: A = self.make(len, dist);
            let all: Vec<T> = (0..len).map(val).collect();
            let tag = format!("arr12c {} {dist:?} len {len}", A::NAME);
            for index in [0, len / 2, len] {
                self.expect_eq(
                    format!("{tag}: get({index}, 0)"),
                    array.get(index, 0),
                    vec![],
                );
                self.expect_eq(
                    format!("{tag}: get_into({index}, 0)"),
                    array.get_into(self.world, index, 0),
                    vec![],
                );
                if A::HAS_PUT {
                    array.put(index, vec![]);
                }
            }
            if len > 0 {
                let window = array.window(1..1);
                self.expect_eq(
                    format!("{tag}: empty window get(0, 0)"),
                    window.get(0, 0),
                    vec![],
                );
                if A::HAS_PUT {
                    window.put(0, vec![]);
                }
            }
            self.expect_oob(format!("{tag}: get({}, 0)", len + 1), || {
                array.get(len + 1, 0)
            });
            if A::HAS_PUT {
                self.expect_oob(format!("{tag}: put({}, [])", len + 1), || {
                    array.put(len + 1, vec![])
                });
            }
            self.world.wait_all();
            self.world.barrier();
            self.expect_eq(format!("{tag}: contents"), array.get(0, len), all);
            self.world.barrier();
        }
    }

    /// ARR-12b: one-sided iterators over an empty array (or an empty window) yield nothing.
    fn arr12b<T, A>(&mut self, dist: Distribution)
    where
        T: Elem,
        A: Xfer<T>,
    {
        let num_pes = self.world.num_pes();
        let empty: A = self.make(0, dist);
        let full: A = self.make(2 * num_pes + 1, dist);
        for (what, array) in [
            ("empty array", empty.clone()),
            ("empty window", full.window(2..2)),
        ] {
            let tag = format!("arr12b {} {dist:?} {what}", A::NAME);
            for buf in [1, 4] {
                self.expect_eq(
                    format!("{tag}: iter(buf {buf})"),
                    array.iter(buf, 0, 1),
                    vec![],
                );
                self.expect_eq(
                    format!("{tag}: stream(buf {buf})"),
                    array.stream(self.world, buf, 0, 1),
                    vec![],
                );
            }
            self.expect_eq(format!("{tag}: chunks(3)"), array.chunks(3), vec![]);
        }
        // control: chunks of a non-empty array
        let len = full.length();
        let all: Vec<T> = (0..len).map(val).collect();
        let want: Vec<Vec<T>> = all.chunks(3).map(|c| c.to_vec()).collect();
        self.expect_eq(
            format!("arr12b {} {dist:?} len {len}: chunks(3)", A::NAME),
            full.chunks(3),
            want,
        );
        self.world.barrier();
    }

    /// ARR-OS1: `skip(n)` (and `step_by`) on a buffered one-sided iterator give the same elements as on a slice.
    fn os1<T, A>(&mut self, dist: Distribution)
    where
        T: Elem,
        A: Xfer<T>,
    {
        let num_pes = self.world.num_pes();
        let len = 4 * num_pes + 3;
        let array: A = self.make(len, dist);
        let all: Vec<T> = (0..len).map(val).collect();
        // step_by 1 first, so the plain `skip` cases all run before any `step_by` case
        for step in [1, 2, 3] {
            for buf in [1, 2, 3, 4, 7] {
                for skip in [0, 1, 2, 3, 4, 5, 8, len - 1, len, len + 3] {
                    let want: Vec<T> = all.iter().skip(skip).step_by(step).copied().collect();
                    let tag = format!(
                        "os1 {} {dist:?} len {len}: buf {buf} skip {skip} step_by {step}",
                        A::NAME
                    );
                    let got = catch_expected(|| array.iter(buf, skip, step));
                    match got {
                        Ok(got) => self.expect_eq(format!("{tag} (iter)"), got, want.clone()),
                        Err(_) => self.fail(format!("{tag} (iter): panicked")),
                    }
                    let got = catch_expected(|| array.stream(self.world, buf, skip, step));
                    match got {
                        Ok(got) => self.expect_eq(format!("{tag} (stream)"), got, want),
                        Err(_) => self.fail(format!("{tag} (stream): panicked")),
                    }
                }
            }
        }
        self.world.barrier();
    }

    fn run_type<T, A>(&mut self, items: &[String])
    where
        T: Elem,
        A: Xfer<T>,
    {
        for dist in [Distribution::Block, Distribution::Cyclic] {
            if items.iter().any(|i| i == "arr6b") {
                self.arr6b::<T, A>(dist);
            }
            if items.iter().any(|i| i == "arr12c") {
                self.arr12c::<T, A>(dist);
            }
            if items.iter().any(|i| i == "arr12b") {
                self.arr12b::<T, A>(dist);
            }
            if items.iter().any(|i| i == "os1") {
                self.os1::<T, A>(dist);
            }
        }
    }
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let runtime_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if EXPECTING_PANIC.with(|e| e.get()) {
            eprintln!("expected panic: {info}");
        } else {
            runtime_hook(info);
        }
    }));
    let mut items: Vec<String> = std::env::args().skip(1).take_while(|a| a != "--").collect();
    if items.is_empty() {
        items = ["arr6b", "arr12c", "arr12b", "os1"]
            .map(String::from)
            .to_vec();
    }
    let mut c = Checker {
        world: &world,
        failures: 0,
    };
    c.run_type::<usize, UnsafeArray<usize>>(&items);
    c.run_type::<usize, ReadOnlyArray<usize>>(&items);
    c.run_type::<usize, AtomicArray<usize>>(&items); // native atomics
    c.run_type::<f32, AtomicArray<f32>>(&items); // generic (lock-based) atomics
    c.run_type::<usize, NetworkAtomicArray<usize>>(&items);
    c.run_type::<usize, LocalLockArray<usize>>(&items);
    c.run_type::<usize, GlobalLockArray<usize>>(&items);
    world.barrier();
    let my_pe = world.my_pe();
    if c.failures == 0 {
        println!(
            "PE{my_pe}: array_transfer_bounds PASSED ({})",
            items.join(" ")
        );
    } else {
        println!(
            "PE{my_pe}: array_transfer_bounds FAILED: {} check(s)",
            c.failures
        );
    }
    let failed = c.failures > 0;
    drop(world);
    if failed {
        std::process::exit(1);
    }
}
