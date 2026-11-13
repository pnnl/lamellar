//! The same macro invocations compile as both edition 2021 and edition 2024.
#![allow(dead_code)]

use lamellar::active_messaging::prelude::*;

#[AmData(Clone, Debug, AmGroup)]
struct ReturnValue {
    value: usize,
    pair: (usize, usize),
    bytes: [u8; 4],
}

#[lamellar::am(AmGroup)]
impl LamellarAM for ReturnValue {
    async fn exec(&self) -> usize {
        self.value + self.pair.0 + usize::from(self.bytes[0])
    }
}

#[AmData(Clone, Debug, AmGroup)]
struct ReturnAm {
    value: usize,
}

#[lamellar::am(return_am = "ReturnValue -> usize", AmGroup)]
impl LamellarAM for ReturnAm {
    async fn exec(&self) -> ReturnValue {
        ReturnValue {
            value: self.value,
            pair: (0, 0),
            bytes: [0; 4],
        }
    }
}

#[AmData(Clone, Debug, AmGroup)]
struct NoReturn {
    value: usize,
}

#[lamellar::am(AmGroup)]
impl LamellarAM for NoReturn {
    async fn exec(&self) {
        std::hint::black_box(self.value);
    }
}

#[AmLocalData(Clone)]
struct LocalOnly {
    value: std::sync::Arc<usize>,
}

#[lamellar::local_am]
impl LamellarAM for LocalOnly {
    async fn exec(&self) -> usize {
        *self.value
    }
}

#[AmData(Pod, Clone, Debug)]
struct PodMessage {
    value: u64,
}

#[lamellar::am(Pod)]
impl LamellarAM for PodMessage {
    async fn exec(self) {}
}

#[lamellar::AmData(Default, Debug, PartialEq, ArrayOps)]
struct ArrayValue {
    value: usize,
}

lamellar::register_reduction!(edition_min, |a, b| if a < b { a } else { b }, usize);

pub fn typecheck_groups(world: &lamellar::LamellarWorld) {
    let _ = lamellar::typed_am_group!(ReturnValue, world);
    let _ = lamellar::typed_am_group!(ReturnAm, world);
    let _ = lamellar::typed_am_group!(NoReturn, world);
}

#[test]
fn pod_message_round_trip() {
    use lamellar::active_messaging::LamellarSerde;

    let original = PodMessage { value: 42 };
    let bytes = original.serialize();
    let decoded = <PodMessage as lamellar::TryFromBytes>::try_read_from_bytes(&bytes)
        .ok()
        .expect("POD message should decode");
    assert_eq!(decoded.value, original.value);
}

#[test]
fn custom_reduction_is_registered() {
    let reduction = lamellar::inventory::iter::<lamellar::array::ReduceKey>
        .into_iter()
        .find(|entry| entry.name == "edition_min")
        .expect("custom reduction should register via generated code");
    assert_eq!((reduction.id)(), std::any::TypeId::of::<usize>());
    let _ = reduction.generate;
}
