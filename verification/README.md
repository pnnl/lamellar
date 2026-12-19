# Verification of the Darc protocols (VERIFY-DARC1)

Internal development tooling. Nothing here is part of the `lamellar` crate or its dependency tree, and nothing
here is shipped.

| Directory | Tool | Status |
|---|---|---|
| `darc-model/` | [Stateright](https://crates.io/crates/stateright) 0.31.0: an explicit-state model of the cross-PE Darc protocols | phase 1 (this) |
| (later) | loom for the per-PE atomics (H-1 generation handshake, reference counts) on the real `darc.rs` | not started |
| (later) | SPIN/Promela for liveness, and for a comparison with MPI-Spin | not started |

`darc-model` is a standalone crate with its own `Cargo.lock` and an empty `[workspace]` table, so it is not a member
of the `lamellar-runtime` workspace. It builds on the pinned stable toolchain (`rust-toolchain.toml`, 1.100.0).

## 1. What is modelled

The model is a plain `stateright::Model` (`darc-model/src/lib.rs`). One global state holds, for each of N PEs
(N = 2 or 3), the fields of that PE's `DarcInner`, the tasks that act on them, and the messages in flight. An action
is one atomic step of one task, or the delivery of one message. The checker explores every interleaving within
the configured bounds (breadth first, so every counterexample is a shortest one).

Every state variable and action carries a `// code:` comment naming the code it models, with line numbers at
hardening-0.9 `36a9c37d` (`lamellar-runtime/src/darc.rs`, `darc/global_rw_darc.rs`, `darc/handle.rs`).

Per PE:

- **Counters**: `local_cnt`, `total_local_cnt`, `dist_cnt`, `total_dist_cnt`, `ref_cnt_slice[pe]`,
  `total_ref_cnt_slice[pe]`, `mode_slice[pe]` (this PE's view of each PE's mode), `mode_ref_cnt_slice[pe]`,
  `mode_barrier_slice[pe]`, `valid`, `generation`, `weak_local_cnt`, and the Darc's `am_counters` (lock and unlock
  AMs in flight).
- **The per-Darc team barrier**: an arrival counter per PE; a PE passes when every PE has arrived as often.
- **The DistRwLock** on team rank 0: `readers`, `writer`, and the LockAms executing there.
- **Tasks**:
  - the main (user) program;
  - strong handles held by received AMs or made by `upgrade` ("holders");
  - one `WeakDarc`;
  - the pending second halves of `Darc::drop`;
  - the protocol task: the conversion future, or `DroppedWaitAM`, both running `block_on_outstanding_inner`;
  - LockAms on rank 0.
- **Ghost state** (not in the code, used by the properties): which item is in place (the original `T`, or the
  `DistRwLock<T>`), which item each handle and message was typed for, whether the item was freed, whether the
  header was released, and who holds a lock guard.

Messages: user AMs that carry the Darc, `FinishedAm` credits, mode puts, `LockAm` / `UnlockAm` and their returns.
Delivery order is arbitrary (no FIFO between PEs).

The user programs (SPMD; the checker chooses each PE's steps):

- **Drop scenario**: each PE may send its Darc to another PE in an AM (`sends` in total), may downgrade it once,
  then drops it. A received Darc may be re-sent (`hops` times), then is dropped. A WeakDarc may be upgraded once and
  dropped, and the upgraded handle may itself be sent.
- **Convert scenario**: each PE may send and downgrade, then calls `into_globalrw()`; then (`lock`) takes one read
  or write lock and releases it; then (`drop_after_convert`) drops the GlobalRwDarc, which runs the drop protocol on
  the converted Darc.

The protocols:

1. **Drop**: `Darc::drop` (`local_cnt -= 1`, `send_finished` on the last local reference, then the `local_cnt == 0`
   check, `set_dropping`, `launch_drop!`'s Dropping puts and the drop AM); `DroppedWaitAM`: the consensus, the wait
   for every PE's Dropped, `valid = false`, the wait for `dist_cnt == 0 && local_cnt == 0`, the drop hook (the
   DistRwLock's `dirty_num_locks() == 0`), free, and the weak-count handoff.
2. **The consensus** (`block_on_outstanding_inner`): `await_all`, the local-count threshold wait, `send_finished`,
   `wait_on_state(orig_state)`, the barrier, then the loop with its five barriers, the snapshot, the ref-count puts,
   the checks and the barrier_id exchange; then `broadcast_state(state)`, the barrier, `wait_on_state(state,
   reset=true)` and the optional closing barrier. The RestartDrop path (C4) is modelled in both places where the
   code takes it.
3. **`into_globalrw`**: the generation bump, the consensus, the item swap, `end_conversion`, the closing barrier,
   and the return of the GlobalRwDarc (OrigDarc dropped).
4. **The DistRwLock**: `read()` / `write()` (Darc clone, LockAm to rank 0), `async_reader_lock` (wait, increment,
   re-check), `async_writer_lock` (CAS, wait for readers), the LockAm return, the guard's drop (UnlockAm, the
   guard's Darc dropped), `reader_unlock` / `writer_unlock`.
5. **WeakDarc**: `downgrade` (generation read, weak count raised), `upgrade` in its two steps (fast-path check and
   `local_cnt += 1`; the re-check of `valid` and the generation, or the undo), `WeakDarc::drop`.

## 2. What is abstracted away

- **Granularity.** Each action is one atomic step. Some consecutive steps of one thread are merged where that
  cannot remove a behaviour: a barrier arrival is merged into the step before it (an arrival only enables other
  PEs, so it commutes to the left), and passing a barrier is merged into the step after it (once enabled it stays
  enabled, so it commutes to the right). The snapshot of the three counters (~1070-1072) is one step; a change
  between the loads is detected either way. `set_dropping`'s load and CAS are one step.
- **Memory model.** Steps are sequentially consistent. The real code uses SeqCst for these counters; the per-PE
  atomics are for loom (later).
- **Puts.** The consensus' ref-count and barrier_id puts are visible at their target at the next barrier (what the
  code assumes; they are written atomically into the target's slot). `launch_drop!`'s Dropping puts are always
  messages that may arrive late (they are never waited on, DARC-REVIEW1 C7). `broadcast_state`'s mode puts are
  visible at `thread_wait` with `visible_puts = true`; with `false` they may arrive arbitrarily late, the
  hypothetical stalled put that C4's timeout is for.
- **Counts.** `total_local_cnt` is raised by one where the code raises it by more (only "changed since the snapshot"
  matters to the consensus). Barrier counts are stored relative to the slowest PE.
- **AM accounting.** `await_all` waits for this Darc's lock and unlock AMs. FinishedAms are not counted in it
  (that only adds behaviours). User AMs are serialized when sent (the AM's own clone is not modelled separately).
- **Not modelled**: team Darcs (`extra_cnt = 6`, DARC-REVIEW1 C5), `into_inner`, `into_localrw` / `into_darc` (the
  same consensus with no remote access to the new item), collective write locks, LocalRwDarc, array modes, AM
  return values carrying Darcs (C3), the address-translation fallback itself (C2; the model reports the arrival
  that would take it), schedulers and thread counts (GRWD-T1 is a liveness problem inside one PE), fairness
  (GLA-SLOW1), cost.
- **Bounds.** 2 or 3 PEs, a fixed number of sends and re-sends, one WeakDarc per PE, one lock per PE, one timeout.
  A pass is a proof only within these bounds.

## 3. Properties and how they map to the code

Safety (`always`):

| Property | Meaning | Code |
|---|---|---|
| no message after free | no Darc AM, FinishedAm, lock/unlock AM or put reaches a PE after that PE freed the Darc (in the code: a LIVE_DARCS miss and the address-translation fallback, a write to freed memory, or `invalid darc inner ptr`) | `from_network_darc` ~2580-2616, FinishedAm ~299, LockAm ~266, puts ~1075-1160 |
| free only without strong refs | a PE frees the item only when no PE holds a strong handle and no Darc AM is in flight | DroppedWaitAM ~2409-2466 |
| header released after the last WeakDarc | `release_darc_header` runs only once no WeakDarc is left on that PE | ~585, ~2483 |
| lock AM sees the DistRwLock | a LockAm / UnlockAm on rank 0 never reads the pre-conversion item | LockAm::exec ~279, handle.rs ~1075 |
| WeakDarc never upgrades across a conversion | a handle made by `upgrade` is always typed for the item in place | `upgrade` ~540-576 |
| no stale-typed handle | every strong handle and every received Darc is typed for the item in place on its PE | conversion consensus, handle.rs ~1061-1077 |
| lock mutual exclusion | a write guard excludes every other guard, on every PE; `writer_unlock`'s CAS never fails | async_writer_lock / async_reader_lock ~99-145, writer_unlock ~201 |
| modes agree after conversion | once a PE has returned from `into_globalrw`, every PE's view of every PE's mode is GlobalRw (or a drop mode once a drop started) | broadcast_state ~1205, wait_on_state ~1214 |
| no count underflow | `local_cnt`, `dist_cnt`, `readers` never go below zero | ~2075, ~304, ~183 |
| no deadlock | a state with no enabled step is a finished one (every task done, nothing in flight) | the barriers and wait loops |

The task statement asked for "free only when no PE holds a handle or a live WeakDarc". The code deliberately frees
the item while WeakDarcs are alive (DARC-WAIT1, as `std::sync::Arc` does): they can no longer upgrade (`valid` is
false), and the header is released by whichever of the drop AM or the last WeakDarc comes last. The model checks
that design: strong handles in "free only without strong refs", WeakDarcs in "header released after the last
WeakDarc".

Reachability (`sometimes`), so that a pass is not vacuous: every PE freed; every PE converted; a re-sent Darc; the
consensus loop repeats; a Darc AM received during a drop; an upgrade succeeds; an upgrade refused by the
generation; an upgrade after this PE's consensus; a lock granted; a write lock held with a reader waiting; a
RestartDrop; a finished state.

## 4. Running it

```sh
cd verification/darc-model
cargo test --release            # the small configurations, including the must-fail ones (a few minutes)
./run.sh                        # every configuration at N=2 and N=3 (needs a large-memory machine)
cargo run --release -- list     # configuration names
cargo run --release -- drop 3 16 traces   # one check: config, PEs, threads, trace directory
```

Each check prints a `RESULT` line (states generated, unique states, depth, seconds) and every property's status.
A counterexample is written as a readable trace: each step and the state of the PE(s) it changed.

## 5. Results (19 Dec 2026, phase 1)

Machine: one node, AMD EPYC 7543 (64 hardware threads), 251 GB; rustc 1.100.0, stateright 0.31.0, release build,
breadth-first search with 64 checker threads, the model at the commit that adds this file (runtime code at
`36a9c37d`). "states" is states generated, "unique" distinct states. Times are wall-clock seconds for the whole
exhaustive search; RSS is the peak resident set. With several checker threads the BFS is not deterministic, so a
counterexample is short but not always the shortest, and its length can differ between runs.

Bounds (see `configs` in `src/lib.rs`): `sends` = Darc AMs the main programs may send in total, `hops` = re-sends
per received Darc. At N=3 only PE 1 sends and only PE 0 makes a WeakDarc. Every configuration runs the drop
protocol on every PE, except `conv-lock`, `conv-weak` and `conv-weak-small`, which stop after the conversion (and
the lock).

### Every fix on: pass

| Config | What | N | States | Unique | Depth | s | RSS MB |
|---|---|---|---|---|---|---|---|
| drop | drop, sends 1, hops 1 | 2 | 227,227 | 63,359 | 75 | 0.09 | 26 |
| drop | | 3 | 24,748,216 | 3,790,770 | 118 | 6.3 | 625 |
| drop-sends2 | drop, sends 2, hops 1 | 2 | 31,713,863 | 6,691,578 | 86 | 9.3 | 702 |
| drop-sends2 | | 3 | 2,544,242,913 | 350,822,753 | 150 | 453 | 39,364 |
| drop-weak-upg2 | drop with WeakDarcs, DARC-UPG2 proposal on | 2 | 3,297,773 | 632,314 | 87 | 0.9 | 79 |
| drop-weak-upg2 | | 3 | 8,623,416 | 1,292,064 | 118 | 1.8 | 253 |
| conv-lock | into_globalrw, one read or write lock per PE | 2 | 2,025 | 768 | 61 | 0.00 | 5 |
| conv-lock | | 3 | 60,943 | 15,153 | 97 | 0.03 | 14 |
| conv-weak | into_globalrw, WeakDarcs, sends 1, hops 1 | 2 | 291,352,375 | 50,924,952 | 91 | 67 | 4,697 |
| conv-weak | | 3 | 173,462,425 | 31,947,381 | 115 | 44 | 2,846 |
| conv-weak-small | into_globalrw, WeakDarcs, no sends | 2 | 1,965,919 | 420,209 | 81 | 0.65 | 61 |
| conv-weak-small | | 3 | 427,936 | 100,157 | 103 | 0.20 | 30 |
| conv-lock-drop | into_globalrw, lock, drop | 2 | 12,049 | 3,648 | 107 | 0.01 | 9 |
| conv-lock-drop | | 3 | 4,017,178 | 638,585 | 178 | 0.85 | 207 |
| conv-full | into_globalrw, WeakDarcs, lock, drop | 2 | 8,185,275 | 1,579,489 | 159 | 2.1 | 236 |
| conv-full | | 3 | 134,916,596 | 18,245,099 | 232 | 29 | 3,879 |
| c4fix-late-puts | drop, C4 fixed, late mode puts, 1 timeout | 2 | 561 | 258 | 51 | 0.00 | 7 |
| c4fix-late-puts | | 3 | 70,880 | 14,821 | 91 | 0.04 | 14 |
| mf-c4-visible | C4 unfixed, puts visible at thread_wait | 2 | 491 | 230 | 49 | 0.00 | 7 |
| mf-c4-visible | | 3 | 60,530 | 12,552 | 85 | 0.03 | 9 |

Every `always` property holds in these, and each configuration reaches the states it is meant to exercise (every
PE freed or converted, a re-sent Darc, a repeated consensus iteration, a Darc AM received during a drop, a
successful upgrade, an upgrade refused by the generation, a lock granted, a writer holding the lock with a reader
waiting, a finished state). With the DARC-UPG2 proposal, "upgrade after this PE's consensus" is no longer reachable.

### One bug reintroduced: must fail

| Config | Switch off | N=2 states / unique / s | N=3 states / unique / s | Violated |
|---|---|---|---|---|
| mf-h1 | H-1 generation check | 12,532,379 / 2,510,100 / 4.3 | 813,630 / 191,391 / 0.2 | WeakDarc never upgrades across a conversion; no stale-typed handle |
| mf-grwd-drop1 | swap before the closing barrier | 2,029 / 772 / 0.00 | 63,252 / 15,774 / 0.03 | lock AM sees the DistRwLock |
| mf-c1 | C1 exact threshold (`1 + extra_cnt`) | 289,755 / 79,188 / 0.11 | 25,928,786 / 3,987,776 / 5.4 | no message after free; free only without strong refs |
| mf-c1-order | C1 increment order in from_network_darc | 464,150 / 123,161 / 0.15 | 53,053,224 / 7,832,314 / 11.6 | no message after free; free only without strong refs |
| mf-c4 | C4 no-restart, with late mode puts | 8,809 / 3,209 / 0.01 | 283,497,604 / 43,720,731 / 66 | no deadlock; no message after free |
| hardening | C1 and C4 as at `36a9c37d` | 513,314 / 133,504 / 0.17 | 54,752,092 / 7,992,298 / 9.6 | no message after free; free only without strong refs |
| drop-weak | none (the open DARC-UPG2 gap) | 23,683,473 / 4,457,709 / 6.6 | 13,417,375 / 2,029,179 / 3.1 | no message after free; free only without strong refs; no deadlock (N=2) |

What the counterexamples say (traces are 41-112 steps; the N=2 ones are summarised here):

- **H-1.** PE 1 downgrades its Darc, then calls `into_globalrw`. Without the generation check, the WeakDarc
  upgrades after PE 1's consensus has counted its references, and the conversion swaps the item underneath it:
  the upgraded `Darc<T>` now points at a `DistRwLock<T>`.
- **GRWD-DROP1.** Both PEs pass the closing barrier inside `block_on_outstanding`. PE 1 swaps its item, returns,
  and sends a write LockAm to rank 0, which arrives before rank 0 has swapped: the LockAm reads the old `T` as the
  lock. That is the reported crash.
- **C1, threshold.** PE 0 sends its Darc to PE 1 and drops its own copy; PE 1 drops its copy, so both drops start.
  The AM then arrives on PE 1 (`local_cnt` 1, tolerated by `1 + extra_cnt`). PE 1's `wait_on_state` returns PE 0's
  credit while the AM still holds the Darc, the consensus passes, and PE 0 frees. PE 1's AM re-sends the Darc to PE
  0, which receives it after freeing (in the code: a LIVE_DARCS miss, the address-translation fallback, a panic
  or a wrong Darc). This needs only 2 PEs (the re-send goes back to the original sender).
- **C1, increment order.** Found with the exact threshold on, so it is a second, independent bug. PE 1 sends to PE 0;
  both drop. The AM arrives on PE 0 during the consensus loop, and `from_network_darc` raises `ref_cnt` first. That
  iteration sees the ref count change and repeats, and its `send_finished` already returned the credit. In the next
  iteration PE 0 passes the threshold wait with `local_cnt` 0, and only then does `local_cnt += 1` land, before the
  snapshot, so no counter changes inside the snapshot-to-check window. The loop exits with a live Darc on PE 0. That
  Darc is re-sent to PE 1 after PE 1 has freed. Raising `local_cnt` first closes it: the next threshold wait then
  blocks.
- **C4.** It needs a mode put that is still not visible after `thread_wait` and the barrier; with puts visible
  (`mf-c4-visible`) the restart cannot trigger and nothing fails. With late puts, a PE times out in
  `wait_on_state(Dropped, reset)` and restarts. Restart rounds are not told apart in the mode word, so a put from
  the abandoned round is read in the next one:
  - the deadlock trace: PE 0's RestartDrop put lands on PE 1 after its later Dropping put, so PE 1 waits forever
    for PE 0 to show Dropping;
  - the use-after-free trace: both PEs restart and finish, and PE 1's first-round Dropped put lands on PE 0 after
    PE 0 freed.

  With C4 fixed (warn, no restart), the same late puts are harmless (`c4fix-late-puts` passes).
- **DARC-UPG2 (open, no fix in any branch).** With every existing fix on, a WeakDarc upgrade on a PE whose drop has
  started succeeds until that PE's drop AM sets `valid = false`. The model finds the window wider than the backlog
  says ("after Dropped"). Any upgrade after this PE's last threshold wait is missed, if it lands before the snapshot
  or after the check. The upgraded Darc can then be sent to a PE that has freed. A second consequence, at N=2, is a
  hang: the upgraded Darc goes to a PE that is in its final count wait. The holder drops it, and the last local
  reference goes away through the failed upgrade's plain `fetch_sub`, without `send_finished`. That PE's final loop
  then exits at once and frees with the credit unreturned, so the sender waits for `dist_cnt == 0` forever. The
  proposal (upgrade fails once this PE's own mode is Dropping or Dropped) passes at N=2 and N=3.

No counterexample was found with every fix on, apart from the known DARC-UPG2 gap above.

`cargo test --release`: 15 tests (the small pass and must-fail configurations above), 7 s on this node.


## 6. Limits

- **No liveness yet.** "No deadlock" catches a state with no step left, but not livelock, starvation or unfair
  scheduling ("eventually every Darc is freed" under fairness). That is for SPIN, later.
- **Bounded.** 2 and 3 PEs, small numbers of sends, re-sends, WeakDarcs and locks. A pass says nothing about
  bigger configurations, though the protocols are symmetric and the bugs found so far all need 2 PEs.
- **A model, not the code.** It was written by reading the code at `36a9c37d`; the fixed behaviours are modelled
  from the fix descriptions, not from the fix branches. Trace validation against the real runtime (record Darc
  events, replay them in the model) is future work.
