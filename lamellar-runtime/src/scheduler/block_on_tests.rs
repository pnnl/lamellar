//! BE-SCHED1 unit tests for `block_on` on the `lamellar` work-stealing and `single_thread` executors (see
//! `scheduler::block_on`): a non-`Send` future stays on the calling thread, nested `block_on`, `block_on` from inside
//! a worker task, a panic inside the future propagates, and a panic that unwinds out of the wait loop while the
//! future is live ends the process (child process; no world here, so it aborts; the world case, exit 101, is in
//! `tests/panic_recovery.rs`).
//!
//! The executors are built directly (no world, no lamellae), with the work-stealing executor's workers stopped at the
//! end of each test. Serial: each work-stealing executor busy-polls its worker threads.

use super::single_thread::SingleThread;
use super::work_stealing::WorkStealing;
use super::{Executor, LamellarExecutor, SchedulerStatus};
use serial_test::serial;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::thread::{self, ThreadId};
use std::time::Duration;

/// Awaits per test: Fable saw 64% of resumptions on another thread with the old `block_on`, so a few thousand
/// awaits that complete on workers make a wrong thread near certain.
const AWAITS: usize = 2_000;

struct Ws {
    exec: Arc<Executor>,
    status: Arc<AtomicU8>,
}

impl Ws {
    fn new(threads: usize) -> Ws {
        let status = Arc::new(AtomicU8::new(SchedulerStatus::Active as u8));
        let panic = Arc::new(AtomicU8::new(0));
        let ws = WorkStealing::new(threads, status.clone(), panic, 0);
        Ws {
            exec: Arc::new(Executor::WorkStealing(ws)),
            status,
        }
    }
}

impl Drop for Ws {
    fn drop(&mut self) {
        // stop the workers (they leave once the queues are empty) and wait for them
        self.status
            .store(SchedulerStatus::Finished as u8, Ordering::SeqCst);
        self.exec.shutdown();
    }
}

fn single() -> Arc<Executor> {
    Arc::new(Executor::SingleThread(SingleThread::new(0)))
}

/// A future that is not `Send` (it holds an `Rc` and a `RefCell` borrow across awaits) and borrows `log` from the
/// caller. Each await is a task spawned on `exec`, so on the work-stealing executor most of them complete, and wake
/// the future, on a worker thread. Returns how many resumptions ran on a thread other than `me`.
// holding the borrow across awaits is the point: it makes the future non-`Send`
#[allow(clippy::await_holding_refcell_ref)]
async fn non_send_body(exec: Arc<Executor>, me: ThreadId, log: &RefCell<Vec<usize>>) -> usize {
    let rc = Rc::new(Cell::new(0usize));
    let mut wrong = 0;
    let mut borrow = log.borrow_mut();
    for i in 0..AWAITS {
        let t = exec.spawn_task(
            async move {
                // a little work so the task often finishes on a worker
                std::hint::black_box((0..64).fold(i, |a, b| a.wrapping_add(b)))
            },
            exec.clone(),
        );
        let v = t.await;
        if thread::current().id() != me {
            wrong += 1;
        }
        rc.set(rc.get() + 1);
        borrow.push(v);
    }
    assert_eq!(rc.get(), AWAITS);
    wrong
}

#[test]
#[serial]
fn ws_non_send_future_stays_on_calling_thread() {
    let ws = Ws::new(4);
    let me = thread::current().id();
    let log = RefCell::new(Vec::new());
    let wrong = ws.exec.block_on(non_send_body(ws.exec.clone(), me, &log));
    assert_eq!(
        wrong, 0,
        "{wrong} of {AWAITS} resumptions of a non-Send block_on future ran on another thread"
    );
    assert_eq!(log.borrow().len(), AWAITS);
}

#[test]
#[serial]
fn ws_nested_block_on_stays_on_calling_thread() {
    let ws = Ws::new(4);
    let me = thread::current().id();
    let exec = ws.exec.clone();
    let log = RefCell::new(Vec::new());
    let wrong = ws.exec.block_on(async {
        let outer = Rc::new(Cell::new(0usize));
        let mut wrong = 0;
        for _ in 0..4 {
            // a block_on inside a block_on future, itself with a non-Send body and a third level inside
            let e2 = exec.clone();
            wrong += exec.block_on(async {
                let inner = e2.block_on(non_send_body(e2.clone(), me, &log));
                inner + non_send_body(e2.clone(), me, &log).await
            });
            let t = exec.spawn_task(async { 1usize }, exec.clone());
            outer.set(outer.get() + t.await);
            if thread::current().id() != me {
                wrong += 1;
            }
        }
        assert_eq!(outer.get(), 4);
        wrong
    });
    assert_eq!(wrong, 0, "{wrong} nested resumptions ran on another thread");
    assert_eq!(log.borrow().len(), 8 * AWAITS);
}

#[test]
#[serial]
fn ws_block_on_from_a_worker_task() {
    let ws = Ws::new(4);
    let (tx, rx) = std::sync::mpsc::channel();
    let exec = ws.exec.clone();
    // thread injector 1 is drained only by the first worker thread, so this task runs on a worker
    ws.exec.submit_task_thread(
        async move {
            let me = thread::current().id();
            let name = thread::current().name().map(str::to_string);
            let log = RefCell::new(Vec::new());
            let wrong = exec.block_on(non_send_body(exec.clone(), me, &log));
            let _ = tx.send((name, wrong, log.into_inner().len()));
        },
        1,
    );
    let (name, wrong, n) = rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the worker task's block_on finished");
    assert_eq!(name.as_deref(), Some("worker_thread"));
    assert_eq!(wrong, 0, "{wrong} resumptions left the worker thread");
    assert_eq!(n, AWAITS);
}

fn panic_message(e: Box<dyn std::any::Any + Send>) -> String {
    e.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| e.downcast_ref::<String>().cloned())
        .unwrap_or_default()
}

/// A panic inside the `block_on` future (before its first await, after awaits, and in a nested `block_on`) reaches
/// the caller; the executor still works afterwards.
fn panic_in_future_propagates(exec: &Arc<Executor>) {
    let e = exec.clone();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        e.block_on(async {
            panic!("be-sched1 test: immediate");
        })
    }));
    assert_eq!(panic_message(r.unwrap_err()), "be-sched1 test: immediate");

    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        e.block_on(async {
            let local = Rc::new(5usize);
            for _ in 0..100 {
                e.spawn_task(async {}, e.clone()).await;
            }
            if *local == 5 {
                panic!("be-sched1 test: after awaits");
            }
        })
    }));
    assert_eq!(
        panic_message(r.unwrap_err()),
        "be-sched1 test: after awaits"
    );

    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        e.block_on(async {
            e.spawn_task(async {}, e.clone()).await;
            e.block_on(async {
                e.spawn_task(async {}, e.clone()).await;
                panic!("be-sched1 test: nested");
            })
        })
    }));
    assert_eq!(panic_message(r.unwrap_err()), "be-sched1 test: nested");

    // still usable
    let v = exec.block_on(async { exec.spawn_task(async { 7usize }, exec.clone()).await });
    assert_eq!(v, 7);
}

#[test]
#[serial]
fn ws_panic_in_future_propagates() {
    let ws = Ws::new(4);
    panic_in_future_propagates(&ws.exec);
}

#[test]
#[serial]
fn single_thread_panic_in_future_propagates() {
    panic_in_future_propagates(&single());
}

#[test]
#[serial]
fn single_thread_nested_block_on() {
    let exec = single();
    let me = thread::current().id();
    let log = RefCell::new(Vec::new());
    let e = exec.clone();
    let wrong = exec.block_on(async {
        let w = e.block_on(non_send_body(e.clone(), me, &log));
        w + non_send_body(e.clone(), me, &log).await
    });
    assert_eq!(wrong, 0);
    assert_eq!(log.borrow().len(), 2 * AWAITS);
}

/// GRWD-T1: a `block_on` future that waits by yielding (`yield_now` in a loop, as the darc conversions do) for a task
/// queued on the same single-thread executor must let that task run. Before the fix the wait loop re-ran the
/// yielding future at once and never helped, so with one thread nothing ran the task and this hung. Run on a
/// separate thread so a hang fails the test (after 30 s) instead of hanging it.
#[test]
#[serial]
fn single_thread_yielding_future_lets_queued_tasks_run() {
    let exec = single();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for _ in 0..100 {
            let flag = Arc::new(AtomicU8::new(0));
            let f = flag.clone();
            exec.submit_task(async move { f.store(1, Ordering::SeqCst) });
            exec.block_on(async {
                while flag.load(Ordering::SeqCst) == 0 {
                    crate::utils::yield_now().await;
                }
            });
        }
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(30))
        .expect("a yielding block_on future starved a task queued on the single-thread executor");
}

/// The same on the work-stealing executor, with the task on the main thread's own queue (thread injector 0, which
/// only a thread that helps in `block_on` or `wait_all` drains).
#[test]
#[serial]
fn ws_yielding_future_lets_main_thread_tasks_run() {
    let ws = Ws::new(2);
    let exec = ws.exec.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let h = thread::spawn(move || {
        for _ in 0..100 {
            let flag = Arc::new(AtomicU8::new(0));
            let f = flag.clone();
            exec.submit_task_thread(async move { f.store(1, Ordering::SeqCst) }, 0);
            exec.block_on(async {
                while flag.load(Ordering::SeqCst) == 0 {
                    crate::utils::yield_now().await;
                }
            });
        }
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(30))
        .expect("a yielding block_on future starved a task on the main thread's queue");
    h.join().expect("blocking thread");
}

/// Two threads block on the same single-thread executor at once (as a program's own thread and the main thread can).
/// Each one's non-`Send` future must stay on its own thread; before BE-SCHED1 the shared queue let the other thread
/// pop and run it.
#[test]
#[serial]
fn single_thread_two_blocking_threads_keep_their_futures() {
    let exec = single();
    let total_wrong = Arc::new(AtomicUsize::new(0));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let exec = exec.clone();
            let total_wrong = total_wrong.clone();
            thread::spawn(move || {
                let me = thread::current().id();
                let log = RefCell::new(Vec::new());
                let wrong = exec.block_on(non_send_body(exec.clone(), me, &log));
                total_wrong.fetch_add(wrong, Ordering::SeqCst);
                assert_eq!(log.borrow().len(), AWAITS);
            })
        })
        .collect();
    for h in handles {
        h.join().expect("blocking thread");
    }
    assert_eq!(total_wrong.load(Ordering::SeqCst), 0);
}

const CHILD_ENV: &str = "LAMELLAR_BE_SCHED1_ABORT_CHILD";

/// Runs this test binary again, filtered to `test`, with `CHILD_ENV` set; returns (signal, stderr).
fn run_child(test: &str) -> (Option<i32>, String) {
    use std::os::unix::process::ExitStatusExt;
    let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([test, "--exact", "--nocapture", "--test-threads", "1"])
        .env(CHILD_ENV, "1")
        .output()
        .expect("run child");
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    println!(
        "child status {:?}\nstdout:\n{}\nstderr:\n{err}",
        out.status,
        String::from_utf8_lossy(&out.stdout)
    );
    (out.status.signal(), err)
}

/// In the child: another task, run by this thread's wait loop, panics while the `block_on` future (which borrows
/// `borrowed` from this frame) is still pending. That must end the process, never unwind past the live future; with no
/// world (as here) it aborts. The world case (exit 101) is `tests/panic_recovery.rs`, `block_on_other_panic`.
// a child test process reports "not aborted" by its exit status
#[allow(clippy::exit)]
fn child_abort(exec: &Arc<Executor>, submit_panicking: impl FnOnce(&Arc<Executor>)) {
    let borrowed = vec![1u8; 16];
    submit_panicking(exec);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        exec.block_on(async {
            let _b = &borrowed;
            std::future::pending::<()>().await
        })
    }));
    // only reached if the unwind was not stopped
    println!("BE-SCHED1 child: unwound past a live block_on future");
    std::process::exit(3);
}

fn assert_aborted(test: &str) {
    let (sig, err) = run_child(test);
    assert_eq!(sig, Some(6), "the child must end with SIGABRT");
    assert!(
        err.contains("[Lamellar] ending the process: a panic unwound out of `block_on`"),
        "message missing"
    );
    // no world in a unit test: the exit path falls back to abort, and says so
    assert!(
        err.contains("no live world to shut down, so the process is aborted"),
        "no-world fallback message missing"
    );
    assert!(
        err.contains("be-sched1 test: other task panics"),
        "the original panic is reported first"
    );
}

#[test]
#[serial]
fn ws_unwind_with_live_task_aborts() {
    const NAME: &str = "scheduler::block_on_tests::ws_unwind_with_live_task_aborts";
    if std::env::var_os(CHILD_ENV).is_some() {
        let ws = Ws::new(4);
        // thread injector 0 is drained only by threads waiting in exec_task (here: the block_on caller)
        child_abort(&ws.exec, |e| {
            e.submit_task_thread(
                async {
                    panic!("be-sched1 test: other task panics");
                },
                0,
            )
        });
    } else {
        assert_aborted(NAME);
    }
}

#[test]
#[serial]
fn single_thread_unwind_with_live_task_aborts() {
    const NAME: &str = "scheduler::block_on_tests::single_thread_unwind_with_live_task_aborts";
    if std::env::var_os(CHILD_ENV).is_some() {
        let exec = single();
        child_abort(&exec, |e| {
            e.submit_task(async {
                panic!("be-sched1 test: other task panics");
            })
        });
    } else {
        assert_aborted(NAME);
    }
}

/// ROFI-B2-LAM1/2 path (`ROFI_WAIT_TIMEOUT_MS` on rofi_c): `Scheduler::block_on` wraps the future in `PeerWatched`, which
/// leaves the runnable's waker with the peer watchdog thread. Its wakes must land in the calling thread's local queue:
/// a non-`Send` future driven only by watchdog wakes is polled on the calling thread on both executors. A failed peer check
/// panics inside the `block_on` future, so it propagates to the caller (no abort) and the executor stays usable.
///
/// The check is installed process-wide (a `OnceLock` plus the watchdog thread), so this runs in a child process. No fabric
/// is needed: the test installs a check of its own, as the rofi_c backend does.
#[test]
#[serial]
fn peer_watch_wakes_stay_on_calling_thread() {
    const NAME: &str = "scheduler::block_on_tests::peer_watch_wakes_stay_on_calling_thread";
    if std::env::var_os(CHILD_ENV).is_none() {
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([NAME, "--exact", "--nocapture", "--test-threads", "1"])
            .env(CHILD_ENV, "1")
            .output()
            .expect("run child");
        println!(
            "child status {:?}\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "peer-watch child failed");
        assert!(String::from_utf8_lossy(&out.stdout).contains("PEER_WATCH_CHILD ok"));
        return;
    }
    use crate::lamellae::PeerWatched;
    use std::sync::atomic::AtomicBool;
    static FAIL: AtomicBool = AtomicBool::new(false);
    // 10 ms interval: the watchdog wakes waiters every 1 ms and a wait runs the check after 10 ms
    crate::lamellae::comm::install_peer_check(
        Duration::from_millis(10),
        "ROFI_WAIT_TIMEOUT_MS=10 (test)".into(),
        0,
        Box::new(|| {
            if FAIL.load(Ordering::SeqCst) {
                Err((1, "test: peer gone".into()))
            } else {
                Ok(())
            }
        }),
    );
    assert!(crate::lamellae::peer_check_installed());

    /// Pending until it has been polled `n` times; nothing but the watchdog ever wakes it. Not `Send` (an `Rc`).
    fn watchdog_driven(n: usize, me: ThreadId) -> impl Future<Output = usize> {
        let polls = Rc::new(Cell::new(0usize));
        let wrong = Rc::new(Cell::new(0usize));
        std::future::poll_fn(move |_cx| {
            polls.set(polls.get() + 1);
            if thread::current().id() != me {
                wrong.set(wrong.get() + 1);
            }
            if polls.get() >= n {
                std::task::Poll::Ready(wrong.get())
            } else {
                std::task::Poll::Pending
            }
        })
    }

    let run = |exec: &Arc<Executor>, what: &str| {
        let me = thread::current().id();
        let wrong = exec.block_on(PeerWatched::new(watchdog_driven(200, me)));
        assert_eq!(
            wrong, 0,
            "{what}: {wrong} watchdog-driven polls ran on another thread"
        );
        // a failed check panics inside the block_on future: propagates, no abort
        FAIL.store(true, Ordering::SeqCst);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            exec.block_on(PeerWatched::new(std::future::pending::<()>()))
        }));
        FAIL.store(false, Ordering::SeqCst);
        let msg = panic_message(r.expect_err("the failed peer check must panic"));
        assert!(
            msg.contains("did not answer a liveness check"),
            "{what}: {msg}"
        );
        let v = exec.block_on(PeerWatched::new(async { 3usize }));
        assert_eq!(v, 3, "{what}: usable after the propagated panic");
    };
    {
        let ws = Ws::new(4);
        run(&ws.exec, "lamellar");
    }
    run(&single(), "single_thread");
    println!("PEER_WATCH_CHILD ok");
}
