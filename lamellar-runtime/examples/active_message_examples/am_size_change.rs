/// ------------Lamellar Example: AM whose serialized size changes while it is sent (BE-AM2)-------------------------
/// The runtime sizes an AM (`serialized_size`) and then serializes it into a record of that size. Each AM here
/// serializes to `first` bytes the first time and to `later` bytes every time after, which is what an AM holding data
/// that another thread mutates looks like. The receiver must get the AM as it serialized at encoding time (`later`
/// bytes), whether the output shrank, grew a little, or grew past the 16 MiB record limit; and the runtime prints its
/// size-changed warning once per AM type on each sending PE. Run with 2 or more PEs.
///
/// Prints `AM_SIZE_CHANGE_OK` on PE 0 when every check passes.
/// -----------------------------------------------------------------------------------------------------------------
use lamellar::active_messaging::prelude::*;
use lamellar::darc::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const FILL: u8 = 0x5a;

/// Serializes as a `Vec<u8>` of `first` bytes on its first serialization and `later` bytes afterwards.
struct Flaky {
    first: usize,
    later: usize,
    calls: AtomicUsize,
    received: Vec<u8>,
}

impl Flaky {
    fn new(first: usize, later: usize) -> Self {
        Flaky {
            first,
            later,
            calls: AtomicUsize::new(0),
            received: vec![],
        }
    }
}

impl Clone for Flaky {
    fn clone(&self) -> Self {
        Flaky::new(self.first, self.later)
    }
}

impl std::fmt::Debug for Flaky {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Flaky({} -> {})", self.first, self.later)
    }
}

impl serde::Serialize for Flaky {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let n = if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
            self.first
        } else {
            self.later
        };
        s.serialize_bytes(&vec![FILL; n])
    }
}

impl<'de> serde::Deserialize<'de> for Flaky {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let received: serde_bytes_buf::Buf = serde::Deserialize::deserialize(d)?;
        Ok(Flaky {
            first: 0,
            later: 0,
            calls: AtomicUsize::new(0),
            received: received.0,
        })
    }
}

// Minimal `Vec<u8>` visitor for `serialize_bytes` (avoids a serde_bytes dependency).
mod serde_bytes_buf {
    pub struct Buf(pub Vec<u8>);
    impl<'de> serde::Deserialize<'de> for Buf {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = Buf;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("bytes")
                }
                fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Buf, E> {
                    Ok(Buf(v.to_vec()))
                }
                fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Buf, E> {
                    Ok(Buf(v))
                }
            }
            d.deserialize_bytes(V)
        }
    }
}

fn check(data: &[u8]) -> usize {
    assert!(data.iter().all(|b| *b == FILL), "payload corrupted");
    data.len()
}

#[lamellar::AmData(Clone, Debug)]
struct ShrinkAm {
    tag: usize,
    data: Flaky,
}
#[lamellar::am]
impl LamellarAM for ShrinkAm {
    async fn exec(&self) -> (usize, usize) {
        (self.tag, check(&self.data.received))
    }
}

#[lamellar::AmData(Clone, Debug)]
struct GrowAm {
    tag: usize,
    data: Flaky,
    counter: Darc<AtomicUsize>,
}
#[lamellar::am]
impl LamellarAM for GrowAm {
    async fn exec(&self) -> (usize, usize) {
        self.counter.fetch_add(1, Ordering::SeqCst);
        (self.tag, check(&self.data.received))
    }
}

#[lamellar::AmData(Clone, Debug)]
struct HugeGrowAm {
    tag: usize,
    data: Flaky,
}
#[lamellar::am]
impl LamellarAM for HugeGrowAm {
    async fn exec(&self) -> (usize, usize) {
        (self.tag, check(&self.data.received))
    }
}

const REPS: usize = 20;

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    assert!(num_pes >= 2, "run with 2 or more PEs");
    let dst = (my_pe + 1) % num_pes;
    let counter = Darc::new(&world, AtomicUsize::new(0)).block().unwrap();
    world.barrier();

    // shrinking output: sized at 200 bytes, encoded at 16
    let reqs: Vec<_> = (0..REPS)
        .map(|tag| {
            world
                .exec_am_pe(
                    dst,
                    ShrinkAm {
                        tag,
                        data: Flaky::new(200, 16),
                    },
                )
                .spawn()
        })
        .collect();
    for (tag, r) in reqs.into_iter().enumerate() {
        assert_eq!(r.block(), (tag, 16), "ShrinkAm");
    }
    // growing output: sized at 16 bytes, encoded at 200 (outgrows its record slot)
    let reqs: Vec<_> = (0..REPS)
        .map(|tag| {
            world
                .exec_am_pe(
                    dst,
                    GrowAm {
                        tag,
                        data: Flaky::new(16, 200),
                        counter: counter.clone(),
                    },
                )
                .spawn()
        })
        .collect();
    for (tag, r) in reqs.into_iter().enumerate() {
        assert_eq!(r.block(), (tag, 200), "GrowAm");
    }
    // growing past the 16 MiB record body limit: sent on the serde path instead
    let huge = (1 << 24) + 1024;
    let r = world
        .exec_am_pe(
            dst,
            HugeGrowAm {
                tag: 7,
                data: Flaky::new(16, huge),
            },
        )
        .block();
    assert_eq!(r, (7, huge), "HugeGrowAm");

    world.wait_all();
    world.barrier();
    assert_eq!(counter.load(Ordering::SeqCst), REPS, "GrowAm count");
    world.barrier();
    if my_pe == 0 {
        println!("AM_SIZE_CHANGE_OK");
    }
}
