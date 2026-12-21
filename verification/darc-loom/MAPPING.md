# darc-loom: what each item extracts

Every item in `src/` is a copy of runtime code at hardening-0.9 `77320f1e`, with `std` atomics, locks and cells
replaced by loom's (atomics through the SeqCst wrappers of `src/sc.rs`). Line numbers are for `77320f1e`
(`git show 77320f1e:<path>`). "Copied" means the same accesses in the same order with the same orderings; what is
left out or changed is listed for each item.

## Darc (`src/darc.rs`): targets 1 and 3

All in `lamellar-runtime/src/darc.rs`.

| loom item | Runtime | Lines | How |
|---|---|---|---|
| `Inner` | `DarcInner` | 334-367 | The counters, `valid`, the four registered-memory slices (2 PEs) and the item. `team`, `barrier`, `am_counters`, `uid`, `drop` are left out (not touched by the code checked). The slices are loom atomics; PE 1's copies are ghost state. |
| `MODE_*` | `DarcMode` discriminants | 225-243 | `Darc` = 0, `Dropping` = 11, `Dropped` = 12. |
| `Inner::drop_started` | `DarcInner::drop_started` | 811-816 | Copied. |
| `Inner::set_dropping` | `DarcInner::set_dropping` | 818-845 | Copied (the CAS loop that never leaves Dropped, DARC-UPG1). |
| `Inner::send_finished` | `DarcInner::send_finished` | 847-911 | Copied swap loop. The FinishedAm is delivered at once: to PE 1 it lowers PE 1's ghost `pe1_owed`; to this PE it is `FinishedAm::exec` (322-330, `dist_cnt.fetch_sub`). |
| `Inner::inc_pe_ref_count` | `DarcInner::inc_pe_ref_count` | 777-798 | Copied (total first, then the per-PE count). |
| `Darc::clone_darc` | `Clone for Darc` | 2013-2025 | Copied. |
| `Darc::drop_darc` | `Drop for Darc` | 2126-2210 | Copied: fetch_sub, last-reference `send_finished`, `local_cnt == 0` reload, `set_dropping`, launch if not already launched (`drop_am_launched`, 246-250). |
| `launch_drop` | `launch_drop!` | 2078-2124 | Spawns the drop AM as a loom thread. The Dropping puts to other PEs are not needed (PE 1 is already Dropping in every scenario). |
| `Darc::from_network_darc` | `Darc::from_network_darc` | 2668-2696 | Copied, with switch `c1_local_first` (off = the order before C1: remote count first). |
| `Darc::downgrade` | `Darc::downgrade` | 1517-1535 | Copied. |
| `WeakDarc::upgrade` | `WeakDarc::upgrade` | 566-624 | Copied, with switches `upg2_guard` (both `drop_started` checks) and `upg2_credit` (the `send_finished` after a failed upgrade, 615-621). |
| `WeakDarc::drop_weak` | `Drop for WeakDarc` | 627-645 | Copied; the header release is a ghost counter. |
| `Darc::send_to_pe1` | `DarcSerde::ser` -> `serialize_update_cnts` | 664-673, 1609-1618 | Copied increments; PE 1 receiving the Darc, dropping it and returning the credit is done at once. |
| `wait_on_state` | `DarcInner::wait_on_state` | 913-961 | Copied loop (mode poll, `send_finished` when `local_cnt == local_refs`); warnings and RDMA flushes left out. |
| `block_on_outstanding` | `DarcInner::block_on_outstanding_inner` (multi-PE branch) | 1010-1293 | Copied step by step for a 2-PE team: threshold wait, `send_finished`, `wait_on_state(orig)`, the five-barrier loop (`while outstanding_refs`, 1099-1268) with snapshot, changed-count puts, window check, barrier sum, barrier_id exchange, then broadcast (own slot atomically, 963-1001) and `wait_on_state(state)`. `await_all` and the closing conversion barrier are left out. PE 1's side of each barrier is computed in place from its ghost counters. |
| `dropped_wait_am` | `DroppedWaitAM::exec` | 2408-2571 | Copied for an ordinary Darc (`extra_cnt` 0, `local_refs` 0, 2430-2436; switch `c1_exact_threshold` off = 1, the value before C1): consensus, wait for Dropped with `send_finished`, `valid = false` (2476), final count loop (2477-2500), free item, give up the strong side's weak reference. The drop hook and the barrier/AM-counter frees are left out. |
| `spin_wait` | every `while .. { yield_now().await }` loop | 913-961, 1065-1067, 1116-1118, 2447-2470, 2477-2500 | `yield_now` (`utils.rs:7`) becomes `loom::thread::yield_now`. Added: a hang check (the wait cannot finish once every user thread has returned). |

Not extracted: conversions (`into_localrw`/`into_globalrw`, the generation protocol of H-1: the generation is read
but never changes here), team Darcs (`extra_cnt` 6), `release_unclaimed` (C3, 2648-2666), `await_all`, the
per-Darc team barrier (PE 1 is instantaneous).

## Lock (`src/lock.rs`): target 2

All in `lamellar-runtime/src/darc/global_rw_darc.rs`.

| loom item | Runtime | Lines | How |
|---|---|---|---|
| `DistRwLock` | `DistRwLock` | 38-51 | The lock words and the wait queue; `parking_lot::Mutex` -> `loom::sync::Mutex`. `team` replaced by `num_pes`; the data is a loom `UnsafeCell<u64>`. |
| `dirty_num_locks` | same | 85-98 | Copied. |
| `can_grant`, `take`, `grant_waiting` | same | 111-152 | Copied; `grant_waiting` also appends the ghost ticket to the grant log. |
| `enqueue` + `acquire` | `acquire` | 156-174 | Copied fast path (`queue.is_empty() && can_grant`) and queueing; split in two only so the ghost ticket is taken under the same lock. |
| `async_collective_writer_lock` | same | 184-222 | Copied (watchers, arrival barrier); logging left out. |
| `reader_unlock`, `release_writer`, `collective_writer_unlock` | same | 228-282 | Copied. |
| `Waiter`, `WaitQueue` | same | 292-323 | Copied; `futures_util::task::AtomicWaker` -> `loom::future::AtomicWaker`; a ghost `ticket` field and grant log added. |
| `QueuedRequest::wait`, `Drop` | same | 326-363 | Copied. |
| `request` | `LockAm::exec` (372-403), the requester's critical section, `UnlockAm::exec` (412-445) | | One thread per request. |
| `read_guard_clones` | `Clone`/`Drop for GlobalRwDarcReadGuard` | 465-507 | The `local_cnt` fetch_add / fetch_sub == 1 -> one UnlockAm. |

Not extracted: the requesting PE's side (LockAm/UnlockAm transport, `am_counters`), `GlobalLockArray`'s use of
the lock.

## block_on (`src/block_on.rs`): target 4

`lamellar-runtime/src/scheduler/block_on.rs`.

| loom item | Runtime | Lines | How |
|---|---|---|---|
| `Shared::slot`, `schedule` | `LocalSlot`, the schedule closure | 80, 95-105 | `AtomicCell<Option<Runnable>>` -> `AtomicUsize` 0/1 with `swap`; abort if full -> panic. |
| `block_on_loop` | the wait loop of `block_on_local` | 143-158 | Copied: run once, then `if yielded { help() }`, take the slot or help (switch: without the help-once, the loop before GRWD-T1). A `yield_now` per round lets loom schedule the other threads, and a hang check is added. |
| `Shared::{wake, run, is_finished}` | async_task 4.x `Waker::wake`, `Runnable::run`, `Task::is_finished` | (dependency) | NOT copied: a small re-implementation of async_task's documented state machine (scheduled / running / completed, reschedule when woken while running, `run` returns true then). |
| `Shared::help` | the executor's `exec_task` | | Runs the one queued job (the unlock AM) or yields. |

## Ghost state and SeqCst

- Ghost state (`std` atomics and cells, `Ghost` in darc.rs, the ticket log in lock.rs, `others` in block_on.rs,
  the trace and progress counter in harness.rs) is read and written inside the model but adds no loom
  synchronisation, so it cannot hide a race.
- `src/sc.rs`: each SeqCst access is an SC fence, the access, an SC fence; stores are swaps. See its module docs and
  `tests/litmus.rs` for why (loom treats SeqCst accesses as AcqRel; loom lets an RMW read past a racing plain store).
