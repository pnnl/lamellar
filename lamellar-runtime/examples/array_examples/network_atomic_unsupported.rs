/// An operation with no device atomic and no compare-and-swap emulation cannot be done coherently, so on a backend with
/// device-only atomics `NetworkAtomicArray` panics when the operation is issued, on the calling PE, instead of inside an
/// active message on the owner. The UCX backends over InfiniBand have no atomics (and no compare-and-swap) for 8-bit
/// elements, so a `NetworkAtomicArray<u8>` multiply panics there. On backends whose atomics are CPU-coherent the same
/// operation just works.
///
/// Expected: exit status 0 and `PASSED` everywhere except the UCX backends, where the process panics with a message
/// that names the lamellae, the operation and the element type.
use lamellar::array::prelude::*;

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let array =
        NetworkAtomicArray::<u8>::new(&world, world.num_pes() * 4, Distribution::Block).block();
    if world.my_pe() == 0 {
        array.print_network_atomic_avail();
    }
    array.barrier();
    // a 3 PE (or more) run stays inside u8: every PE multiplies element 0 by 1
    array.blocking_mul(0, 1);
    array.barrier();
    println!(
        "PE {}: network_atomic_unsupported PASSED (the operation was accepted)",
        world.my_pe()
    );
}
