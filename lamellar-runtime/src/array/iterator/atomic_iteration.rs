//! The iterator types and element operations of `NativeAtomicArray` and `NetworkAtomicArray`.
//!
//! The two types had identical copies of this code apart from the type names. They now share this one definition,
//! which each type's `iteration.rs` expands with its own names, so both keep the same public types and impls.
//! Names inside the body resolve at the expansion site, so the `use` list travels with the macro.
// Element operations through the element's raw pointer: `$self.value` (`*const T`) is cast directly to
// `*const AtomicXxx`, which is valid because both array types only exist for integer types with the same layout as
// their `AtomicXxx`. `$kind` is the array's atomic-type enum (`NativeAtomicType` or `NetworkAtomicType`; same variants).
// On a NetworkAtomicArray other PEs update these elements with network atomics, which is outside the Rust memory
// model; every access made from Rust is atomic.

macro_rules! ptr_atomic_load {
    ($kind:ident, $self:ident) => {
        // SAFETY: `orig_t` is `$kind::of::<T>()`, an exact `TypeId` match, so in the selected arm `T` is that
        // integer type and every pointer cast and value reinterpretation below is an identity conversion.
        // `$self.value` points to a live element of this PE's local data (see the iterators' `next`), aligned for
        // `T`; `AtomicXxx::from_ptr` needs the atomic's alignment, which equals the integer's on the 64-bit targets
        // Lamellar supports. Safe element access on this array always goes through these atomic types.
        unsafe {
            match $self.orig_t {
                $kind::I8 => {
                    *(std::ptr::from_ref::<i8>(
                        &(AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                $kind::I16 => {
                    *(std::ptr::from_ref::<i16>(
                        &(AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                $kind::I32 => {
                    *(std::ptr::from_ref::<i32>(
                        &(AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                $kind::I64 => {
                    *(std::ptr::from_ref::<i64>(
                        &(AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                $kind::Isize => {
                    *(std::ptr::from_ref::<isize>(
                        &(AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                $kind::U8 => {
                    *(std::ptr::from_ref::<u8>(
                        &(AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                $kind::U16 => {
                    *(std::ptr::from_ref::<u16>(
                        &(AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                $kind::U32 => {
                    *(std::ptr::from_ref::<u32>(
                        &(AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                $kind::U64 => {
                    *(std::ptr::from_ref::<u64>(
                        &(AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
                $kind::Usize => {
                    *(std::ptr::from_ref::<usize>(
                        &(AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>()))
                            .load(Ordering::SeqCst),
                    )
                    .cast::<T>())
                }
            }
        }
    };
}
pub(crate) use ptr_atomic_load;

macro_rules! ptr_atomic_store {
    ($kind:ident, $self:ident, $val:ident) => {
        // SAFETY: `orig_t` is `$kind::of::<T>()`, an exact `TypeId` match, so in the selected arm `T` is that
        // integer type and every pointer cast and value reinterpretation below is an identity conversion.
        // `$self.value` points to a live element of this PE's local data (see the iterators' `next`), aligned for
        // `T`; `AtomicXxx::from_ptr` needs the atomic's alignment, which equals the integer's on the 64-bit targets
        // Lamellar supports. Safe element access on this array always goes through these atomic types.
        unsafe {
            match $self.orig_t {
                $kind::I8 => (AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>()))
                    .store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<i8>()),
                        Ordering::SeqCst,
                    ),
                $kind::I16 => {
                    (AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<i16>()),
                        Ordering::SeqCst,
                    )
                }
                $kind::I32 => {
                    (AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<i32>()),
                        Ordering::SeqCst,
                    )
                }
                $kind::I64 => {
                    (AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<i64>()),
                        Ordering::SeqCst,
                    )
                }
                $kind::Isize => {
                    (AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<isize>()),
                        Ordering::SeqCst,
                    )
                }
                $kind::U8 => (AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>()))
                    .store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<u8>()),
                        Ordering::SeqCst,
                    ),
                $kind::U16 => {
                    (AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<u16>()),
                        Ordering::SeqCst,
                    )
                }
                $kind::U32 => {
                    (AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<u32>()),
                        Ordering::SeqCst,
                    )
                }
                $kind::U64 => {
                    (AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<u64>()),
                        Ordering::SeqCst,
                    )
                }
                $kind::Usize => {
                    (AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>())).store(
                        *(std::ptr::from_ref::<T>(&$val).cast::<usize>()),
                        Ordering::SeqCst,
                    )
                }
            }
        }
    };
}
pub(crate) use ptr_atomic_store;

// fetch_add / fetch_sub / fetch_and / fetch_or / fetch_xor
macro_rules! ptr_atomic_fetch_op {
    ($kind:ident, $self:ident, $op:ident, $val:ident) => {
        // SAFETY: `orig_t` is `$kind::of::<T>()`, an exact `TypeId` match, so in the selected arm `T` is that
        // integer type and every pointer cast and value reinterpretation below is an identity conversion.
        // `$self.value` points to a live element of this PE's local data (see the iterators' `next`), aligned for
        // `T`; `AtomicXxx::from_ptr` needs the atomic's alignment, which equals the integer's on the 64-bit targets
        // Lamellar supports. Safe element access on this array always goes through these atomic types.
        unsafe {
            match $self.orig_t {
                $kind::I8 => {
                    *(std::ptr::from_ref::<i8>(
                        &(AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<i8>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                $kind::I16 => {
                    *(std::ptr::from_ref::<i16>(
                        &(AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<i16>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                $kind::I32 => {
                    *(std::ptr::from_ref::<i32>(
                        &(AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<i32>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                $kind::I64 => {
                    *(std::ptr::from_ref::<i64>(
                        &(AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<i64>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                $kind::Isize => {
                    *(std::ptr::from_ref::<isize>(
                        &(AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<isize>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                $kind::U8 => {
                    *(std::ptr::from_ref::<u8>(
                        &(AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<u8>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                $kind::U16 => {
                    *(std::ptr::from_ref::<u16>(
                        &(AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<u16>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                $kind::U32 => {
                    *(std::ptr::from_ref::<u32>(
                        &(AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<u32>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                $kind::U64 => {
                    *(std::ptr::from_ref::<u64>(
                        &(AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<u64>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
                $kind::Usize => {
                    *(std::ptr::from_ref::<usize>(
                        &(AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>())).$op(
                            *(std::ptr::from_ref::<T>(&$val).cast::<usize>()),
                            Ordering::SeqCst,
                        ),
                    )
                    .cast::<T>())
                }
            }
        }
    };
}
pub(crate) use ptr_atomic_fetch_op;

// swap / fetch_mul / fetch_div / fetch_rem / fetch_shl / fetch_shr — all CAS loops
macro_rules! ptr_atomic_fetch_cas {
    ($kind:ident, $self:ident, $op:tt, $val:ident) => {
        // SAFETY: `orig_t` is `$kind::of::<T>()`, an exact `TypeId` match, so in the selected arm `T` is that
        // integer type and every pointer cast and value reinterpretation below is an identity conversion.
        // `$self.value` points to a live element of this PE's local data (see the iterators' `next`), aligned for
        // `T`; `AtomicXxx::from_ptr` needs the atomic's alignment, which equals the integer's on the 64-bit targets
        // Lamellar supports. Safe element access on this array always goes through these atomic types.
        unsafe {
            match $self.orig_t {
                $kind::I8 => {
                    let a = AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<i8>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<i8>(&cur).cast::<T>())
                }
                $kind::I16 => {
                    let a = AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<i16>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<i16>(&cur).cast::<T>())
                }
                $kind::I32 => {
                    let a = AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<i32>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<i32>(&cur).cast::<T>())
                }
                $kind::I64 => {
                    let a = AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<i64>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<i64>(&cur).cast::<T>())
                }
                $kind::Isize => {
                    let a = AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<isize>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<isize>(&cur).cast::<T>())
                }
                $kind::U8 => {
                    let a = AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<u8>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<u8>(&cur).cast::<T>())
                }
                $kind::U16 => {
                    let a = AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<u16>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<u16>(&cur).cast::<T>())
                }
                $kind::U32 => {
                    let a = AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<u32>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<u32>(&cur).cast::<T>())
                }
                $kind::U64 => {
                    let a = AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<u64>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<u64>(&cur).cast::<T>())
                }
                $kind::Usize => {
                    let a = AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>());
                    let v = *(std::ptr::from_ref::<T>(&$val).cast::<usize>());
                    let mut cur = a.load(Ordering::SeqCst);
                    let mut new = cur $op v;
                    while a.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                        new = cur $op v;
                    }
                    *(std::ptr::from_ref::<usize>(&cur).cast::<T>())
                }
            }
        }
    };
}
pub(crate) use ptr_atomic_fetch_cas;

macro_rules! ptr_atomic_swap {
    ($kind:ident, $self:ident, $val:ident) => {
        // SAFETY: `orig_t` is `$kind::of::<T>()`, an exact `TypeId` match, so in the selected arm `T` is that
        // integer type and every pointer cast and value reinterpretation below is an identity conversion.
        // `$self.value` points to a live element of this PE's local data (see the iterators' `next`), aligned for
        // `T`; `AtomicXxx::from_ptr` needs the atomic's alignment, which equals the integer's on the 64-bit targets
        // Lamellar supports. Safe element access on this array always goes through these atomic types.
        unsafe {
            match $self.orig_t {
                $kind::I8 => {
                    let a = AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<i8>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<i8>(&cur).cast::<T>())
                }
                $kind::I16 => {
                    let a = AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<i16>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<i16>(&cur).cast::<T>())
                }
                $kind::I32 => {
                    let a = AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<i32>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<i32>(&cur).cast::<T>())
                }
                $kind::I64 => {
                    let a = AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<i64>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<i64>(&cur).cast::<T>())
                }
                $kind::Isize => {
                    let a = AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<isize>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<isize>(&cur).cast::<T>())
                }
                $kind::U8 => {
                    let a = AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<u8>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<u8>(&cur).cast::<T>())
                }
                $kind::U16 => {
                    let a = AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<u16>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<u16>(&cur).cast::<T>())
                }
                $kind::U32 => {
                    let a = AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<u32>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<u32>(&cur).cast::<T>())
                }
                $kind::U64 => {
                    let a = AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<u64>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<u64>(&cur).cast::<T>())
                }
                $kind::Usize => {
                    let a = AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>());
                    let new = *(std::ptr::from_ref::<T>(&$val).cast::<usize>());
                    let mut cur = a.load(Ordering::SeqCst);
                    while a
                        .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        std::thread::yield_now();
                        cur = a.load(Ordering::SeqCst);
                    }
                    *(std::ptr::from_ref::<usize>(&cur).cast::<T>())
                }
            }
        }
    };
}
pub(crate) use ptr_atomic_swap;

macro_rules! ptr_atomic_compare_exchange {
    ($kind:ident, $self:ident, $old:ident, $new:ident) => {
        // SAFETY: `orig_t` is `$kind::of::<T>()`, an exact `TypeId` match, so in the selected arm `T` is that
        // integer type and every pointer cast and value reinterpretation below is an identity conversion.
        // `$self.value` points to a live element of this PE's local data (see the iterators' `next`), aligned for
        // `T`; `AtomicXxx::from_ptr` needs the atomic's alignment, which equals the integer's on the 64-bit targets
        // Lamellar supports. Safe element access on this array always goes through these atomic types.
        unsafe {
            match $self.orig_t {
                $kind::I8 => {
                    *(std::ptr::from_ref::<Result<i8, i8>>(
                        &(AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<i8>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<i8>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::I16 => {
                    *(std::ptr::from_ref::<Result<i16, i16>>(
                        &(AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<i16>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<i16>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::I32 => {
                    *(std::ptr::from_ref::<Result<i32, i32>>(
                        &(AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<i32>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<i32>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::I64 => {
                    *(std::ptr::from_ref::<Result<i64, i64>>(
                        &(AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<i64>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<i64>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::Isize => {
                    *(std::ptr::from_ref::<Result<isize, isize>>(
                        &(AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<isize>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<isize>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::U8 => {
                    *(std::ptr::from_ref::<Result<u8, u8>>(
                        &(AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<u8>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<u8>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::U16 => {
                    *(std::ptr::from_ref::<Result<u16, u16>>(
                        &(AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<u16>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<u16>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::U32 => {
                    *(std::ptr::from_ref::<Result<u32, u32>>(
                        &(AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<u32>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<u32>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::U64 => {
                    *(std::ptr::from_ref::<Result<u64, u64>>(
                        &(AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<u64>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<u64>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::Usize => {
                    *(std::ptr::from_ref::<Result<usize, usize>>(
                        &(AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>()))
                            .compare_exchange(
                                *(std::ptr::from_ref::<T>(&$old).cast::<usize>()),
                                *(std::ptr::from_ref::<T>(&$new).cast::<usize>()),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
            }
        }
    };
}
pub(crate) use ptr_atomic_compare_exchange;

macro_rules! ptr_atomic_compare_exchange_eps {
    ($kind:ident, $self:ident, $old:ident, $val:ident, $eps:ident) => {
        // SAFETY: `orig_t` is `$kind::of::<T>()`, an exact `TypeId` match, so in the selected arm `T` is that
        // integer type and every pointer cast and value reinterpretation below is an identity conversion.
        // `$self.value` points to a live element of this PE's local data (see the iterators' `next`), aligned for
        // `T`; `AtomicXxx::from_ptr` needs the atomic's alignment, which equals the integer's on the 64-bit targets
        // Lamellar supports. Safe element access on this array always goes through these atomic types.
        unsafe {
            match $self.orig_t {
                $kind::I8 => {
                    let a = AtomicI8::from_ptr($self.value.cast_mut().cast::<i8>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<i8>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<i8>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<i8>());
                    *(std::ptr::from_ref::<Result<i8, i8>>(
                        &crate::array::native_atomic::operations::compare_exchange_epsilon::<i8>(
                            a, old_a, val_a, eps_a,
                        ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::I16 => {
                    let a = AtomicI16::from_ptr($self.value.cast_mut().cast::<i16>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<i16>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<i16>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<i16>());
                    *(std::ptr::from_ref::<Result<i16, i16>>(
                        &crate::array::native_atomic::operations::compare_exchange_epsilon::<i16>(
                            a, old_a, val_a, eps_a,
                        ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::I32 => {
                    let a = AtomicI32::from_ptr($self.value.cast_mut().cast::<i32>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<i32>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<i32>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<i32>());
                    *(std::ptr::from_ref::<Result<i32, i32>>(
                        &crate::array::native_atomic::operations::compare_exchange_epsilon::<i32>(
                            a, old_a, val_a, eps_a,
                        ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::I64 => {
                    let a = AtomicI64::from_ptr($self.value.cast_mut().cast::<i64>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<i64>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<i64>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<i64>());
                    *(std::ptr::from_ref::<Result<i64, i64>>(
                        &crate::array::native_atomic::operations::compare_exchange_epsilon::<i64>(
                            a, old_a, val_a, eps_a,
                        ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::Isize => {
                    let a = AtomicIsize::from_ptr($self.value.cast_mut().cast::<isize>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<isize>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<isize>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<isize>());
                    *(std::ptr::from_ref::<Result<isize, isize>>(
                        &crate::array::native_atomic::operations::compare_exchange_epsilon::<isize>(
                            a, old_a, val_a, eps_a,
                        ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::U8 => {
                    let a = AtomicU8::from_ptr($self.value.cast_mut().cast::<u8>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<u8>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<u8>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<u8>());
                    *(std::ptr::from_ref::<Result<u8, u8>>(
                        &crate::array::native_atomic::operations::compare_exchange_epsilon::<u8>(
                            a, old_a, val_a, eps_a,
                        ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::U16 => {
                    let a = AtomicU16::from_ptr($self.value.cast_mut().cast::<u16>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<u16>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<u16>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<u16>());
                    *(std::ptr::from_ref::<Result<u16, u16>>(
                        &crate::array::native_atomic::operations::compare_exchange_epsilon::<u16>(
                            a, old_a, val_a, eps_a,
                        ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::U32 => {
                    let a = AtomicU32::from_ptr($self.value.cast_mut().cast::<u32>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<u32>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<u32>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<u32>());
                    *(std::ptr::from_ref::<Result<u32, u32>>(
                        &crate::array::native_atomic::operations::compare_exchange_epsilon::<u32>(
                            a, old_a, val_a, eps_a,
                        ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::U64 => {
                    let a = AtomicU64::from_ptr($self.value.cast_mut().cast::<u64>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<u64>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<u64>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<u64>());
                    *(std::ptr::from_ref::<Result<u64, u64>>(
                        &crate::array::native_atomic::operations::compare_exchange_epsilon::<u64>(
                            a, old_a, val_a, eps_a,
                        ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
                $kind::Usize => {
                    let a = AtomicUsize::from_ptr($self.value.cast_mut().cast::<usize>());
                    let old_a = *(std::ptr::from_ref::<T>(&$old).cast::<usize>());
                    let val_a = *(std::ptr::from_ref::<T>(&$val).cast::<usize>());
                    let eps_a = *(std::ptr::from_ref::<T>(&$eps).cast::<usize>());
                    *(std::ptr::from_ref::<Result<usize, usize>>(
                        &crate::array::native_atomic::operations::compare_exchange_epsilon::<usize>(
                            a, old_a, val_a, eps_a,
                        ),
                    )
                    .cast_mut()
                    .cast::<Result<T, T>>())
                }
            }
        }
    };
}
pub(crate) use ptr_atomic_compare_exchange_eps;

macro_rules! atomic_array_iteration {
    // `indexed_local` (network only, as before the merge) also makes the local iterator an `IndexedLocalIterator`.
    (
        $module:ident,
        $array:ident,
        $kind:ident,
        $dist_iter:ident,
        $local_iter:ident,
        $element:ident
        $(, $indexed_local:ident)? $(,)?
    ) => {
        use std::ops::{
            AddAssign, BitAndAssign, BitOrAssign, BitXorAssign, DivAssign, MulAssign, RemAssign, ShlAssign,
            ShrAssign, SubAssign,
        };
        use std::sync::atomic::{
            AtomicI8, AtomicI16, AtomicI32, AtomicI64, AtomicIsize, AtomicU8, AtomicU16, AtomicU32,
            AtomicU64, AtomicUsize, Ordering,
        };

        use crate::array::iterator::distributed_iterator::*;
        use crate::array::iterator::local_iterator::*;
        use crate::array::iterator::one_sided_iterator::OneSidedIter;
        use crate::array::iterator::{
            LamellarArrayIterators, LamellarArrayMutIterators,
            private::{InnerIter, Sealed},
        };
        use crate::array::$module::*;
        use crate::array::private::LamellarArrayPrivate;
        use crate::array::r#unsafe::private::UnsafeArrayInner;
        use crate::array::*;
        use crate::array::{ElementArithmeticOps, ElementBitWiseOps, ElementShiftOps};
        use crate::memregion::Dist;

        use self::iterator::IterLockFuture;

        impl<T: Remote> InnerArray for $array<T> {
            fn as_inner(&self) -> &UnsafeArrayInner {
                &self.array.inner
            }
        }

        #[derive(Clone)]
        pub struct $dist_iter<T: Dist> {
            data: $array<T>,
            cur_i: usize,
            end_i: usize,
        }

        impl<T: Dist> InnerIter for $dist_iter<T> {
            fn lock_if_needed(&self, _s: Sealed) -> Option<IterLockFuture> {
                None
            }
            fn iter_clone(&self, _s: Sealed) -> Self {
                $dist_iter {
                    data: self.data.clone(),
                    cur_i: self.cur_i,
                    end_i: self.end_i,
                }
            }
        }

        impl<T: Dist> std::fmt::Debug for $dist_iter<T> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(
                    f,
                    concat!(stringify!($dist_iter), "{{ data.len: {:?}, cur_i: {:?}, end_i: {:?} }}"),
                    self.data.len(),
                    self.cur_i,
                    self.end_i
                )
            }
        }

        #[derive(Clone)]
        pub struct $local_iter<T: Dist> {
            data: $array<T>,
            cur_i: usize,
            end_i: usize,
        }

        impl<T: Dist> InnerIter for $local_iter<T> {
            fn lock_if_needed(&self, _s: Sealed) -> Option<IterLockFuture> {
                None
            }
            fn iter_clone(&self, _s: Sealed) -> Self {
                $local_iter {
                    data: self.data.clone(),
                    cur_i: self.cur_i,
                    end_i: self.end_i,
                }
            }
        }

        impl<T: Dist> std::fmt::Debug for $local_iter<T> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(
                    f,
                    concat!(stringify!($local_iter), "{{ data.len: {:?}, cur_i: {:?}, end_i: {:?} }}"),
                    self.data.len(),
                    self.cur_i,
                    self.end_i
                )
            }
        }


        /// Zero-clone element for the framework iterators over a native or network atomic array.
        ///
        /// Stores a raw pointer into the array's backing memory plus the atomic-type
        /// discriminant (Copy). The iterator keeps its array alive so
        /// the backing memory is valid for the whole iteration.
        #[doc(hidden)]
        pub struct $element<'a, T: Dist> {
            pub(crate) value: *const T,
            pub(crate) orig_t: $kind,
            pub(crate) _marker: std::marker::PhantomData<&'a T>,
        }

        // SAFETY: the element is a pointer to one atomic-typed element plus a `Copy` discriminant; `T: Dist` is
        // `Send + Sync`, and every method touches `*value` only through an atomic operation, so moving it to another
        // thread is sound.
        unsafe impl<T: Dist> Send for $element<'_, T> {}
        // SAFETY: as for `Send`: shared use from several threads only performs atomic operations on `*value`.
        unsafe impl<T: Dist> Sync for $element<'_, T> {}

        impl<'a, T: Dist> $element<'a, T> {
            pub fn load(&self) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_load!($kind, self)
            }
            pub fn store(&self, val: T) {
                $crate::array::iterator::atomic_iteration::ptr_atomic_store!($kind, self, val);
            }
            pub fn swap(&self, val: T) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_swap!($kind, self, val)
            }
            pub fn compare_exchange(&self, old: T, new: T) -> Result<T, T> {
                $crate::array::iterator::atomic_iteration::ptr_atomic_compare_exchange!($kind, self, old, new)
            }
            pub fn compare_exchange_epsilon(&self, old: T, val: T, eps: T) -> Result<T, T> {
                $crate::array::iterator::atomic_iteration::ptr_atomic_compare_exchange_eps!($kind, self, old, val, eps)
            }
        }

        impl<'a, T: Dist + ElementArithmeticOps> $element<'a, T> {
            pub fn fetch_add(&self, val: T) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_fetch_op!($kind, self, fetch_add, val)
            }
            pub fn fetch_sub(&self, val: T) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_fetch_op!($kind, self, fetch_sub, val)
            }
            pub fn fetch_mul(&self, val: T) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_fetch_cas!($kind, self, *, val)
            }
            pub fn fetch_div(&self, val: T) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_fetch_cas!($kind, self, /, val)
            }
            pub fn fetch_rem(&self, val: T) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_fetch_cas!($kind, self, %, val)
            }
        }

        impl<'a, T: Dist + ElementBitWiseOps + 'static> $element<'a, T> {
            pub fn fetch_and(&self, val: T) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_fetch_op!($kind, self, fetch_and, val)
            }
            pub fn fetch_or(&self, val: T) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_fetch_op!($kind, self, fetch_or, val)
            }
            pub fn fetch_xor(&self, val: T) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_fetch_op!($kind, self, fetch_xor, val)
            }
        }

        impl<'a, T: Dist + ElementShiftOps + 'static> $element<'a, T> {
            pub fn fetch_shl(&self, val: T) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_fetch_cas!($kind, self, <<, val)
            }
            pub fn fetch_shr(&self, val: T) -> T {
                $crate::array::iterator::atomic_iteration::ptr_atomic_fetch_cas!($kind, self, >>, val)
            }
        }

        impl<'a, T: Dist + ElementArithmeticOps> AddAssign<T> for $element<'a, T> {
            fn add_assign(&mut self, val: T) {
                self.fetch_add(val);
            }
        }
        impl<'a, T: Dist + ElementArithmeticOps> SubAssign<T> for $element<'a, T> {
            fn sub_assign(&mut self, val: T) {
                self.fetch_sub(val);
            }
        }
        impl<'a, T: Dist + ElementArithmeticOps> MulAssign<T> for $element<'a, T> {
            fn mul_assign(&mut self, val: T) {
                self.fetch_mul(val);
            }
        }
        impl<'a, T: Dist + ElementArithmeticOps> DivAssign<T> for $element<'a, T> {
            fn div_assign(&mut self, val: T) {
                self.fetch_div(val);
            }
        }
        impl<'a, T: Dist + ElementArithmeticOps> RemAssign<T> for $element<'a, T> {
            fn rem_assign(&mut self, val: T) {
                self.fetch_rem(val);
            }
        }
        impl<'a, T: Dist + ElementBitWiseOps> BitAndAssign<T> for $element<'a, T> {
            fn bitand_assign(&mut self, val: T) {
                self.fetch_and(val);
            }
        }
        impl<'a, T: Dist + ElementBitWiseOps> BitOrAssign<T> for $element<'a, T> {
            fn bitor_assign(&mut self, val: T) {
                self.fetch_or(val);
            }
        }
        impl<'a, T: Dist + ElementBitWiseOps> BitXorAssign<T> for $element<'a, T> {
            fn bitxor_assign(&mut self, val: T) {
                self.fetch_xor(val);
            }
        }
        impl<'a, T: Dist + ElementShiftOps> ShlAssign<T> for $element<'a, T> {
            fn shl_assign(&mut self, val: T) {
                self.fetch_shl(val);
            }
        }
        impl<'a, T: Dist + ElementShiftOps> ShrAssign<T> for $element<'a, T> {
            fn shr_assign(&mut self, val: T) {
                self.fetch_shr(val);
            }
        }

        impl<'a, T: Dist + std::fmt::Debug> std::fmt::Debug for $element<'a, T> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{:?}", self.load())
            }
        }

        impl<T: Dist + 'static> DistributedIterator for $dist_iter<T> {
            type Item = $element<'static, T>;
            type Array = $array<T>;
            fn init(&self, start_i: usize, cnt: usize, _s: Sealed) -> Self {
                let max_i = self.data.num_elems_local();
                $dist_iter {
                    data: self.data.clone(),
                    cur_i: std::cmp::min(start_i, max_i),
                    end_i: std::cmp::min(start_i + cnt, max_i),
                }
            }
            fn array(&self) -> Self::Array {
                self.data.clone()
            }
            fn next(&mut self) -> Option<Self::Item> {
                if self.cur_i < self.end_i {
                    let local_i = self.cur_i;
                    self.cur_i += 1;
                    // SAFETY: `local_i < end_i <= num_elems_local()` (`init` clamps the range, and iterators built outside a
                    // consumer have an empty one), so the offset stays inside this PE's local data. The `'static` element
                    // lifetime outlives the array, which only the iterator keeps alive: open finding ARR-1, not covered here.
                    let value = unsafe { self.data.local_as_ptr().add(local_i) };
                    Some($element {
                        value,
                        orig_t: self.data.orig_t,
                        _marker: std::marker::PhantomData,
                    })
                } else {
                    None
                }
            }
            fn elems(&self, in_elems: usize) -> usize {
                in_elems
            }
            fn advance_index(&mut self, count: usize) {
                self.cur_i = std::cmp::min(self.cur_i + count, self.end_i);
            }
        }

        impl<T: Dist + 'static> IndexedDistributedIterator for $dist_iter<T> {
            fn iterator_index(&self, index: usize) -> Option<usize> {
                self.data.subarray_index_from_local(index, 1)
            }
        }

        impl<T: Dist + 'static> LocalIterator for $local_iter<T> {
            type Item = $element<'static, T>;
            type Array = $array<T>;
            fn init(&self, start_i: usize, cnt: usize, _s: Sealed) -> Self {
                let max_i = self.data.num_elems_local();
                $local_iter {
                    data: self.data.clone(),
                    cur_i: std::cmp::min(start_i, max_i),
                    end_i: std::cmp::min(start_i + cnt, max_i),
                }
            }
            fn array(&self) -> Self::Array {
                self.data.clone()
            }
            fn next(&mut self) -> Option<Self::Item> {
                if self.cur_i < self.end_i {
                    let local_i = self.cur_i;
                    self.cur_i += 1;
                    // SAFETY: `local_i < end_i <= num_elems_local()` (`init` clamps the range, and iterators built outside a
                    // consumer have an empty one), so the offset stays inside this PE's local data. The `'static` element
                    // lifetime outlives the array, which only the iterator keeps alive: open finding ARR-1, not covered here.
                    let value = unsafe { self.data.local_as_ptr().add(local_i) };
                    Some($element {
                        value,
                        orig_t: self.data.orig_t,
                        _marker: std::marker::PhantomData,
                    })
                } else {
                    None
                }
            }
            fn elems(&self, in_elems: usize) -> usize {
                in_elems
            }

            fn advance_index(&mut self, count: usize) {
                self.cur_i = std::cmp::min(self.cur_i + count, self.end_i);
            }
        }

        $(crate::array::iterator::atomic_iteration::atomic_array_iteration!(@$indexed_local $local_iter);)?

        impl<T: Dist> LamellarArrayIterators<T> for $array<T> {
            type DistIter = $dist_iter<T>;
            type LocalIter = $local_iter<T>;
            type OnesidedIter = OneSidedIter<T, Self>;
            fn dist_iter(&self) -> Self::DistIter {
                $dist_iter {
                    data: self.clone(),
                    cur_i: 0,
                    end_i: 0,
                }
            }

            fn local_iter(&self) -> Self::LocalIter {
                $local_iter {
                    data: self.clone(),
                    cur_i: 0,
                    end_i: 0,
                }
            }

            fn onesided_iter(&self) -> Self::OnesidedIter {
                OneSidedIter::new(self, 1)
            }

            fn buffered_onesided_iter(&self, buf_size: usize) -> Self::OnesidedIter {
                OneSidedIter::new(self, std::cmp::min(buf_size, self.len()))
            }
        }

        impl<T: Dist> LamellarArrayMutIterators<T> for $array<T> {
            type DistIter = $dist_iter<T>;
            type LocalIter = $local_iter<T>;

            fn dist_iter_mut(&self) -> Self::DistIter {
                $dist_iter {
                    data: self.clone(),
                    cur_i: 0,
                    end_i: 0,
                }
            }

            fn local_iter_mut(&self) -> Self::LocalIter {
                $local_iter {
                    data: self.clone(),
                    cur_i: 0,
                    end_i: 0,
                }
            }
        }

        impl<T: Dist> DistIteratorLauncher for $array<T> {}

        impl<T: Dist> LocalIteratorLauncher for $array<T> {}
    };
    (@indexed_local $local_iter:ident) => {
        impl<T: Dist + 'static> IndexedLocalIterator for $local_iter<T> {
            fn iterator_index(&self, index: usize) -> Option<usize> {
                if index < self.data.num_elems_local() {
                    Some(index)
                } else {
                    None
                }
            }
        }
    };
}
pub(crate) use atomic_array_iteration;
