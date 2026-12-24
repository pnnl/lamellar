---
title: Rust for HPC programmers
parent: Tutorials
nav_order: 1
---

# Rust for HPC programmers
{: .no_toc }

Based on the April 2025 tutorial by Ryan D. Friese (PNNL); updated for Lamellar 0.9.2.
{: .fs-5 .fw-300 }

This page covers the parts of Rust you need before reading Lamellar code. It assumes you know C, C++ or
Python. The [Rust book](https://doc.rust-lang.org/book/) covers everything here in more depth. Every example
on this page builds with stable Rust (edition 2024), and the ones marked as errors fail with the error shown.

1. TOC
{:toc}

---

## Why Rust

Rust is a systems programming language and an alternative to C and C++. It started at Mozilla in 2006, and
Rust 1.0 came out in 2015. Since then a new stable release has come out every six weeks, without breaking
existing code. The language is now developed under the [Rust Foundation](https://foundation.rust-lang.org/) and
used in production by many large software companies. Its goals are:

- **Performance:** no garbage collector and no language runtime. Abstractions such as iterators, closures and
  generics compile down to the code you would have written by hand.
- **Reliability:** memory safety and thread safety, checked by the compiler.
- **Productivity:** one build tool and package manager (Cargo), and compiler messages that explain the problem
  and often suggest the fix.

Memory safety is the main reason Rust gets attention outside systems programming. Microsoft and Google have
each reported that about 70% of their serious security vulnerabilities are memory-safety bugs, and US government
agencies now recommend moving to memory-safe languages. Several entries of the
[2023 CWE Top 25](https://cwe.mitre.org/top25/) list of software weaknesses are ruled out, or caught at run time,
in safe Rust:

| Rank | CWE | Weakness | In safe Rust |
|---|---|---|---|
| 1 | CWE-787 | Out-of-bounds write | Indexing is bounds-checked; an out-of-range index panics |
| 4 | CWE-416 | Use after free | Ruled out by ownership and borrowing, at compile time |
| 7 | CWE-125 | Out-of-bounds read | Bounds-checked, as for writes |
| 12 | CWE-476 | NULL pointer dereference | References are never null; a value that may be absent is an `Option<T>` |
| 14 | CWE-190 | Integer overflow or wraparound | Panics in debug builds; wrapping, checked and saturating arithmetic are explicit methods |
| 17 | CWE-119 | Improper restriction of operations within the bounds of a memory buffer | Slices carry their length |
| 21 | CWE-362 | Race condition | Data races are compile-time errors (`Send` and `Sync`, below); higher-level races are still possible |

Code inside an `unsafe` block can opt out of these checks, for example to call C. Keep such code small and
wrap it in a safe API, as Lamellar does for its network layers.

## The type system

Rust is strongly and statically typed, with type inference: you write the types of function signatures and
structs, and the compiler infers most local variables. There are no implicit numeric conversions; write
`x as f64` or `u32::try_from(x)`.

| Rust | C++ | Python |
|---|---|---|
| `i8`, `i16`, `i32`, `i64`, `isize` | `int8_t` ... `int64_t`, `ptrdiff_t` | `int` |
| `u8`, `u16`, `u32`, `u64`, `usize` | `uint8_t` ... `uint64_t`, `size_t` | `int` |
| `f32`, `f64` | `float`, `double` | `float` (64-bit) |
| `bool` | `bool` | `bool` |
| `char` (a Unicode scalar value, 4 bytes) | `char32_t` | `str` of length 1 |
| `struct` | `struct` | `dataclass` |
| `struct` + `impl` blocks + traits | `class` | `class` |
| `enum` without data | `enum class` | `enum.Enum` |
| `enum` with data in its variants | `std::variant` (a tagged union) | - |
| `[T; N]` | `std::array<T, N>`, `T foo[N]` | - |
| `Vec<T>` | `std::vector<T>` | `list` |
| `&[T]` (a slice) | `std::span<T>` | `memoryview` |
| `String` | `std::string` | `str` |
| `&str` (a string slice) | `std::string_view`, `const char*` | `str` |
| `*const T`, `*mut T` (raw pointers) | `const T*`, `T*` | - |
| `Box<T>`, `Rc<T>`, `Arc<T>` (smart pointers) | `std::unique_ptr`, `std::shared_ptr` | - |

## Ownership and borrowing

Every value has one owner. When the owner goes out of scope, the value is dropped and its resources are freed;
there is no garbage collector and no `free`. Assigning a value, or passing it to a function by value, moves
ownership, unless the type is `Copy` (numbers, `bool`, `char`, and types built only from them).

Other code accesses a value by borrowing a reference (`&`). At any time a value can have **either one mutable
reference or any number of immutable references**, never both. The compiler (the *borrow checker*) enforces
this, so a reference can never outlive its value, and data cannot be changed while someone else reads it.

| | Rust | C++ | Python |
|---|---|---|---|
| Immutable reference | `&T` | `const T&` | - |
| Mutable reference | `&mut T` | `T&` | - |
| Immutable raw pointer | `*const T` | `const T*` | - |
| Mutable raw pointer | `*mut T` | `T*` | - |
| Unique ownership | `Box<T>` | `std::unique_ptr<T>` | - |
| Shared ownership, one thread | `Rc<T>` | `std::shared_ptr<T>` | every object |
| Shared ownership, thread safe | `Arc<T>` | `std::shared_ptr<T>` | every object |
| Weak reference | `Weak<T>` | `std::weak_ptr<T>` | `weakref.ref` |
| Memory management | automatic: borrow checking at compile time, reference counting at run time | manual, or reference counting | garbage collection and reference counting |

`Rc` counts references without atomics and cannot be sent to another thread; `Arc` uses atomic counts. (C++'s
`std::shared_ptr` always counts atomically.)

## Reading compiler errors

The compiler catches many bugs that would be crashes or silent corruption in C or C++. Its messages point at
the cause and often suggest a fix. Here ownership moves from `s1` to `s2`, so `s1` can no longer be used:

```rust
fn main() {
    let s1 = String::from("Hello"); // s1 owns the String
    let s2 = s1; // ownership moves to s2
    println!("{s1}"); // ERROR: s1 no longer owns the string
}
```

```text
error[E0382]: borrow of moved value: `s1`
 --> src/main.rs:4:16
  |
2 |     let s1 = String::from("Hello"); // s1 owns the String
  |         -- move occurs because `s1` has type `String`, which does not implement the `Copy` trait
3 |     let s2 = s1; // ownership moves to s2
  |              -- value moved here
4 |     println!("{s1}"); // ERROR: s1 no longer owns the string
  |                ^^ value borrowed here after move
  |
help: consider cloning the value if the performance cost is acceptable
  |
3 |     let s2 = s1.clone(); // ownership moves to s2
  |                ++++++++
```

Borrow instead (`let s2 = &s1;`), or take the compiler's advice and clone. The borrowing rule produces a
similar error when a vector is changed while a reference into it is live (a `push` may reallocate it, which
would leave the reference dangling in C++):

```rust
fn main() {
    let mut v = vec![1, 2, 3];
    let first = &v[0]; // immutable borrow
    v.push(4); // ERROR: mutable borrow while `first` is still in use
    println!("{first}");
}
```

```text
error[E0502]: cannot borrow `v` as mutable because it is also borrowed as immutable
```

`rustc --explain E0502` prints a longer explanation of any error code.

## Traits

A trait defines shared behavior: a set of methods that a type implements, much like an interface in Java or
Go. Traits can provide default implementations of methods. Many types implement the same trait; for example,
`String` and `i64` both implement `Display`, which `println!("{}")` uses.

Rust prefers composition to inheritance: a struct can implement any number of traits, but cannot inherit from
another struct. Traits also bound generic code (next section).

```rust
trait Describe {
    fn describe(&self) -> String;
    fn shout(&self) -> String {
        // default implementation, built on the required method
        self.describe().to_uppercase()
    }
}

impl Describe for i32 {
    fn describe(&self) -> String {
        format!("I'm an i32: {self}")
    }
}

impl Describe for String {
    fn describe(&self) -> String {
        format!("I'm a String: {self}")
    }
}

fn main() {
    println!("{}", 7.describe()); // I'm an i32: 7
    println!("{}", String::from("hi").shout()); // I'M A STRING: HI
}
```

## Generics

Generics let one definition work for many types without losing type safety. They are resolved at compile time
(*monomorphization*): the compiler generates a copy for each concrete type used, as C++ templates do. Unlike
C++ templates, the requirements on a type parameter are stated up front as **trait bounds**, and checked where
the generic is defined and where it is used.

```rust
use std::fmt::Display;

struct Pair<T> {
    first: T,
    second: T,
}

enum Either<L, R> {
    Left(L),
    Right(R),
}

fn make_pair<T>(first: T, second: T) -> Pair<T> {
    Pair { first, second }
}

fn print_pair<T: Display>(p: Pair<T>) {
    println!("First: {} Second: {}", p.first, p.second);
}

fn main() {
    let i32_pair: Pair<i32> = make_pair(0, 1);
    let str_pair = make_pair::<&str>("1st", "2nd");
    let either_pair = make_pair(Either::<&str, i32>::Right(10), Either::Left("Ten"));
    print_pair(i32_pair);
    print_pair(str_pair);
    print_pair(either_pair); // ERROR: Either does not implement Display
}
```

```text
error[E0277]: `Either<&str, i32>` doesn't implement `std::fmt::Display`
```

Without the last call, the program prints `First: 0 Second: 1` and `First: 1st Second: 2nd`.

## Associated types

When a trait is generic over some internal type, every user of the trait has to name that type, even when it
is determined by the implementing type. An **associated type** lets each implementation fix the type once.
Compare the bounds on `talk` and `talk2`:

```rust
use std::fmt::Display;

struct Cat;
struct Dog;

// Generic trait: every caller has to name the output type
trait Animal<T: Display> {
    fn make_sound(&self) -> T;
}
impl Animal<String> for Dog {
    fn make_sound(&self) -> String {
        String::from("woof!")
    }
}
impl Animal<&'static str> for Cat {
    fn make_sound(&self) -> &'static str {
        "meow!"
    }
}
fn talk<A: Animal<C>, B: Animal<D>, C: Display, D: Display>(animal1: &A, animal2: &B) {
    println!("Animal 1 says {}", animal1.make_sound());
    println!("Animal 2 says {}", animal2.make_sound());
}

// Associated type: each implementor fixes its output type once
trait Animal2 {
    type T: Display;
    fn make_sound(&self) -> Self::T;
}
impl Animal2 for Dog {
    type T = String;
    fn make_sound(&self) -> Self::T {
        String::from("woof!")
    }
}
impl Animal2 for Cat {
    type T = &'static str;
    fn make_sound(&self) -> Self::T {
        "meow!"
    }
}
fn talk2<A: Animal2, B: Animal2>(animal1: &A, animal2: &B) {
    println!("Animal 1 says {}", animal1.make_sound());
    println!("Animal 2 says {}", animal2.make_sound());
}

fn main() {
    talk(&Dog, &Cat);
    talk2(&Dog, &Cat);
}
```

The standard library uses this pattern throughout: `Iterator` has `type Item`, and `Future` has
`type Output`. Lamellar's active messages declare their return type the same way.

## Enums

Rust enums are algebraic data types (sum types), as in functional languages: each variant can carry its own
data. A `match` must handle every variant, or end with a catch-all `_` arm, so adding a variant makes the
compiler point at every `match` that needs updating.

```rust
#[derive(Debug)]
enum Ops {
    Load,
    Store(f32),
    FetchMulAdd(f32, f32),
    Print,
    Nop,
}

fn apply_op(val: &mut f32, op: Ops) -> Option<f32> {
    match op {
        Ops::Load => Some(*val),
        Ops::Store(v) => {
            *val = v;
            None
        }
        Ops::FetchMulAdd(v1, v2) => {
            let old = *val;
            *val = *val * v1 + v2;
            Some(old)
        }
        // catch-all arm for the remaining variants
        _ => {
            println!("Op {op:?} unimplemented");
            None
        }
    }
}

fn main() {
    let mut val = 0.0;
    apply_op(&mut val, Ops::Store(2.0));
    let old = apply_op(&mut val, Ops::FetchMulAdd(8.0, 2.0)).unwrap();
    let new = apply_op(&mut val, Ops::Load);
    println!("old: {old} new: {new:?}");
    apply_op(&mut val, Ops::Print);
    apply_op(&mut val, Ops::Nop);
}
```

```text
old: 2 new: Some(18.0)
Op Print unimplemented
Op Nop unimplemented
```

`Option<T>` (`Some(T)` or `None`) is an ordinary enum from the standard library, and so is `Result`, below.

## Error handling

Functions that can fail return `Result<T, E>`, an enum with the variants `Ok(T)` and `Err(E)`. Rust makes you
handle the error, or at least acknowledge explicitly that you are not handling it:

```rust
use std::fs::File;
use std::io::{self, Read};

// `?` returns the error to the caller instead of panicking
fn read_config(path: &str) -> Result<String, io::Error> {
    let mut s = String::new();
    File::open(path)?.read_to_string(&mut s)?;
    Ok(s)
}

fn main() {
    // best: handle the error, or recover from it
    let text = match read_config("hello.txt") {
        Ok(text) => text,
        Err(error) => {
            eprintln!("could not read hello.txt ({error}); using the default");
            String::from("default")
        }
    };
    println!("{text}");

    // minimum: f.unwrap() panics with a generic message if the file is missing
    // better:  f.expect("hello.txt should exist") panics with your message
    let _f: Option<File> = File::open("hello.txt").ok();
}
```

A *panic* is for bugs and unrecoverable states: it unwinds the thread and, in a Lamellar program, ends the
whole job by default.

## Concurrency

Rust supports several forms of concurrency:

- **OS threads** (`std::thread`), like pthreads. Scoped threads (`std::thread::scope`) may borrow from the
  enclosing stack frame.
- **Message passing** over channels (`std::sync::mpsc`), as in Go: sending a value moves its ownership to the
  receiver.
- **Shared state** through smart pointers and locks: `Arc<T>` gives shared ownership across threads (the value
  is freed when the last reference goes), and `Mutex<T>` or `RwLock<T>` controls mutation. Atomic types are in
  `std::sync::atomic`.
- **async/await**: the `Future` trait and the `async`/`.await` syntax are part of the language, somewhat like
  user-level (green) threads. An executor that runs the futures comes from a library; Lamellar has its own.

Two marker traits make this safe, and are why data races are compile-time errors:

- `Send`: a value of the type can be moved to another thread.
- `Sync`: a value of the type can be shared (`&T`) between threads.

The compiler implements both automatically for types built from `Send`/`Sync` parts. Implementing them by
hand requires `unsafe`: you promise the compiler that the type really is thread safe.

```rust
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

fn main() {
    // shared ownership (Arc) + controlled mutation (Mutex)
    let counter = Arc::new(Mutex::new(0));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let counter = Arc::clone(&counter);
            thread::spawn(move || *counter.lock().unwrap() += 1)
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    println!("counter = {}", *counter.lock().unwrap()); // counter = 4

    // message passing: ownership of each value moves from sender to receiver
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for i in 0..3 {
            tx.send(i).unwrap();
        }
    });
    let received: Vec<i32> = rx.iter().collect();
    println!("received {received:?}"); // received [0, 1, 2]

    // scoped threads may borrow from the enclosing stack frame
    let data = vec![1, 2, 3, 4];
    let total: i32 = thread::scope(|s| {
        let (a, b) = data.split_at(2);
        let left = s.spawn(|| a.iter().sum::<i32>());
        let right = s.spawn(|| b.iter().sum::<i32>());
        left.join().unwrap() + right.join().unwrap()
    });
    println!("total = {total}"); // total = 10
}
```

## Cargo

Cargo is Rust's build tool and package manager. Rust libraries are called **crates**, and
[crates.io](https://crates.io) is the community registry; Lamellar is published there as
[`lamellar`](https://crates.io/crates/lamellar).

- **Dependencies:** list them in `Cargo.toml` (`cargo add lamellar`); Cargo downloads, resolves and builds them,
  and records the exact versions in `Cargo.lock`.
- **Lifecycle:** `cargo build` (debug) and `cargo build --release`, `cargo run`, `cargo test`, `cargo bench`,
  `cargo doc`, `cargo publish`.
- **One layout for every project:** `src/main.rs` or `src/lib.rs`, `examples/`, `tests/`, `benches/`; several
  crates can share one build as a workspace.
- **Foreign code:** a `build.rs` script can compile C or C++ (the [`cc`](https://crates.io/crates/cc) crate)
  and generate Rust bindings to C headers ([`bindgen`](https://crates.io/crates/bindgen)). Lamellar builds its
  network libraries this way.

Next: [Lamellar in one sitting](lamellar-intro.md).
