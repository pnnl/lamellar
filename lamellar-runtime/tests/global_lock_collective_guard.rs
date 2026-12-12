//! A collective issued through a `GlobalLockCollectiveMutLocalData` guard keeps the collective write lock held
//! until its handle completes, even if the guard binding is dropped first. Before this, the handle only held an
//! array clone, so dropping the guard released the lock while the collective was still pending.
//! One PE on the shmem backend, no launcher: `cargo test --test global_lock_collective_guard`.
//!
//! `usize` takes the backend's native collective path, `u128` (no native atomic) the put/get ("Manual") path; both
//! are checked.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use lamellar::array::prelude::*;

fn world() -> &'static LamellarWorld {
    // Kept in a static so it is never dropped: on a failure a still-held lock would block the world's drop and turn
    // the failure into a hang.
    static WORLD: OnceLock<LamellarWorld> = OnceLock::new();
    WORLD.get_or_init(|| {
        // SAFETY: set before the world (and any runtime thread) exists; libtest's threads do not read it.
        unsafe { std::env::set_var("LAMELLAR_PANIC_ABORT", "0") };
        LamellarWorldBuilder::new()
            .with_lamellae(lamellar::Backend::Shmem)
            .build()
    })
}

// Spawns a task that takes the read lock and sets the returned flag once it has it.
fn spawn_reader<T: Dist>(array: &GlobalLockArray<T>) -> (Arc<AtomicBool>, LamellarTask<()>) {
    let acquired = Arc::new(AtomicBool::new(false));
    let flag = acquired.clone();
    let array = array.clone();
    let task = world().spawn(async move {
        let _read = array.read_lock().await;
        flag.store(true, Ordering::SeqCst);
    });
    (acquired, task)
}

fn becomes_true(flag: &AtomicBool, limit: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if flag.load(Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    flag.load(Ordering::SeqCst)
}

fn pending_handle_holds_lock<T>(one: T)
where
    T: Dist + ArrayOps + ElementArithmeticOps + Default + PartialEq + std::fmt::Debug,
{
    let array = GlobalLockArray::<T>::new(world(), 4, Distribution::Block).block();
    array.dist_iter_mut().for_each(move |e| *e = one).block();

    let guard = array.collective_write_local_data().block();
    let handle = guard.sum_all(0, 4);
    drop(guard);

    let (acquired, reader) = spawn_reader(&array);
    assert!(
        !becomes_true(&acquired, Duration::from_millis(500)),
        "the read lock was granted while a collective issued under the write guard was still pending"
    );

    assert_eq!(handle.block(), vec![one; 4]);
    assert!(
        becomes_true(&acquired, Duration::from_secs(60)),
        "the lock was not released after the collective completed"
    );
    reader.block();
}

fn spawned_collective_releases_lock_when_done() {
    let array = GlobalLockArray::<usize>::new(world(), 4, Distribution::Block).block();
    array.dist_iter_mut().for_each(|e| *e = 2).block();
    let guard = array.collective_write_local_data().block();
    let task = guard.sum_all(0, 4).spawn();
    drop(guard);
    assert_eq!(task.block(), vec![2usize; 4]);

    let (acquired, reader) = spawn_reader(&array);
    assert!(
        becomes_true(&acquired, Duration::from_secs(60)),
        "the lock was not released after a spawned collective completed"
    );
    reader.block();
}

// One #[test], so the cases run one after another on the single world.
#[test]
fn collective_handle_keeps_global_lock_held() {
    pending_handle_holds_lock::<usize>(1);
    pending_handle_holds_lock::<u128>(1);
    spawned_collective_releases_lock_when_done();
}
