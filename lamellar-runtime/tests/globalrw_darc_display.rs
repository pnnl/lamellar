// `impl Display for GlobalRwDarc<T>` must take the read lock: formatting while another thread holds
// the write guard waits for the guard to be released and shows the value written under it.
use lamellar::darc::prelude::*;
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn globalrw_display_waits_for_the_write_guard() {
    let world = LamellarWorldBuilder::new().build();
    let darc = GlobalRwDarc::new(&world, 0usize).block().unwrap();
    assert_eq!(format!("{darc}"), "0");

    let (locked_tx, locked_rx) = mpsc::channel();
    let w = darc.clone();
    let writer = std::thread::spawn(move || {
        let mut g = w.write().block();
        *g = 1;
        locked_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        *g = 2;
        drop(g);
    });
    locked_rx.recv().unwrap(); // the writer now holds the write guard
    // Without the lock this would read 1 (or race with the write of 2).
    assert_eq!(format!("{darc}"), "2");
    writer.join().unwrap();
    world.barrier();
}
