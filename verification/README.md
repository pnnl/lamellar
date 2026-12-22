# Verification of the Darc protocols (VERIFY-DARC1)

Internal development tooling. Nothing here is part of the `lamellar` crate or its dependency tree, and nothing
here is shipped.

| Directory | Tool | Status |
|---|---|---|
| `darc-model/` | [Stateright](https://crates.io/crates/stateright) 0.31.0: an explicit-state model of the cross-PE Darc protocols | phase 1 (sections 1-6) |
| `darc-spin/` | [SPIN](https://spinroot.com) 6.5.2 / Promela: the same model, for liveness under fairness, plus a lock-only model | phase 2 (section 7) |
| `ucx-progress-model/` | Stateright 0.31.0: the UCX lamellae's start-up/teardown progress protocol (UCX-OOB1/F1, UCX-TEARDOWN2) | section 9 |
| `darc-loom/` | [loom](https://crates.io/crates/loom) 0.7.3: the per-PE atomics and locking (reference counts, DARC-UPG2 guard, C1, the FIFO DistRwLock, the GRWD-T1 `block_on` loop), extracted from the runtime at `77320f1e` | phase 3 (section 8) |

`darc-model` is a standalone crate with its own `Cargo.lock` and an empty `[workspace]` table, so it is not a member
of the `lamellar-runtime` workspace. It builds on the pinned stable toolchain (`rust-toolchain.toml`, 1.100.0).

How to build and run both models, every switch and configuration, expected run times and known pitfalls:
[`TOOLCHAIN.md`](TOOLCHAIN.md).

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

Bounded liveness (`eventually`, added in phase 2 as a cross-check of the SPIN results): every PE frees (drop
scenario, or a drop after the conversion), every PE converts (convert scenario), every lock request is granted
(lock configurations). Stateright 0.31 checks an `eventually` property only at terminal states, the states with no
successor: a path that ends in a cycle is not reported (its documentation says so), and there is no notion of
fairness. The three goals are monotone (once true they stay true), so what is checked is "every terminal state has
reached the goal", deadlock freedom with a goal. Livelock, starvation and fairness are in section 7.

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

- **Liveness in Stateright is bounded.** "No deadlock" and the `eventually` properties catch a run that stops
  short of its goal, but not a livelock, starvation, or a run that needs fairness to finish. That is checked with
  SPIN (section 7).
- **Bounded.** 2 and 3 PEs, small numbers of sends, re-sends, WeakDarcs and locks. A pass says nothing about
  bigger configurations, though the protocols are symmetric and the bugs found so far all need 2 PEs.
- **A model, not the code.** It was written by reading the code at `36a9c37d`; the fixed behaviours are modelled
  from the fix descriptions, not from the fix branches. Trace validation against the real runtime (record Darc
  events, replay them in the model) is future work.

## 7. Liveness with SPIN (phase 2, 19 Dec 2026)

`darc-spin/` holds two Promela models, a driver script and a trace formatter. SPIN is not vendored; it is built
from the official 6.5.2 source (github.com/nimble-code/Spin, tag `version-6.5.2`, tarball sha256
`e46a3bd308c4cd213cc466a8aaecfd5cedc02241190f3cb9a1d1b87e5f37080a`; `cd Src && make` with gcc 8.5 and bison 3.0).

### 7.1 The Promela model and the cross-check with Stateright

`darc.pml` models the same protocols at the same abstraction as `darc-model` (sections 1-2): the drop consensus
(`block_on_outstanding_inner` with its five-barrier loop, FinishedAm credits, DroppedWaitAM, the free), the
conversion `into_globalrw`, the DistRwLock on rank 0 with LockAm / UnlockAm, and WeakDarc downgrade / upgrade, with
the same switches: H-1, GRWD-DROP1, C1 threshold, C1 increment order, C4, and the DARC-UPG2 guard (upgrade returns
`None` once this PE's own mode is Dropping or Dropped; promoted to 0.9.x). Two switches are new: `LOCK_FIFO`, the
GLA-SLOW1 fix A queue of commit `0f572e1f` (requests that cannot be granted at once wait in arrival order, every
release grants from the front), and `TIMEOUTS` up to 3 for C4. Every step is one Stateright action with the same
name and the same `code:` reference.

Structure: all state is global. Each PE runs three processes: `User` (main program, received and upgraded handles,
the WeakDarc, the second half of `Darc::drop`), `Coll` (the conversion future or DroppedWaitAM) and `Net` (delivery
of the messages addressed to that PE); rank 0 also runs `LockExec` (the LockAm tasks, before GLA-SLOW1). Each
option of each process is one `d_step` that returns to the loop head, so a SPIN state is exactly a Stateright state
plus constant process counters. Busy-wait loops of the code are blocked guards in both models. Messages are counts
per kind (a multiset, as in Stateright). Derived counters (handles per PE, messages in flight) are functions of the
state and add no states.

The safety run (`run-spin.sh <config> <n> safety`) asserts every `always` property of section 3 after every step, and
the no-deadlock property through a `timeout` watchdog (a state where nothing can move must be a finished one). With
`-DSEEN`, Stateright's reachability ghost bits are kept in the state too. **The state counts then agree exactly**: SPIN
stores Stateright's unique-state count plus one (SPIN's initial state, before `init` starts the processes), in all 33
configurations checked exhaustively (the 17 of section 5 at N=2 and N=3, every pass and must-fail one, except
`drop-sends2` at N=3, below), and the same properties fail in the same configurations. Equal counts do not prove that
the two reachable state spaces are the same, but over 33 configurations, from 230 to 51 M states, an encoding difference
that keeps every count equal is very unlikely; the transition counts differ only by how each tool counts them. (Without
`-DSEEN` SPIN stores fewer states, since the ghost bits split states in Stateright; for example 43,214 instead of 63,359
for `drop` at N=2.)

Safety, SPIN 6.5.2 vs Stateright 0.31.0, same node (AMD EPYC 7543, 64 hardware threads, 251 GB). SPIN `pan` is
single-threaded (`-DSAFETY -DNOREDUCE -DCOLLAPSE`, DFS, `-c0` so that every violated property is reported);
Stateright runs BFS on 64 threads. RSS includes pan's fixed hash table (512 MB at `-w26`, 2-32 GB for the large
runs).

| Config | N | Stateright unique | SPIN stored | diff | outcome (SR / SPIN) | SR s | SPIN s | SR MB | SPIN MB |
|---|---|---|---|---|---|---|---|---|---|
| drop | 2 | 63,359 | 63,360 | +1 | PASS / PASS | 0.09 | 0.19 | 25 | 577 |
| drop | 3 | 3,790,770 | 3,790,771 | +1 | PASS / PASS | 6.33 | 26.90 | 610 | 2,212 |
| drop-sends2 | 2 | 6,691,578 | 6,691,579 | +1 | PASS / PASS | 9.26 | 24.10 | 685 | 3,936 |
| drop-weak-upg2 | 2 | 632,314 | 632,315 | +1 | PASS / PASS | 0.90 | 2.92 | 77 | 733 |
| drop-weak-upg2 | 3 | 1,292,064 | 1,292,065 | +1 | PASS / PASS | 1.82 | 9.80 | 246 | 1,123 |
| conv-lock | 2 | 768 | 769 | +1 | PASS / PASS | 0.00 | 0.00 | 5 | 560 |
| conv-lock | 3 | 15,153 | 15,154 | +1 | PASS / PASS | 0.03 | 0.08 | 13 | 566 |
| conv-weak | 2 | 50,924,952 | 50,924,953 | +1 | PASS / PASS | 67.23 | 215.00 | 4,586 | 22,250 |
| conv-weak | 3 | 31,947,381 | 31,947,382 | +1 | PASS / PASS | 44.39 | 207.00 | 2,779 | 22,128 |
| conv-weak-small | 2 | 420,209 | 420,210 | +1 | PASS / PASS | 0.65 | 1.50 | 59 | 675 |
| conv-weak-small | 3 | 100,157 | 100,158 | +1 | PASS / PASS | 0.20 | 0.55 | 28 | 603 |
| conv-lock-drop | 2 | 3,648 | 3,649 | +1 | PASS / PASS | 0.01 | 0.01 | 8 | 560 |
| conv-lock-drop | 3 | 638,585 | 638,586 | +1 | PASS / PASS | 0.85 | 5.18 | 201 | 848 |
| conv-full | 2 | 1,579,489 | 1,579,490 | +1 | PASS / PASS | 2.07 | 6.58 | 230 | 1,018 |
| conv-full | 3 | 18,245,099 | 18,245,100 | +1 | PASS / PASS | 28.87 | 157.00 | 3,788 | 12,375 |
| c4fix-late-puts | 2 | 258 | 259 | +1 | PASS / PASS | 0.00 | 0.00 | 6 | 559 |
| c4fix-late-puts | 3 | 14,821 | 14,822 | +1 | PASS / PASS | 0.04 | 0.09 | 13 | 566 |
| mf-c4-visible | 2 | 230 | 231 | +1 | PASS / PASS | 0.00 | 0.00 | 6 | 559 |
| mf-c4-visible | 3 | 12,552 | 12,553 | +1 | PASS / PASS | 0.03 | 0.07 | 8 | 565 |
| mf-h1 | 2 | 2,510,100 | 2,510,101 | +1 | COUNTEREXAMPLE / FAIL | 4.27 | 9.38 | 319 | 1,250 |
| mf-h1 | 3 | 191,391 | 191,392 | +1 | COUNTEREXAMPLE / FAIL | 0.20 | 1.07 | 41 | 643 |
| mf-grwd-drop1 | 2 | 772 | 773 | +1 | COUNTEREXAMPLE / FAIL | 0.00 | 0.01 | 7 | 560 |
| mf-grwd-drop1 | 3 | 15,774 | 15,775 | +1 | COUNTEREXAMPLE / FAIL | 0.03 | 0.09 | 13 | 567 |
| mf-c1 | 2 | 79,188 | 79,189 | +1 | COUNTEREXAMPLE / FAIL | 0.11 | 0.24 | 29 | 581 |
| mf-c1 | 3 | 3,987,776 | 3,987,777 | +1 | COUNTEREXAMPLE / FAIL | 5.35 | 27.30 | 609 | 2,298 |
| mf-c1-order | 2 | 123,161 | 123,162 | +1 | COUNTEREXAMPLE / FAIL | 0.15 | 0.38 | 36 | 593 |
| mf-c1-order | 3 | 7,832,314 | 7,832,315 | +1 | COUNTEREXAMPLE / FAIL | 11.55 | 54.50 | 1,203 | 5,511 |
| mf-c4 | 2 | 3,209 | 3,210 | +1 | COUNTEREXAMPLE / FAIL | 0.01 | 0.00 | 7 | 560 |
| mf-c4 | 3 | 43,720,731 | 43,720,732 | +1 | COUNTEREXAMPLE / FAIL | 65.95 | 318.00 | 9,655 | 27,303 |
| hardening | 2 | 133,504 | 133,505 | +1 | COUNTEREXAMPLE / FAIL | 0.17 | 0.43 | 35 | 596 |
| hardening | 3 | 7,992,298 | 7,992,299 | +1 | COUNTEREXAMPLE / FAIL | 9.62 | 56.70 | 1,232 | 5,580 |
| drop-weak | 2 | 4,457,709 | 4,457,710 | +1 | COUNTEREXAMPLE / FAIL | 6.56 | 18.00 | 449 | 1,786 |
| drop-weak | 3 | 2,029,179 | 2,029,180 | +1 | COUNTEREXAMPLE / FAIL | 3.13 | 15.00 | 309 | 1,444 |

`drop-sends2` at N=3 (351 M states) does not fit `-DCOLLAPSE` here (about 400 bytes per stored state at N=3, the vector
is 444-468 bytes of mostly small counters), so it was run with hash compaction (`-DHC4`): PASS, 335,162,930 states
stored, 4.5 % fewer than the 350,822,753 that exist, 2.39 G transitions, 1,550 s, 43 GB (`-w32`); Stateright: 442 s, 39
GB, exhaustive. The loss is what an effective 32-bit fingerprint predicts: a new state is falsely matched with
probability (stored states) / 2^32, which grows to 7.8 % at the end of this run, about 4 % on average, and each false
match also cuts the subtree below it. So this pass is not a complete proof; the N=3 LTL runs below (at most 49 M stored)
lose at most about 1 %.

### 7.2 Liveness properties

LTL formulas in `darc.pml` (`pan -a -N <name>`, with `-f` for weak fairness). Every property is checked on the
runs without a terminal safety violation, `([] SAFE) -> P`: a run that crashes (message after free, a LockAm on the
old item, an underflow) stops in the model, and that is a safety failure already reported by the safety run. A
free with live references is not terminal, so its consequences (the DARC-UPG2 hang) are liveness failures here.

| Name | Formula (after `([] SAFE) ->`) | Task item |
|---|---|---|
| `drop_term` | `[] (no handle anywhere && no Darc AM in flight -> <> every PE freed)` | (a) drop termination |
| `drop_done` | `<> every PE freed` (the program also gets there) | (a) |
| `conv_term` | `<> every PE converted` | (b) conversion termination |
| `lock_progP` | `[] (PE P waits for a lock -> <> granted)` | (c) lock progress, inside the protocols |
| `cons_termP` | `[] (PE P inside block_on_outstanding_inner -> <> it returns)` | (d) the consensus terminates |
| `loop_fin` | `<> [] no PE is in the five-barrier loop` (no infinite repeat rounds) | (d) |

Fairness: SPIN's weak fairness (`pan -f`) is per process: a process that stays enabled eventually moves. Here that
means: a PE's network progress eventually delivers a message addressed to it (`Net`), a runnable protocol task is
eventually polled (`Coll`), and the user program and received AMs eventually take their next step (`User`). Each
property is checked with no fairness and with weak fairness.

### 7.3 The lock alone, with clients that come back (`lock.pml`)

In `darc.pml` every PE takes one lock, so every request is granted as soon as the program terminates; starvation
needs clients that keep coming back. `lock.pml` keeps only the DistRwLock on rank 0: N clients (PE i, client 0 is
rank 0 itself) each loop forever: send a LockAm for a read or a write (the checker chooses, or `RMASK`/`WMASK` fix
the kinds), wait for the return, hold the guard, send the UnlockAm, wait for its return. Process `Am(i)` is client
i's AM task on rank 0. `LOCK_FIFO=0` is the code at `36a9c37d` (writer: CAS `writer`, then wait for `readers == 0`;
reader: wait for no writer, `readers += 1`, re-check, back off); `LOCK_FIFO=1` is GLA-SLOW1 fix A (`0f572e1f`).

| Name | Formula | Meaning |
|---|---|---|
| `dlf` | `[] (some client waits -> <> some client holds)` | deadlock freedom |
| `sfI` | `[] (client I waits -> <> client I holds)` | starvation freedom |
| `rsfI`, `wsfI` | the same for a read / a write request | reader / writer starvation |
| `ssfI`, `srsfI`, `swsfI` | `SF(I) -> ...`: the same, assuming strong fairness of `Am(I)` (enabled infinitely often => moves infinitely often), encoded in LTL with `_last`, plus `-f` | starvation under strong fairness |

Strong fairness is only assumed for the starving request's own task: assuming it for every task at once gives a
Buchi automaton of thousands of states. On the formulas with a `[]<>` antecedent, `pan -f` follows a very deep
path before it closes a cycle (`ssf1`/`srsf1` with mixed kinds reach the 10 M depth limit and then report the
cycle at depth 21-31); those runs are marked "depth-limit" and their verdict is the counterexample found. The
writers-only and one-writer/one-reader runs of the same properties finish normally.

### 7.4 Results

Darc model (`darc.pml`), every LTL property, without fairness (`none`) and with weak fairness (`wf`). Same node
as above; pan `-a [-f] -DNOREDUCE`. N=2 with `-DCOLLAPSE` (exhaustive); N=3 with `-DHC4` (hash compaction, which
can omit states, about 1 % at these sizes, so an N=3 pass is very likely but not a proof; `drop-weak` N=3
`cons_term0` and `cons_term2` with `-f` were repeated with `-DCOLLAPSE` and pass there too). States are pan's
stored states (under HC4 with `-f` they include the fairness copies, section 7.7). A FAIL without fairness that
passes with it is a fairness artefact (section 7.5). N=3 was run for the ten configurations below; the must-fail
C1, C4 and hardening configurations (already decided at N=2) and the three largest pass configurations
(`conv-weak`, `conv-full`, `drop-sends2`, 18-351 M safety states at N=3) were not. `drop-weak-s1` and
`drop-weak-s1-upg2` (a WeakDarc plus one send, N=2) are the largest liveness runs: with `-DCOLLAPSE` and `-f` they
exceed a 12 GB memory bound (marked INCOMPLETE, no counterexample found before it), so the `-f` runs of
`drop-weak-s1-upg2` were repeated with `-DHC4 -w30` and a 44 GB bound: four properties pass, at 137-622 M stored
fairness copies (where hash compaction may omit several per cent of them), and `loop_fin` hit the bound at 780 M. The other `-f` runs of `drop-weak-s1` (no guard) were not
run: `drop-weak` already shows the hang.

| Config | N | Property | Fairness | Result | States | Depth | RSS MB | s |
|---|---|---|---|---|---|---|---|---|
| drop | 2 | drop_term | none | PASS | 63,330 | 161 | 633 | 0.29 |
| drop | 2 | drop_term | wf | PASS | 63,330 | 161 | 633 | 0.37 |
| drop | 2 | drop_done | none | FAIL | 2,029 | 160 | 621 | 0.01 |
| drop | 2 | drop_done | wf | PASS | 43,214 | 187 | 632 | 1.88 |
| drop | 2 | cons_term0 | none | FAIL | 3,000 | 161 | 621 | 0.01 |
| drop | 2 | cons_term0 | wf | PASS | 84,682 | 230 | 634 | 1.83 |
| drop | 2 | cons_term1 | none | FAIL | 1,875 | 152 | 621 | 0.01 |
| drop | 2 | cons_term1 | wf | PASS | 84,382 | 213 | 634 | 1.83 |
| drop | 2 | loop_fin | none | FAIL | 3,330 | 161 | 621 | 0.02 |
| drop | 2 | loop_fin | wf | PASS | 74,550 | 243 | 634 | 3.92 |
| drop-sends2 | 2 | drop_term | none | PASS | 5,927,493 | 183 | 1,942 | 26.7 |
| drop-sends2 | 2 | drop_term | wf | PASS | 5,927,493 | 183 | 1,986 | 29.7 |
| drop-sends2 | 2 | drop_done | none | FAIL | 3,151 | 182 | 621 | 0.02 |
| drop-sends2 | 2 | drop_done | wf | PASS | 4,869,094 | 259 | 1,923 | 248 |
| drop-sends2 | 2 | cons_term0 | none | FAIL | 5,094 | 183 | 621 | 0.03 |
| drop-sends2 | 2 | cons_term0 | wf | PASS | 9,695,562 | 279 | 2,217 | 276 |
| drop-sends2 | 2 | cons_term1 | none | FAIL | 2,843 | 174 | 621 | 0.01 |
| drop-sends2 | 2 | cons_term1 | wf | PASS | 9,685,454 | 252 | 2,217 | 272 |
| drop-sends2 | 2 | loop_fin | none | FAIL | 4,895 | 183 | 622 | 0.03 |
| drop-sends2 | 2 | loop_fin | wf | PASS | 9,345,149 | 297 | 2,195 | 672 |
| drop-weak | 2 | drop_term | none | FAIL | 6,717 | 240 | 622 | 0.04 |
| drop-weak | 2 | drop_term | wf | FAIL | 2,136,350 | 349 | 1,007 | 68.2 |
| drop-weak | 2 | drop_done | none | FAIL | 6,717 | 240 | 622 | 0.04 |
| drop-weak | 2 | drop_done | wf | FAIL | 1,243,264 | 349 | 953 | 66.5 |
| drop-weak | 2 | cons_term0 | none | FAIL | 5,262 | 232 | 622 | 0.03 |
| drop-weak | 2 | cons_term0 | wf | PASS | 6,379,242 | 340 | 1,694 | 185 |
| drop-weak | 2 | cons_term1 | none | FAIL | 5,128 | 232 | 622 | 0.02 |
| drop-weak | 2 | cons_term1 | wf | PASS | 6,365,566 | 342 | 1,694 | 177 |
| drop-weak | 2 | loop_fin | none | FAIL | 10,084 | 241 | 623 | 0.08 |
| drop-weak | 2 | loop_fin | wf | PASS | 5,701,277 | 349 | 1,653 | 420 |
| drop-weak-upg2 | 2 | drop_term | none | FAIL | 2,662 | 166 | 621 | 0.01 |
| drop-weak-upg2 | 2 | drop_term | wf | PASS | 861,108 | 261 | 764 | 25.3 |
| drop-weak-upg2 | 2 | drop_done | none | FAIL | 2,662 | 166 | 621 | 0.01 |
| drop-weak-upg2 | 2 | drop_done | wf | PASS | 445,719 | 235 | 739 | 25.6 |
| drop-weak-upg2 | 2 | cons_term0 | none | FAIL | 3,881 | 167 | 621 | 0.02 |
| drop-weak-upg2 | 2 | cons_term0 | wf | PASS | 842,730 | 254 | 763 | 20.2 |
| drop-weak-upg2 | 2 | cons_term1 | none | FAIL | 2,414 | 158 | 621 | 0.02 |
| drop-weak-upg2 | 2 | cons_term1 | wf | PASS | 834,154 | 235 | 763 | 18.9 |
| drop-weak-upg2 | 2 | loop_fin | none | FAIL | 4,350 | 167 | 621 | 0.03 |
| drop-weak-upg2 | 2 | loop_fin | wf | PASS | 662,413 | 241 | 752 | 27.3 |
| drop-weak-s1 | 2 | drop_term | none | FAIL | 6,728 | 262 | 622 | 0.03 |
| drop-weak-s1 | 2 | drop_term | wf | INCOMPLETE(memory-limit) | 49,692,750 | 373 | 12,003 | 441 |
| drop-weak-s1 | 2 | drop_done | none | FAIL | 6,728 | 262 | 622 | 0.04 |
| drop-weak-s1 | 2 | drop_done | wf | INCOMPLETE(memory-limit) | 35,124,385 | 373 | 12,003 | 2110 |
| drop-weak-s1 | 2 | cons_term0 | none | FAIL | 5,273 | 254 | 622 | 0.03 |
| drop-weak-s1-upg2 | 2 | drop_term | none | FAIL | 3,215 | 190 | 621 | 0.02 |
| drop-weak-s1-upg2 | 2 | drop_term | wf | PASS | 136,581,170 | 313 | 14,555 | 375 |
| drop-weak-s1-upg2 | 2 | drop_done | none | FAIL | 3,215 | 190 | 621 | 0.02 |
| drop-weak-s1-upg2 | 2 | drop_done | wf | PASS | 622,491,080 | 305 | 36,805 | 2160 |
| drop-weak-s1-upg2 | 2 | cons_term0 | none | FAIL | 4,515 | 191 | 621 | 0.02 |
| drop-weak-s1-upg2 | 2 | cons_term0 | wf | PASS | 617,975,010 | 306 | 36,598 | 2220 |
| drop-weak-s1-upg2 | 2 | cons_term1 | wf | PASS | 603,763,620 | 310 | 35,947 | 2190 |
| drop-weak-s1-upg2 | 2 | loop_fin | wf | INCOMPLETE(memory-limit) | 779,778,950 | 351 | 44,004 | 4030 |
| conv-lock | 2 | conv_term | none | PASS | 226 | 113 | 621 | 0 |
| conv-lock | 2 | conv_term | wf | PASS | 226 | 113 | 621 | 0.01 |
| conv-lock | 2 | lock_prog0 | none | PASS | 994 | 134 | 621 | 0.01 |
| conv-lock | 2 | lock_prog0 | wf | PASS | 994 | 134 | 621 | 0 |
| conv-lock | 2 | lock_prog1 | none | PASS | 994 | 134 | 621 | 0 |
| conv-lock | 2 | lock_prog1 | wf | PASS | 994 | 134 | 621 | 0.01 |
| conv-lock | 2 | cons_term0 | none | PASS | 865 | 134 | 621 | 0.01 |
| conv-lock | 2 | cons_term0 | wf | PASS | 865 | 134 | 621 | 0 |
| conv-lock | 2 | cons_term1 | none | PASS | 865 | 134 | 621 | 0 |
| conv-lock | 2 | cons_term1 | wf | PASS | 865 | 134 | 621 | 0.01 |
| conv-lock | 2 | loop_fin | none | PASS | 797 | 134 | 621 | 0.01 |
| conv-lock | 2 | loop_fin | wf | PASS | 797 | 137 | 621 | 0.02 |
| conv-lock-fifo | 2 | conv_term | none | PASS | 210 | 108 | 621 | 0 |
| conv-lock-fifo | 2 | conv_term | wf | PASS | 210 | 108 | 621 | 0 |
| conv-lock-fifo | 2 | lock_prog0 | none | PASS | 752 | 125 | 621 | 0 |
| conv-lock-fifo | 2 | lock_prog0 | wf | PASS | 752 | 125 | 621 | 0 |
| conv-lock-fifo | 2 | lock_prog1 | none | PASS | 752 | 125 | 621 | 0 |
| conv-lock-fifo | 2 | lock_prog1 | wf | PASS | 752 | 125 | 621 | 0 |
| conv-lock-fifo | 2 | cons_term0 | none | PASS | 718 | 125 | 621 | 0.01 |
| conv-lock-fifo | 2 | cons_term0 | wf | PASS | 718 | 125 | 621 | 0 |
| conv-lock-fifo | 2 | cons_term1 | none | PASS | 718 | 125 | 621 | 0 |
| conv-lock-fifo | 2 | cons_term1 | wf | PASS | 718 | 125 | 621 | 0 |
| conv-lock-fifo | 2 | loop_fin | none | PASS | 650 | 125 | 621 | 0 |
| conv-lock-fifo | 2 | loop_fin | wf | PASS | 650 | 128 | 621 | 0.02 |
| conv-weak-small | 2 | conv_term | none | FAIL | 3,794 | 152 | 622 | 0.02 |
| conv-weak-small | 2 | conv_term | wf | PASS | 313,311 | 259 | 704 | 16.3 |
| conv-weak-small | 2 | cons_term0 | none | FAIL | 3,882 | 144 | 622 | 0.02 |
| conv-weak-small | 2 | cons_term0 | wf | PASS | 598,610 | 259 | 721 | 15.7 |
| conv-weak-small | 2 | cons_term1 | none | FAIL | 3,542 | 144 | 622 | 0.02 |
| conv-weak-small | 2 | cons_term1 | wf | PASS | 598,610 | 259 | 721 | 14.7 |
| conv-weak-small | 2 | loop_fin | none | FAIL | 6,772 | 155 | 622 | 0.05 |
| conv-weak-small | 2 | loop_fin | wf | PASS | 516,374 | 263 | 716 | 21.8 |
| conv-lock-drop | 2 | drop_term | none | PASS | 5,481 | 226 | 622 | 0.02 |
| conv-lock-drop | 2 | drop_term | wf | PASS | 5,481 | 226 | 622 | 0.06 |
| conv-lock-drop | 2 | drop_done | none | PASS | 3,649 | 225 | 622 | 0.03 |
| conv-lock-drop | 2 | drop_done | wf | PASS | 3,649 | 225 | 622 | 0.2 |
| conv-lock-drop | 2 | conv_term | none | PASS | 346 | 125 | 621 | 0.01 |
| conv-lock-drop | 2 | conv_term | wf | PASS | 346 | 125 | 621 | 0.01 |
| conv-lock-drop | 2 | lock_prog0 | none | PASS | 4,122 | 226 | 622 | 0.01 |
| conv-lock-drop | 2 | lock_prog0 | wf | PASS | 4,122 | 226 | 622 | 0.03 |
| conv-lock-drop | 2 | lock_prog1 | none | PASS | 4,162 | 226 | 622 | 0.01 |
| conv-lock-drop | 2 | lock_prog1 | wf | PASS | 4,162 | 226 | 622 | 0.02 |
| conv-lock-drop | 2 | cons_term0 | none | PASS | 5,822 | 226 | 622 | 0.04 |
| conv-lock-drop | 2 | cons_term0 | wf | PASS | 5,822 | 226 | 622 | 0.08 |
| conv-lock-drop | 2 | cons_term1 | none | PASS | 5,710 | 226 | 622 | 0.03 |
| conv-lock-drop | 2 | cons_term1 | wf | PASS | 5,710 | 226 | 622 | 0.07 |
| conv-lock-drop | 2 | loop_fin | none | PASS | 3,795 | 226 | 622 | 0.02 |
| conv-lock-drop | 2 | loop_fin | wf | PASS | 3,795 | 229 | 622 | 0.14 |
| conv-lock-drop-fifo | 2 | drop_term | none | PASS | 5,134 | 217 | 622 | 0.02 |
| conv-lock-drop-fifo | 2 | drop_term | wf | PASS | 5,134 | 217 | 622 | 0.06 |
| conv-lock-drop-fifo | 2 | drop_done | none | PASS | 3,302 | 216 | 622 | 0.02 |
| conv-lock-drop-fifo | 2 | drop_done | wf | PASS | 3,302 | 216 | 622 | 0.16 |
| conv-lock-drop-fifo | 2 | conv_term | none | PASS | 330 | 120 | 621 | 0 |
| conv-lock-drop-fifo | 2 | conv_term | wf | PASS | 330 | 120 | 621 | 0.01 |
| conv-lock-drop-fifo | 2 | lock_prog0 | none | PASS | 3,588 | 217 | 622 | 0.01 |
| conv-lock-drop-fifo | 2 | lock_prog0 | wf | PASS | 3,588 | 217 | 622 | 0.01 |
| conv-lock-drop-fifo | 2 | lock_prog1 | none | PASS | 3,612 | 217 | 622 | 0.01 |
| conv-lock-drop-fifo | 2 | lock_prog1 | wf | PASS | 3,612 | 217 | 622 | 0.02 |
| conv-lock-drop-fifo | 2 | cons_term0 | none | PASS | 5,367 | 217 | 622 | 0.03 |
| conv-lock-drop-fifo | 2 | cons_term0 | wf | PASS | 5,367 | 217 | 622 | 0.06 |
| conv-lock-drop-fifo | 2 | cons_term1 | none | PASS | 5,271 | 217 | 622 | 0.02 |
| conv-lock-drop-fifo | 2 | cons_term1 | wf | PASS | 5,271 | 217 | 622 | 0.06 |
| conv-lock-drop-fifo | 2 | loop_fin | none | PASS | 3,448 | 217 | 622 | 0.02 |
| conv-lock-drop-fifo | 2 | loop_fin | wf | PASS | 3,448 | 220 | 621 | 0.12 |
| conv-full | 2 | drop_term | none | PASS | 1,522,881 | 330 | 954 | 9.23 |
| conv-full | 2 | drop_term | wf | PASS | 1,522,881 | 330 | 965 | 22.7 |
| conv-full | 2 | drop_done | none | FAIL | 57,713 | 311 | 637 | 0.41 |
| conv-full | 2 | drop_done | wf | PASS | 1,135,410 | 329 | 942 | 76.9 |
| conv-full | 2 | conv_term | none | FAIL | 7,678 | 183 | 623 | 0.04 |
| conv-full | 2 | conv_term | wf | PASS | 378,323 | 260 | 728 | 21.8 |
| conv-full | 2 | lock_prog0 | none | PASS | 1,278,035 | 330 | 940 | 6.34 |
| conv-full | 2 | lock_prog0 | wf | PASS | 1,278,035 | 330 | 950 | 10.8 |
| conv-full | 2 | lock_prog1 | none | PASS | 1,289,155 | 330 | 941 | 6.24 |
| conv-full | 2 | lock_prog1 | wf | PASS | 1,289,155 | 330 | 951 | 9.62 |
| conv-full | 2 | cons_term0 | none | FAIL | 31,886 | 240 | 627 | 0.18 |
| conv-full | 2 | cons_term0 | wf | PASS | 1,884,677 | 330 | 987 | 45.6 |
| conv-full | 2 | cons_term1 | none | FAIL | 3,542 | 145 | 622 | 0.02 |
| conv-full | 2 | cons_term1 | wf | PASS | 1,858,405 | 330 | 986 | 41.6 |
| conv-full | 2 | loop_fin | none | FAIL | 63,316 | 312 | 637 | 0.45 |
| conv-full | 2 | loop_fin | wf | PASS | 1,380,238 | 346 | 956 | 71.3 |
| conv-full-upg2 | 2 | drop_term | none | PASS | 1,522,881 | 330 | 954 | 9.45 |
| conv-full-upg2 | 2 | drop_term | wf | PASS | 1,522,881 | 330 | 965 | 23.1 |
| conv-full-upg2 | 2 | drop_done | none | FAIL | 57,713 | 311 | 637 | 0.41 |
| conv-full-upg2 | 2 | drop_done | wf | PASS | 1,135,410 | 329 | 942 | 78.1 |
| conv-full-upg2 | 2 | conv_term | none | FAIL | 7,678 | 183 | 623 | 0.04 |
| conv-full-upg2 | 2 | conv_term | wf | PASS | 378,323 | 260 | 728 | 22.1 |
| conv-full-upg2 | 2 | lock_prog0 | none | PASS | 1,278,035 | 330 | 940 | 6.4 |
| conv-full-upg2 | 2 | lock_prog0 | wf | PASS | 1,278,035 | 330 | 950 | 11 |
| conv-full-upg2 | 2 | lock_prog1 | none | PASS | 1,289,155 | 330 | 941 | 6.42 |
| conv-full-upg2 | 2 | lock_prog1 | wf | PASS | 1,289,155 | 330 | 951 | 9.91 |
| conv-full-upg2 | 2 | cons_term0 | none | FAIL | 31,886 | 240 | 627 | 0.18 |
| conv-full-upg2 | 2 | cons_term0 | wf | PASS | 1,884,677 | 330 | 987 | 46.7 |
| conv-full-upg2 | 2 | cons_term1 | none | FAIL | 3,542 | 145 | 622 | 0.02 |
| conv-full-upg2 | 2 | cons_term1 | wf | PASS | 1,858,405 | 330 | 986 | 42.1 |
| conv-full-upg2 | 2 | loop_fin | none | FAIL | 63,316 | 312 | 637 | 0.45 |
| conv-full-upg2 | 2 | loop_fin | wf | PASS | 1,380,238 | 346 | 957 | 72.1 |
| c4fix-late-puts | 2 | drop_term | none | PASS | 495 | 113 | 621 | 0 |
| c4fix-late-puts | 2 | drop_term | wf | PASS | 495 | 113 | 621 | 0 |
| c4fix-late-puts | 2 | drop_done | none | PASS | 259 | 112 | 621 | 0 |
| c4fix-late-puts | 2 | drop_done | wf | PASS | 259 | 112 | 621 | 0.01 |
| c4fix-late-puts | 2 | cons_term0 | none | PASS | 472 | 113 | 621 | 0 |
| c4fix-late-puts | 2 | cons_term0 | wf | PASS | 472 | 113 | 621 | 0 |
| c4fix-late-puts | 2 | cons_term1 | none | PASS | 468 | 113 | 621 | 0.01 |
| c4fix-late-puts | 2 | cons_term1 | wf | PASS | 468 | 113 | 621 | 0 |
| c4fix-late-puts | 2 | loop_fin | none | PASS | 291 | 113 | 621 | 0 |
| c4fix-late-puts | 2 | loop_fin | wf | PASS | 291 | 116 | 621 | 0 |
| mf-c4-visible | 2 | drop_term | none | PASS | 439 | 109 | 621 | 0 |
| mf-c4-visible | 2 | drop_term | wf | PASS | 439 | 109 | 621 | 0 |
| mf-c4-visible | 2 | drop_done | none | PASS | 231 | 108 | 621 | 0.01 |
| mf-c4-visible | 2 | drop_done | wf | PASS | 231 | 108 | 621 | 0.01 |
| mf-c4-visible | 2 | cons_term0 | none | PASS | 416 | 109 | 621 | 0 |
| mf-c4-visible | 2 | cons_term0 | wf | PASS | 416 | 109 | 621 | 0 |
| mf-c4-visible | 2 | cons_term1 | none | PASS | 412 | 109 | 621 | 0 |
| mf-c4-visible | 2 | cons_term1 | wf | PASS | 412 | 109 | 621 | 0 |
| mf-c4-visible | 2 | loop_fin | none | PASS | 259 | 109 | 621 | 0 |
| mf-c4-visible | 2 | loop_fin | wf | PASS | 259 | 112 | 621 | 0.01 |
| mf-c4 | 2 | drop_term | none | FAIL | 101 | 112 | 621 | 0.01 |
| mf-c4 | 2 | drop_term | wf | FAIL | 101 | 112 | 621 | 0 |
| mf-c4 | 2 | drop_done | none | FAIL | 101 | 112 | 621 | 0 |
| mf-c4 | 2 | drop_done | wf | FAIL | 101 | 112 | 621 | 0 |
| mf-c4 | 2 | cons_term0 | none | FAIL | 77 | 109 | 621 | 0 |
| mf-c4 | 2 | cons_term0 | wf | FAIL | 77 | 111 | 621 | 0 |
| mf-c4 | 2 | cons_term1 | none | FAIL | 77 | 109 | 621 | 0 |
| mf-c4 | 2 | cons_term1 | wf | FAIL | 77 | 111 | 621 | 0.01 |
| mf-c4 | 2 | loop_fin | none | PASS | 3,516 | 195 | 621 | 0.02 |
| mf-c4 | 2 | loop_fin | wf | PASS | 3,516 | 198 | 621 | 0.14 |
| mf-c4-t2 | 2 | drop_term | none | FAIL | 101 | 112 | 621 | 0 |
| mf-c4-t2 | 2 | drop_term | wf | FAIL | 101 | 112 | 621 | 0 |
| mf-c4-t2 | 2 | drop_done | none | FAIL | 101 | 112 | 621 | 0 |
| mf-c4-t2 | 2 | drop_done | wf | FAIL | 101 | 112 | 621 | 0 |
| mf-c4-t2 | 2 | cons_term0 | none | FAIL | 77 | 109 | 621 | 0 |
| mf-c4-t2 | 2 | cons_term0 | wf | FAIL | 77 | 111 | 621 | 0 |
| mf-c4-t2 | 2 | cons_term1 | none | FAIL | 77 | 109 | 621 | 0 |
| mf-c4-t2 | 2 | cons_term1 | wf | FAIL | 77 | 111 | 621 | 0 |
| mf-c4-t2 | 2 | loop_fin | none | PASS | 12,279 | 277 | 624 | 0.07 |
| mf-c4-t2 | 2 | loop_fin | wf | PASS | 12,279 | 280 | 624 | 0.55 |
| mf-c4-t3 | 2 | drop_term | none | FAIL | 101 | 112 | 621 | 0 |
| mf-c4-t3 | 2 | drop_term | wf | FAIL | 101 | 112 | 621 | 0 |
| mf-c4-t3 | 2 | drop_done | none | FAIL | 101 | 112 | 621 | 0 |
| mf-c4-t3 | 2 | drop_done | wf | FAIL | 101 | 112 | 621 | 0 |
| mf-c4-t3 | 2 | cons_term0 | none | FAIL | 77 | 109 | 621 | 0 |
| mf-c4-t3 | 2 | cons_term0 | wf | FAIL | 77 | 111 | 621 | 0 |
| mf-c4-t3 | 2 | cons_term1 | none | FAIL | 77 | 109 | 621 | 0 |
| mf-c4-t3 | 2 | cons_term1 | wf | FAIL | 77 | 111 | 621 | 0.01 |
| mf-c4-t3 | 2 | loop_fin | none | PASS | 29,316 | 359 | 628 | 0.17 |
| mf-c4-t3 | 2 | loop_fin | wf | PASS | 29,316 | 362 | 628 | 1.37 |
| mf-c1 | 2 | drop_term | none | PASS | 82,703 | 243 | 637 | 0.39 |
| mf-c1 | 2 | drop_term | wf | PASS | 82,703 | 243 | 637 | 0.49 |
| mf-c1 | 2 | drop_done | none | FAIL | 2,094 | 162 | 621 | 0.01 |
| mf-c1 | 2 | drop_done | wf | PASS | 59,043 | 315 | 636 | 2.69 |
| mf-c1 | 2 | cons_term0 | none | FAIL | 3,431 | 163 | 621 | 0.01 |
| mf-c1 | 2 | cons_term0 | wf | PASS | 114,301 | 337 | 639 | 2.7 |
| mf-c1 | 2 | cons_term1 | none | FAIL | 1,860 | 154 | 621 | 0.01 |
| mf-c1 | 2 | cons_term1 | wf | PASS | 114,001 | 308 | 639 | 2.7 |
| mf-c1 | 2 | loop_fin | none | FAIL | 3,216 | 163 | 621 | 0.03 |
| mf-c1 | 2 | loop_fin | wf | PASS | 101,482 | 403 | 638 | 5.57 |
| hardening | 2 | drop_term | none | PASS | 117,949 | 245 | 645 | 0.51 |
| hardening | 2 | drop_term | wf | PASS | 117,949 | 245 | 645 | 0.6 |
| hardening | 2 | drop_done | none | FAIL | 8,755 | 244 | 623 | 0.05 |
| hardening | 2 | drop_done | wf | PASS | 88,329 | 353 | 644 | 3.76 |
| hardening | 2 | cons_term0 | none | FAIL | 6,467 | 236 | 622 | 0.04 |
| hardening | 2 | cons_term0 | wf | PASS | 166,882 | 344 | 648 | 3.62 |
| hardening | 2 | cons_term1 | none | FAIL | 6,235 | 236 | 622 | 0.03 |
| hardening | 2 | cons_term1 | wf | PASS | 166,426 | 346 | 648 | 3.54 |
| hardening | 2 | loop_fin | none | FAIL | 12,601 | 245 | 623 | 0.08 |
| hardening | 2 | loop_fin | wf | PASS | 142,038 | 353 | 647 | 7.21 |
| drop | 3 | drop_term | none | PASS | 3,559,949 | 251 | 2,293 | 21.5 |
| drop | 3 | drop_term | wf | PASS | 11,179,647 | 251 | 2,669 | 52.7 |
| drop | 3 | drop_done | none | FAIL | 9,670 | 250 | 2,157 | 0.06 |
| drop | 3 | drop_done | wf | PASS | 49,094,324 | 279 | 4,405 | 253 |
| drop | 3 | cons_term0 | none | FAIL | 15,118 | 251 | 2,157 | 0.08 |
| drop | 3 | cons_term0 | wf | PASS | 34,165,921 | 362 | 3,721 | 172 |
| drop | 3 | cons_term1 | none | FAIL | 8,033 | 240 | 2,157 | 0.05 |
| drop | 3 | cons_term1 | wf | PASS | 32,743,223 | 321 | 3,656 | 166 |
| drop | 3 | cons_term2 | none | FAIL | 7,981 | 240 | 2,157 | 0.05 |
| drop | 3 | cons_term2 | wf | PASS | 32,761,319 | 279 | 3,657 | 164 |
| drop | 3 | loop_fin | none | FAIL | 13,803 | 251 | 2,157 | 0.1 |
| drop | 3 | loop_fin | wf | PASS | 9,864,909 | 491 | 2,609 | 56.7 |
| drop-weak | 3 | drop_term | none | FAIL | 63,692 | 292 | 2,159 | 0.43 |
| drop-weak | 3 | drop_term | wf | PASS | 18,238,712 | 343 | 2,992 | 86.6 |
| drop-weak | 3 | drop_done | none | FAIL | 63,692 | 292 | 2,159 | 0.41 |
| drop-weak | 3 | drop_done | wf | PASS | 26,256,924 | 343 | 3,359 | 131 |
| drop-weak | 3 | cons_term0 | none | FAIL | 36,818 | 282 | 2,158 | 0.21 |
| drop-weak | 3 | cons_term0 | wf | PASS | 15,413,805 | 343 | 2,863 | 73.7 |
| drop-weak | 3 | cons_term1 | none | FAIL | 34,923 | 282 | 2,158 | 0.21 |
| drop-weak | 3 | cons_term1 | wf | PASS | 15,169,246 | 343 | 2,851 | 73.4 |
| drop-weak | 3 | cons_term2 | none | FAIL | 34,923 | 282 | 2,158 | 0.21 |
| drop-weak | 3 | cons_term2 | wf | PASS | 15,230,533 | 343 | 2,854 | 74.3 |
| drop-weak | 3 | loop_fin | none | FAIL | 74,720 | 407 | 2,160 | 0.55 |
| drop-weak | 3 | loop_fin | wf | PASS | 5,720,529 | 511 | 2,419 | 30.6 |
| drop-weak-upg2 | 3 | drop_term | none | FAIL | 13,131 | 250 | 2,157 | 0.08 |
| drop-weak-upg2 | 3 | drop_term | wf | PASS | 11,086,162 | 277 | 2,664 | 52.8 |
| drop-weak-upg2 | 3 | drop_done | none | FAIL | 13,131 | 250 | 2,157 | 0.09 |
| drop-weak-upg2 | 3 | drop_done | wf | PASS | 17,026,686 | 277 | 2,936 | 83.9 |
| drop-weak-upg2 | 3 | cons_term0 | none | FAIL | 20,114 | 251 | 2,158 | 0.12 |
| drop-weak-upg2 | 3 | cons_term0 | wf | PASS | 8,274,263 | 277 | 2,535 | 40.4 |
| drop-weak-upg2 | 3 | cons_term1 | none | FAIL | 10,576 | 240 | 2,157 | 0.06 |
| drop-weak-upg2 | 3 | cons_term1 | wf | PASS | 9,464,891 | 277 | 2,590 | 46.1 |
| drop-weak-upg2 | 3 | cons_term2 | none | FAIL | 10,576 | 240 | 2,157 | 0.07 |
| drop-weak-upg2 | 3 | cons_term2 | wf | PASS | 9,465,883 | 277 | 2,590 | 46.1 |
| drop-weak-upg2 | 3 | loop_fin | none | FAIL | 18,619 | 281 | 2,157 | 0.14 |
| drop-weak-upg2 | 3 | loop_fin | wf | PASS | 1,521,940 | 297 | 2,227 | 7.58 |
| conv-lock | 3 | conv_term | none | PASS | 4,620 | 189 | 2,157 | 0.02 |
| conv-lock | 3 | conv_term | wf | PASS | 76,915 | 189 | 2,160 | 0.25 |
| conv-lock | 3 | lock_prog0 | none | PASS | 20,038 | 210 | 2,158 | 0.1 |
| conv-lock | 3 | lock_prog0 | wf | PASS | 84,852 | 210 | 2,161 | 0.36 |
| conv-lock | 3 | lock_prog1 | none | PASS | 20,038 | 210 | 2,157 | 0.1 |
| conv-lock | 3 | lock_prog1 | wf | PASS | 87,392 | 210 | 2,161 | 0.37 |
| conv-lock | 3 | lock_prog2 | none | PASS | 20,038 | 210 | 2,158 | 0.1 |
| conv-lock | 3 | lock_prog2 | wf | PASS | 89,207 | 210 | 2,161 | 0.39 |
| conv-lock | 3 | cons_term0 | none | PASS | 15,997 | 210 | 2,157 | 0.07 |
| conv-lock | 3 | cons_term0 | wf | PASS | 26,727 | 210 | 2,158 | 0.11 |
| conv-lock | 3 | cons_term1 | none | PASS | 15,997 | 210 | 2,157 | 0.07 |
| conv-lock | 3 | cons_term1 | wf | PASS | 26,678 | 210 | 2,158 | 0.11 |
| conv-lock | 3 | cons_term2 | none | PASS | 15,997 | 210 | 2,157 | 0.06 |
| conv-lock | 3 | cons_term2 | wf | PASS | 26,627 | 210 | 2,158 | 0.11 |
| conv-lock | 3 | loop_fin | none | PASS | 15,249 | 210 | 2,157 | 0.11 |
| conv-lock | 3 | loop_fin | wf | PASS | 197,956 | 213 | 2,166 | 1.08 |
| conv-lock-fifo | 3 | conv_term | none | PASS | 3,786 | 180 | 2,157 | 0.02 |
| conv-lock-fifo | 3 | conv_term | wf | PASS | 56,333 | 180 | 2,159 | 0.18 |
| conv-lock-fifo | 3 | lock_prog0 | none | PASS | 13,832 | 197 | 2,157 | 0.06 |
| conv-lock-fifo | 3 | lock_prog0 | wf | PASS | 39,674 | 197 | 2,158 | 0.15 |
| conv-lock-fifo | 3 | lock_prog1 | none | PASS | 13,832 | 197 | 2,157 | 0.07 |
| conv-lock-fifo | 3 | lock_prog1 | wf | PASS | 40,598 | 197 | 2,159 | 0.16 |
| conv-lock-fifo | 3 | lock_prog2 | none | PASS | 13,832 | 197 | 2,157 | 0.06 |
| conv-lock-fifo | 3 | lock_prog2 | wf | PASS | 41,836 | 197 | 2,159 | 0.15 |
| conv-lock-fifo | 3 | cons_term0 | none | PASS | 11,929 | 197 | 2,157 | 0.05 |
| conv-lock-fifo | 3 | cons_term0 | wf | PASS | 21,966 | 197 | 2,158 | 0.09 |
| conv-lock-fifo | 3 | cons_term1 | none | PASS | 11,929 | 197 | 2,157 | 0.04 |
| conv-lock-fifo | 3 | cons_term1 | wf | PASS | 21,910 | 197 | 2,158 | 0.08 |
| conv-lock-fifo | 3 | cons_term2 | none | PASS | 11,929 | 197 | 2,157 | 0.05 |
| conv-lock-fifo | 3 | cons_term2 | wf | PASS | 21,849 | 197 | 2,158 | 0.08 |
| conv-lock-fifo | 3 | loop_fin | none | PASS | 11,181 | 197 | 2,157 | 0.07 |
| conv-lock-fifo | 3 | loop_fin | wf | PASS | 138,202 | 200 | 2,163 | 0.73 |
| conv-weak-small | 3 | conv_term | none | FAIL | 14,542 | 227 | 2,157 | 0.09 |
| conv-weak-small | 3 | conv_term | wf | PASS | 1,605,701 | 289 | 2,230 | 7.33 |
| conv-weak-small | 3 | cons_term0 | none | FAIL | 14,991 | 227 | 2,157 | 0.09 |
| conv-weak-small | 3 | cons_term0 | wf | PASS | 1,148,882 | 287 | 2,209 | 5.34 |
| conv-weak-small | 3 | cons_term1 | none | FAIL | 13,261 | 227 | 2,157 | 0.08 |
| conv-weak-small | 3 | cons_term1 | wf | PASS | 1,328,740 | 289 | 2,218 | 6.2 |
| conv-weak-small | 3 | cons_term2 | none | FAIL | 13,261 | 227 | 2,157 | 0.08 |
| conv-weak-small | 3 | cons_term2 | wf | PASS | 1,322,610 | 289 | 2,217 | 6.17 |
| conv-weak-small | 3 | loop_fin | none | FAIL | 23,861 | 353 | 2,158 | 0.2 |
| conv-weak-small | 3 | loop_fin | wf | PASS | 623,256 | 367 | 2,185 | 3.83 |
| conv-lock-drop | 3 | drop_term | none | PASS | 974,624 | 372 | 2,194 | 7.82 |
| conv-lock-drop | 3 | drop_term | wf | PASS | 4,273,093 | 372 | 2,352 | 24 |
| conv-lock-drop | 3 | drop_done | none | PASS | 631,745 | 371 | 2,181 | 5.92 |
| conv-lock-drop | 3 | drop_done | wf | PASS | 12,591,363 | 371 | 2,733 | 69.3 |
| conv-lock-drop | 3 | conv_term | none | PASS | 42,970 | 221 | 2,158 | 0.18 |
| conv-lock-drop | 3 | conv_term | wf | PASS | 628,172 | 221 | 2,185 | 1.78 |
| conv-lock-drop | 3 | lock_prog0 | none | PASS | 682,669 | 372 | 2,183 | 3.55 |
| conv-lock-drop | 3 | lock_prog0 | wf | PASS | 1,591,216 | 372 | 2,230 | 7.64 |
| conv-lock-drop | 3 | lock_prog1 | none | PASS | 689,855 | 372 | 2,183 | 3.53 |
| conv-lock-drop | 3 | lock_prog1 | wf | PASS | 1,749,853 | 372 | 2,237 | 8.09 |
| conv-lock-drop | 3 | lock_prog2 | none | PASS | 695,361 | 372 | 2,183 | 3.62 |
| conv-lock-drop | 3 | lock_prog2 | wf | PASS | 1,849,937 | 372 | 2,241 | 8.11 |
| conv-lock-drop | 3 | cons_term0 | none | PASS | 1,114,957 | 372 | 2,199 | 9.08 |
| conv-lock-drop | 3 | cons_term0 | wf | PASS | 6,185,513 | 372 | 2,440 | 34.1 |
| conv-lock-drop | 3 | cons_term1 | none | PASS | 1,094,106 | 372 | 2,199 | 8.89 |
| conv-lock-drop | 3 | cons_term1 | wf | PASS | 5,766,507 | 372 | 2,421 | 31.6 |
| conv-lock-drop | 3 | cons_term2 | none | PASS | 1,078,917 | 372 | 2,198 | 8.7 |
| conv-lock-drop | 3 | cons_term2 | wf | PASS | 5,266,484 | 372 | 2,398 | 28.4 |
| conv-lock-drop | 3 | loop_fin | none | PASS | 632,619 | 372 | 2,181 | 5.54 |
| conv-lock-drop | 3 | loop_fin | wf | PASS | 8,709,334 | 375 | 2,555 | 52.8 |
| conv-lock-drop-fifo | 3 | drop_term | none | PASS | 929,075 | 359 | 2,192 | 6.6 |
| conv-lock-drop-fifo | 3 | drop_term | wf | PASS | 4,263,233 | 359 | 2,352 | 22.1 |
| conv-lock-drop-fifo | 3 | drop_done | none | PASS | 580,965 | 358 | 2,179 | 4.67 |
| conv-lock-drop-fifo | 3 | drop_done | wf | PASS | 11,068,313 | 358 | 2,664 | 58.1 |
| conv-lock-drop-fifo | 3 | conv_term | none | PASS | 40,042 | 212 | 2,158 | 0.16 |
| conv-lock-drop-fifo | 3 | conv_term | wf | PASS | 538,757 | 212 | 2,181 | 1.43 |
| conv-lock-drop-fifo | 3 | lock_prog0 | none | PASS | 612,475 | 359 | 2,180 | 2.59 |
| conv-lock-drop-fifo | 3 | lock_prog0 | wf | PASS | 1,091,715 | 359 | 2,207 | 4.54 |
| conv-lock-drop-fifo | 3 | lock_prog1 | none | PASS | 617,466 | 359 | 2,180 | 2.62 |
| conv-lock-drop-fifo | 3 | lock_prog1 | wf | PASS | 1,187,946 | 359 | 2,211 | 4.72 |
| conv-lock-drop-fifo | 3 | lock_prog2 | none | PASS | 620,343 | 359 | 2,181 | 3.3 |
| conv-lock-drop-fifo | 3 | lock_prog2 | wf | PASS | 1,244,780 | 359 | 2,214 | 5.53 |
| conv-lock-drop-fifo | 3 | cons_term0 | none | PASS | 1,039,591 | 359 | 2,196 | 8.51 |
| conv-lock-drop-fifo | 3 | cons_term0 | wf | PASS | 5,693,752 | 359 | 2,417 | 30.7 |
| conv-lock-drop-fifo | 3 | cons_term1 | none | PASS | 1,020,092 | 359 | 2,196 | 8.35 |
| conv-lock-drop-fifo | 3 | cons_term1 | wf | PASS | 5,312,313 | 359 | 2,400 | 28.7 |
| conv-lock-drop-fifo | 3 | cons_term2 | none | PASS | 1,008,794 | 359 | 2,195 | 8.14 |
| conv-lock-drop-fifo | 3 | cons_term2 | wf | PASS | 4,760,960 | 359 | 2,375 | 25.8 |
| conv-lock-drop-fifo | 3 | loop_fin | none | PASS | 581,842 | 359 | 2,179 | 5.32 |
| conv-lock-drop-fifo | 3 | loop_fin | wf | PASS | 7,986,408 | 362 | 2,523 | 46.9 |
| c4fix-late-puts | 3 | drop_term | none | PASS | 28,423 | 197 | 2,158 | 0.19 |
| c4fix-late-puts | 3 | drop_term | wf | PASS | 168,854 | 197 | 2,164 | 0.77 |
| c4fix-late-puts | 3 | drop_done | none | PASS | 14,822 | 196 | 2,157 | 0.1 |
| c4fix-late-puts | 3 | drop_done | wf | PASS | 242,681 | 196 | 2,168 | 1.11 |
| c4fix-late-puts | 3 | cons_term0 | none | PASS | 28,749 | 197 | 2,158 | 0.2 |
| c4fix-late-puts | 3 | cons_term0 | wf | PASS | 148,310 | 197 | 2,163 | 0.68 |
| c4fix-late-puts | 3 | cons_term1 | none | PASS | 28,525 | 197 | 2,158 | 0.18 |
| c4fix-late-puts | 3 | cons_term1 | wf | PASS | 149,596 | 197 | 2,164 | 0.68 |
| c4fix-late-puts | 3 | cons_term2 | none | PASS | 28,365 | 197 | 2,158 | 0.2 |
| c4fix-late-puts | 3 | cons_term2 | wf | PASS | 153,526 | 197 | 2,164 | 0.7 |
| c4fix-late-puts | 3 | loop_fin | none | PASS | 15,007 | 197 | 2,157 | 0.06 |
| c4fix-late-puts | 3 | loop_fin | wf | PASS | 64,258 | 200 | 2,160 | 0.29 |
| mf-c4-visible | 3 | drop_term | none | PASS | 23,885 | 185 | 2,158 | 0.16 |
| mf-c4-visible | 3 | drop_term | wf | PASS | 125,795 | 185 | 2,162 | 0.54 |
| mf-c4-visible | 3 | drop_done | none | PASS | 12,553 | 184 | 2,157 | 0.09 |
| mf-c4-visible | 3 | drop_done | wf | PASS | 201,894 | 184 | 2,166 | 0.89 |
| mf-c4-visible | 3 | cons_term0 | none | PASS | 24,211 | 185 | 2,158 | 0.17 |
| mf-c4-visible | 3 | cons_term0 | wf | PASS | 105,252 | 185 | 2,162 | 0.45 |
| mf-c4-visible | 3 | cons_term1 | none | PASS | 23,987 | 185 | 2,158 | 0.16 |
| mf-c4-visible | 3 | cons_term1 | wf | PASS | 106,538 | 185 | 2,161 | 0.45 |
| mf-c4-visible | 3 | cons_term2 | none | PASS | 23,827 | 185 | 2,157 | 0.16 |
| mf-c4-visible | 3 | cons_term2 | wf | PASS | 110,468 | 185 | 2,162 | 0.46 |
| mf-c4-visible | 3 | loop_fin | none | PASS | 12,648 | 185 | 2,157 | 0.05 |
| mf-c4-visible | 3 | loop_fin | wf | PASS | 20,219 | 188 | 2,158 | 0.08 |

Lock model (`lock.pml`), N=2 and N=3 clients. "w0r1": client 0 only writes, client 1 only reads; "writers": both only
write. States are pan's stored states; RSS is mostly pan's fixed hash table and DFS stack (`-w26 -m10000000`); every run
takes under 15 s.

| Config | N | Property | Fairness | Result | States | Depth | RSS MB | s |
|---|---|---|---|---|---|---|---|---|
| lock-fifo0 | 2 | dlf | none | PASS | 512 | 322 | 1,048 | 0 |
| lock-fifo0 | 2 | dlf | wf | PASS | 512 | 322 | 1,048 | 0 |
| lock-fifo0 | 2 | sf0 | none | FAIL | 29 | 60 | 1,048 | 0 |
| lock-fifo0 | 2 | sf0 | wf | FAIL | 87 | 185 | 1,048 | 0 |
| lock-fifo0 | 2 | sf1 | none | FAIL | 18 | 30 | 1,048 | 0 |
| lock-fifo0 | 2 | sf1 | wf | FAIL | 54 | 117 | 1,048 | 0 |
| lock-fifo0 | 2 | rsf0 | none | FAIL | 29 | 60 | 1,048 | 0 |
| lock-fifo0 | 2 | rsf0 | wf | FAIL | 87 | 185 | 1,048 | 0 |
| lock-fifo0 | 2 | wsf0 | none | FAIL | 104 | 154 | 1,048 | 0 |
| lock-fifo0 | 2 | wsf0 | wf | FAIL | 114 | 248 | 1,048 | 0 |
| lock-fifo0 | 2 | rsf1 | none | FAIL | 18 | 30 | 1,048 | 0 |
| lock-fifo0 | 2 | rsf1 | wf | FAIL | 54 | 117 | 1,048 | 0 |
| lock-fifo0 | 2 | wsf1 | none | FAIL | 53 | 46 | 1,048 | 0 |
| lock-fifo0 | 2 | wsf1 | wf | FAIL | 61 | 90 | 1,048 | 0 |
| lock-fifo0 | 2 | ssf1 | wf | FAIL(depth-limit) | 5,000,020 | 9999999 | 1,620 | 3.2 |
| lock-fifo0 | 2 | srsf1 | wf | FAIL(depth-limit) | 5,000,020 | 9999999 | 1,620 | 3.17 |
| lock-fifo0 | 2 | swsf1 | wf | PASS | 1,152 | 360 | 1,048 | 0 |
| lock-fifo0 | 3 | dlf | none | PASS | 7,886 | 4266 | 1,049 | 0.01 |
| lock-fifo0 | 3 | dlf | wf | PASS | 7,886 | 4266 | 1,049 | 0.03 |
| lock-fifo0 | 3 | sf0 | none | FAIL | 145 | 294 | 1,048 | 0 |
| lock-fifo0 | 3 | sf0 | wf | FAIL | 811 | 1793 | 1,048 | 0.01 |
| lock-fifo0 | 3 | sf1 | none | FAIL | 29 | 62 | 1,048 | 0 |
| lock-fifo0 | 3 | sf1 | wf | FAIL | 594 | 1125 | 1,048 | 0.01 |
| lock-fifo0 | 3 | rsf0 | none | FAIL | 145 | 294 | 1,048 | 0.01 |
| lock-fifo0 | 3 | rsf0 | wf | FAIL | 811 | 1793 | 1,048 | 0 |
| lock-fifo0 | 3 | wsf0 | none | FAIL | 897 | 1248 | 1,048 | 0 |
| lock-fifo0 | 3 | wsf0 | wf | FAIL | 1,152 | 2878 | 1,048 | 0.01 |
| lock-fifo0 | 3 | rsf1 | none | FAIL | 29 | 62 | 1,048 | 0 |
| lock-fifo0 | 3 | rsf1 | wf | FAIL | 594 | 1125 | 1,048 | 0.01 |
| lock-fifo0 | 3 | wsf1 | none | FAIL | 264 | 160 | 1,048 | 0 |
| lock-fifo0 | 3 | wsf1 | wf | FAIL | 540 | 992 | 1,048 | 0.01 |
| lock-fifo0 | 3 | sf2 | none | FAIL | 18 | 32 | 1,048 | 0 |
| lock-fifo0 | 3 | sf2 | wf | FAIL | 628 | 1221 | 1,048 | 0 |
| lock-fifo0 | 3 | ssf1 | wf | FAIL(depth-limit) | 10,000,392 | 9999999 | 1,773 | 13.4 |
| lock-fifo0 | 3 | srsf1 | wf | FAIL(depth-limit) | 10,000,392 | 9999999 | 1,774 | 13.4 |
| lock-fifo0 | 3 | swsf1 | wf | PASS | 17,360 | 4596 | 1,049 | 0.03 |
| lock-fifo0-writers | 2 | sf0 | none | FAIL | 36 | 46 | 1,048 | 0 |
| lock-fifo0-writers | 2 | sf0 | wf | FAIL | 36 | 116 | 1,048 | 0 |
| lock-fifo0-writers | 2 | sf1 | none | FAIL | 30 | 30 | 1,048 | 0 |
| lock-fifo0-writers | 2 | sf1 | wf | FAIL | 30 | 66 | 1,048 | 0 |
| lock-fifo0-w0r1 | 2 | sf0 | none | FAIL | 41 | 46 | 1,048 | 0 |
| lock-fifo0-w0r1 | 2 | sf0 | wf | PASS | 146 | 114 | 1,048 | 0 |
| lock-fifo0-w0r1 | 2 | sf1 | none | FAIL | 28 | 34 | 1,048 | 0 |
| lock-fifo0-w0r1 | 2 | sf1 | wf | FAIL | 34 | 84 | 1,048 | 0.01 |
| lock-fifo0-w0r1 | 2 | ssf1 | wf | FAIL | 40 | 124 | 1,048 | 0 |
| lock-fifo0-writers | 2 | ssf1 | wf | PASS | 406 | 116 | 1,048 | 0 |
| lock-fifo1 | 2 | dlf | none | PASS | 264 | 198 | 1,048 | 0 |
| lock-fifo1 | 2 | dlf | wf | PASS | 264 | 198 | 1,048 | 0 |
| lock-fifo1 | 2 | sf0 | none | FAIL | 21 | 44 | 1,048 | 0 |
| lock-fifo1 | 2 | sf0 | wf | PASS | 248 | 198 | 1,048 | 0 |
| lock-fifo1 | 2 | sf1 | none | FAIL | 14 | 22 | 1,048 | 0 |
| lock-fifo1 | 2 | sf1 | wf | PASS | 248 | 198 | 1,048 | 0 |
| lock-fifo1 | 2 | rsf0 | none | FAIL | 21 | 44 | 1,048 | 0.01 |
| lock-fifo1 | 2 | rsf0 | wf | PASS | 212 | 198 | 1,048 | 0.01 |
| lock-fifo1 | 2 | wsf0 | none | FAIL | 73 | 116 | 1,048 | 0 |
| lock-fifo1 | 2 | wsf0 | wf | PASS | 210 | 198 | 1,048 | 0 |
| lock-fifo1 | 2 | rsf1 | none | FAIL | 14 | 22 | 1,048 | 0 |
| lock-fifo1 | 2 | rsf1 | wf | PASS | 212 | 198 | 1,048 | 0 |
| lock-fifo1 | 2 | wsf1 | none | FAIL | 35 | 34 | 1,048 | 0 |
| lock-fifo1 | 2 | wsf1 | wf | PASS | 210 | 198 | 1,048 | 0 |
| lock-fifo1 | 2 | ssf1 | wf | PASS | 720 | 198 | 1,048 | 0 |
| lock-fifo1 | 2 | srsf1 | wf | PASS | 618 | 198 | 1,048 | 0 |
| lock-fifo1 | 2 | swsf1 | wf | PASS | 609 | 198 | 1,048 | 0 |
| lock-fifo1 | 3 | dlf | none | PASS | 3,458 | 2170 | 1,048 | 0.01 |
| lock-fifo1 | 3 | dlf | wf | PASS | 3,458 | 2170 | 1,048 | 0 |
| lock-fifo1 | 3 | sf0 | none | FAIL | 89 | 182 | 1,048 | 0 |
| lock-fifo1 | 3 | sf0 | wf | PASS | 3,251 | 2170 | 1,048 | 0.01 |
| lock-fifo1 | 3 | sf1 | none | FAIL | 21 | 46 | 1,048 | 0 |
| lock-fifo1 | 3 | sf1 | wf | PASS | 3,251 | 2170 | 1,048 | 0 |
| lock-fifo1 | 3 | rsf0 | none | FAIL | 89 | 182 | 1,048 | 0 |
| lock-fifo1 | 3 | rsf0 | wf | PASS | 2,736 | 2170 | 1,048 | 0.01 |
| lock-fifo1 | 3 | wsf0 | none | FAIL | 389 | 422 | 1,048 | 0 |
| lock-fifo1 | 3 | wsf0 | wf | PASS | 2,725 | 2170 | 1,048 | 0 |
| lock-fifo1 | 3 | rsf1 | none | FAIL | 21 | 46 | 1,048 | 0 |
| lock-fifo1 | 3 | rsf1 | wf | PASS | 2,736 | 2170 | 1,048 | 0.01 |
| lock-fifo1 | 3 | wsf1 | none | FAIL | 169 | 122 | 1,048 | 0 |
| lock-fifo1 | 3 | wsf1 | wf | PASS | 2,725 | 2170 | 1,048 | 0.01 |
| lock-fifo1 | 3 | sf2 | none | FAIL | 14 | 24 | 1,048 | 0 |
| lock-fifo1 | 3 | sf2 | wf | PASS | 3,251 | 2170 | 1,048 | 0.01 |
| lock-fifo1 | 3 | ssf1 | wf | PASS | 9,469 | 2430 | 1,049 | 0.02 |
| lock-fifo1 | 3 | srsf1 | wf | PASS | 7,999 | 2430 | 1,048 | 0.02 |
| lock-fifo1 | 3 | swsf1 | wf | PASS | 7,933 | 2430 | 1,048 | 0.01 |
| lock-fifo1-writers | 2 | sf0 | none | FAIL | 29 | 34 | 1,048 | 0 |
| lock-fifo1-writers | 2 | sf0 | wf | PASS | 84 | 98 | 1,048 | 0 |
| lock-fifo1-writers | 2 | sf1 | none | FAIL | 25 | 22 | 1,048 | 0 |
| lock-fifo1-writers | 2 | sf1 | wf | PASS | 84 | 98 | 1,048 | 0 |
| lock-fifo1-w0r1 | 2 | sf0 | none | FAIL | 29 | 34 | 1,048 | 0 |
| lock-fifo1-w0r1 | 2 | sf0 | wf | PASS | 84 | 98 | 1,048 | 0 |
| lock-fifo1-w0r1 | 2 | sf1 | none | FAIL | 25 | 22 | 1,048 | 0 |
| lock-fifo1-w0r1 | 2 | sf1 | wf | PASS | 84 | 98 | 1,048 | 0 |
| lock-fifo1-w0r1 | 2 | ssf1 | wf | PASS | 245 | 100 | 1,048 | 0 |
| lock-fifo1-writers | 2 | ssf1 | wf | PASS | 245 | 100 | 1,048 | 0 |

### 7.5 Findings

**No new liveness bug in the Darc protocols with every fix and the DARC-UPG2 guard on.** In every pass
configuration, at N=2 and (where tractable, section 7.4) N=3, drop termination, conversion termination, lock
progress inside the protocols, termination of every `block_on_outstanding_inner` call and finiteness of the
five-barrier loop all hold under weak fairness.

1. **What needs fairness, and which kind.**
   - Nothing in the Darc protocols needs strong fairness; weak fairness of the PEs' tasks is enough everywhere.
   - The properties that fail without fairness all fail the same way, by an unfair cycle in the consensus loop:
     a Darc AM (or a re-sent one) is in flight, its receiver's network progress never delivers it, and every PE
     spins through the five barriers because the received-count sum never matches the sent total (trace:
     `drop-n2-drop_done-none.txt`, steps 88-114 repeat). With weak fairness of `Net` the AM is delivered and the
     loop exits. These are fairness artefacts, not bugs (`drop_done`, `cons_termP`, `loop_fin`, `conv_term` in
     every configuration with a send, an upgrade or a re-send).
   - `drop_term` (once no handle is left, everything frees) holds without fairness in every configuration except the
     `drop-weak*` ones: once nothing is in flight the loop converges in one more round. With a WeakDarc that can upgrade
     during the drop it needs weak fairness: "no handle left" is not final, since a WeakDarc may upgrade between
     `Darc::drop`'s `local_cnt -= 1` and its tail's `set_dropping` (own mode still Darc, so the DARC-UPG2 guard lets it
     through; the tail then sees `local_cnt == 1` and does not launch the drop, and the later drop of the upgraded
     handle does). That is correct behaviour; the property just needs the upgraded handle's AM delivered
     (`drop-weak-upg2-n2-drop_term-none.txt`).
   - Configurations without any send or WeakDarc (conv-lock(-fifo), conv-lock-drop(-fifo), c4fix-late-puts,
     mf-c4-visible) have no cycles at all; every property holds without fairness.
2. **DARC-UPG2 hang confirmed, and gone with the guard.** `drop-weak` (every existing fix, no guard): `drop_term`
   and `drop_done` fail under weak fairness at N=2 (an acceptance cycle that is a stuttering deadlock: PE 1 waits
   in DroppedWaitAM's final count loop for `dist_cnt == 0` forever) and the safety run reports the deadlock (the
   watchdog's invalid end). Trace `drop-weak-n2-drop_done-wf.txt`: PE 0's WeakDarc upgrades during PE 0's
   final count wait, the upgraded handle and a received one are dropped, the failed second upgrade step undoes
   its increment with a plain `fetch_sub` (darc.rs ~570-575) so the last local reference goes without
   `send_finished`, PE 0 frees with `ref_cnt[0][1] = 1` unreturned. With the guard (`drop-weak-upg2` at N=2 and N=3,
   `conv-full-upg2` at N=2) every property holds under weak fairness; `drop-weak-s1-upg2` (N=2, hash compaction)
   passes four of five, `loop_fin` incomplete. Stateright's
   new `eventually every PE freed` agrees (violated in `drop-weak` at N=2, holds with the guard). At N=3 the
   reduced configuration (one PE with a WeakDarc, two senders) reaches the bug only as its terminal safety
   violations (free with a live reference, then a message to the freed item), with no hang: the safety run
   reports no deadlock there, and under `([] SAFE) ->` every liveness property of `drop-weak` holds at N=3
   (Stateright's `eventually every PE freed` fails there only at the crashed terminal state).
3. **C4 (restart) is a real liveness failure, not a fairness one.** `mf-c4` (C4 unfixed, late mode puts, 1-3 timeouts):
   `drop_term`, `drop_done` and `cons_termP` fail with and without fairness (the deadlock of section 5; trace
   `mf-c4-n2-drop_done-wf.txt`). The restart rounds themselves do not livelock: `loop_fin` holds for 1, 2 and 3
   timeouts. With C4 fixed (`c4fix-late-puts`) everything holds, without fairness.
4. **C1 and the hardening tip** (`mf-c1`, and `hardening` with C1 threshold, C1 order and C4 unfixed but puts
   visible), N=2: they fail only through their terminal safety violations; with `([] SAFE) ->` every liveness
   property holds under weak fairness, i.e. neither adds a hang beyond the crash. The other must-fail switches
   (C1 order alone, H-1, GRWD-DROP1) were checked for safety only.
5. **Lock starvation (lock.pml), before GLA-SLOW1.** Deadlock-free without any fairness (someone always gets the
   lock). Not starvation-free:
   - a **writer** can starve under weak fairness: two writers race on the `writer` CAS and one can lose forever
     (`lock-fifo0-writers-n2-sf1-wf.txt`); its CAS is enabled only while the lock is free, so weak fairness does
     not force it. Under **strong** fairness of its own task it is granted (`writers ssf1`, `swsf1` hold);
   - a **reader** can starve **even under strong fairness** of its own task: it raises `readers` while the lock is
     free, a writer CASes `writer` in between, the reader re-checks, backs off, the writer gets the lock, and this
     repeats (`lock-fifo0-w0r1-n2-ssf1-wf.txt`). Its task moves infinitely often, so no scheduler fairness helps;
     only luck in timing does;
   - a writer never starves against readers alone (`w0r1 sf0` holds under weak fairness: the writer's CAS blocks
     new readers).
   **With GLA-SLOW1 fix A (FIFO, 0f572e1f) every request is granted under weak fairness**, readers and writers,
   N=2 and N=3, and `dlf` holds without fairness; it fails without fairness only because a client's own task may
   never be scheduled (`lock-fifo1-n2-sf1-none.txt`).

### 7.6 Do Lamellar's schedulers provide the fairness these results assume?

- **Weak fairness of tasks.** A waiting task in the runtime either parks on a waker or spins with
  `utils::yield_now`, which wakes itself and returns Pending, so the executor re-queues it behind the other ready
  tasks. Every runnable task is therefore polled again after finitely many other polls, as long as each worker
  thread keeps returning to its queue. That is weak fairness at the task level, and it is all the Darc protocols
  need. It breaks when a thread blocks outside the executor: GRWD-T1 (`block_on` on a single worker that never
  runs the spawned UnlockAm) is exactly a weak-fairness violation, and is out of this model's scope.
- **Weak fairness of message delivery.** The `Net` process stands for the lamellae progress (worker threads and
  the progress loop polling the fabric). A message that has been sent is delivered after finitely many polls on a
  healthy fabric; a put that stalls forever is the C4 scenario (`visible_puts = false`), and with C4 fixed the
  protocols tolerate it until it lands.
- **Strong fairness.** Not provided, and the results show it would not help the readers anyway: a spinning task
  sees the lock only at its own polls, and nothing aligns those with the moments the lock is free. With FIFO, a
  waiter is granted by the releasing task, so only weak fairness is needed; that is the right design (and the
  GLA-SLOW1 fix uses wakers, so the granted task is woken and polled).

### 7.7 SPIN and Stateright, for the paper

- **Effort.** The Stateright model (about 2,100 lines of Rust with tests) came first; the Promela model (about 900
  lines, a 200-line lock model, a 150-line driver and a 110-line trace formatter) was a translation of it, about half a
  day including the cross-check. Writing it from scratch would cost about as much as the Rust one: the work is in
  reading the code. Promela needed one structural decision for fairness: SPIN's weak fairness is per process, so the
  tasks that must not starve each other are separate processes (per PE: user program, protocol task, network), and every
  option is a `d_step` so that no intermediate states appear and states match Stateright's.
- **Expressiveness.** Stateright: invariants (`always`), reachability (`sometimes`) and `eventually` at terminal
  states only; no cycles, no fairness, so liveness stops at "no deadlock". SPIN: full LTL with weak fairness
  (`-f`), acceptance cycles; strong fairness and enabledness have to be written into the formula (`_last`, an
  enabledness predicate), which is cheap for one process and blows up for several.
- **Performance (safety, the same 33 state spaces).** Stateright BFS on 64 threads is 2-6x faster in wall time
  (largest common run: `mf-c4` N=3, 43.7 M states, 66 s vs 318 s) and uses 3-5x less memory (9.7 GB vs 27 GB;
  SPIN's state vector is 444-468 bytes at N=3 and `-DCOLLAPSE` gains little on a global-variable model). Per core
  SPIN is about 10x faster (one thread vs 64). The 351 M-state `drop-sends2` at N=3: Stateright 442 s, 39 GB,
  exhaustive; SPIN needed hash compaction: 1,550 s, 43 GB, and it stored 4.5 % fewer states than exist, so its
  pass there is not a complete proof.
- **Liveness cost.** With `-f`, pan's "stored" count under `-DCOLLAPSE` is the number of distinct model states
  (43,214 for `drop` at N=2 with `drop_done`, exactly the safety count without ghost bits), while under `-DHC4` it
  counts the fairness copies separately (`drop-weak` N=3 `cons_term0`: 2.7 M with collapse, 15.4 M with HC4, the
  same 118 M transitions), so state counts in the table are comparable only within one store. The cost of
  fairness and the nested cycle search shows in the transitions: 43 per state for that run, against 6.6 per
  state in the `drop-weak` N=3 safety run. Most runs take seconds to minutes (`drop-sends2` N=2 `loop_fin`,
  672 s; `drop` N=3 `drop_done`, 253 s, 4.3 GB); the WeakDarc-plus-send configuration at N=2 takes 36 minutes and
  37 GB per property with hash compaction, and `loop_fin` there did not fit 44 GB in 67 minutes. N=3 liveness is tractable for the small and medium configurations with hash
  compaction.
- **Counterexamples.** Stateright's BFS gives short traces with our own formatter; SPIN's DFS trails are long
  (100-350 steps) and need the formatter `trail2txt.py` to be readable, but they show the cycle explicitly.
- **Against MPI-Spin.** MPI-Spin models MPI calls in Promela with SPIN's process fairness; Lamellar's protocols
  are one-sided (puts, AMs) and asynchronous, which maps to message counts plus per-PE network processes here,
  not to MPI-Spin's channel primitives. The same weak-fairness-of-delivery assumption appears in both.

### 7.8 Running it

```sh
cd verification/darc-spin
export PATH=<spin-6.5.2>/bin:$PATH
./run-spin.sh list
./run-spin.sh drop 2 safety                                  # safety; SEENFLAG=-DSEEN for Stateright's counts
./run-spin.sh drop 2 ltl "drop_term drop_done loop_fin" "none wf"
MODEL=lock.pml LOCKFLAGS="-DLOCK_FIFO=1" ./run-spin.sh lock-fifo1 3 ltl "dlf sf0 sf1 sf2" "wf"
TRAILS=traces ./run-spin.sh drop-weak 2 ltl drop_done wf      # keeps the trail and a replay;
python3 -I trail2txt.py darc.pml 2 < traces/drop-weak-n2-drop_done-wf.spin-trace.txt
```

Large runs: `HASH` (pan `-w`), `STORE=hc4` (hash compaction), `MEMLIM`, `LIMIT` (timeout per run).

### 7.9 What remains

- **Larger N and bounds.** N=4 is out of reach for this encoding (the N=3 state vectors are already ~450 bytes);
  a symmetry reduction over the non-zero PEs, bit-packed counters (`unsigned x : 2`) and partial-order reduction
  with local variables would be the first steps. Liveness at N=3 for the largest configurations (`conv-weak`,
  `conv-full`, `drop-sends2`) and the must-fail C1/C4/hardening ones was not run.
- **loom** for the per-PE code: done for the counts, the DARC-UPG2 guard, C1, the lock and `block_on` (section 8);
  the generation handshake with a conversion running is still open (8.5).
- **The fixed code.** Both models follow the fix descriptions; the C1 and C4 fixes and the DARC-UPG2 guard should
  be re-checked against the darc-drop branch's code once it lands (the guard's exact placement matters: the model
  checks own mode at both upgrade steps).
- Strong fairness for several tasks at once (only the starving task's own was assumed), and the collective write
  lock (not modelled).

## 8. loom: the per-PE code (phase 3, 20 Dec 2026)

The Stateright and SPIN models treat each PE's counter updates as atomic steps. `darc-loom/` checks the other half:
the interleavings of one PE's threads (user threads dropping, upgrading and receiving Darcs, the drop AM, lock and
unlock AMs, the `block_on` loop) over the real sequence of atomic accesses. It is an extraction, not an
instrumentation: the relevant runtime code at hardening-0.9 `77320f1e` (C1-C7, DARC-UPG2, GLA-SLOW1 fix A,
GRWD-T1) copied into a standalone crate with loom's atomics, mutex, `AtomicWaker` and `UnsafeCell`.
`darc-loom/MAPPING.md` links each item to its runtime file and line and lists what was left out.

### 8.1 What is checked

| Target | Scenarios | Properties |
|---|---|---|
| 1. Local counts and the DARC-UPG2 guard | `upg-vs-drop` (upgrade racing the last local drop; the upgraded Darc is read and sent to PE 1), `two-drops-upg` (two last-but-one drops and an upgrade at once), `arrive-upg-vs-drop` (the last drop, a Darc arriving from PE 1 and dropped, and an upgrade, all at once) | the drop AM is launched exactly once; no Darc is made or alive after the consensus has ended; no item read races or follows the free (loom `UnsafeCell` + sentinel); the header is released exactly once; no count underflow; PE 1 gets every credit back (else its drop hangs); every wait of the drop AM finishes |
| 3. C1 threshold and increment order | `arrive-vs-drop` (a Darc from PE 1 arrives, is read and sent back while the last local Darc is dropped and the consensus runs) | as above, in particular: the consensus ends only with no live Darc on this PE |
| 2. DistRwLock and the FIFO queue | `lock-w-w`, `lock-r-w`, `lock-r-r-w`, `lock-w-r-w`, `lock-r-w-r` (2-3 requests on the lock-owner PE), `lock-cancel` (a queued request's LockAm future dropped while another waits behind it), `lock-collective-vs-reader` (a 2-PE collective write with its watcher and both arrival barriers, racing a reader), `read-guard-clones` | mutual exclusion (ghost occupancy and loom race detection on the data); grants in arrival order (ghost tickets); no lost wakeup (loom reports a deadlock if every thread is parked); the lock free and the queue empty at the end; exactly one UnlockAm per read guard |
| 4. GRWD-T1 `block_on` helps once | `block_on-yield` (single-thread executor, the future yields while waiting for an unlock AM that only `help` runs), `block_on-waker` (the future is woken by a worker thread at any point) | the loop finishes; the slot is never filled twice; no Runnable is left behind |

PE 0 is modelled with threads; PE 1 is an environment that has already dropped its handles and takes part in each
consensus barrier instantly from ghost counters. Each scenario has a must-fail twin with one fix removed (the
DARC-UPG2 guard, the failed-upgrade credit, the C1 threshold, the C1 order, the GRWD-T1 help-once).

### 8.2 Two loom limitations, and the workaround

1. loom models a `SeqCst` load, store or RMW as `AcqRel` (loom README, "Unsupported features"). The DARC-UPG2
   guard, the H-1 generation check and the C3 argument are store-then-load-of-the-other-location (Dekker) patterns
   that hold only under SeqCst; under loom's model every Darc scenario reported a false use after free or a
   consensus that ends with a live Darc. `src/sc.rs` puts an SC fence (which loom does model) before and after each
   access, which for an all-SeqCst program gives exactly the sequentially consistent executions.
2. **A loom defect:** an RMW (CAS or swap) on one thread racing a plain `store` on another can read the value from
   before the store while being ordered after it. The storing thread then reads the RMW's value back, so the RMW
   was not atomic. Found with minimal litmus tests (`tests/litmus.rs`, `store_vs_cas_plain_loom`,
   `store_vs_cas_changing`, run with `--ignored`), with loom 0.7.3 and 0.7.2, with and without fences; RMW against
   RMW is correct. The runtime has the pattern (`set_dropping`'s CAS against the drop AM's store of Dropped), and
   loom reported a drop AM hang that cannot happen. `src/sc.rs` makes every store a swap with the result dropped
   (a store under SeqCst). Worth reporting upstream; not done (no external posting from here).

With the `loom-acqrel` feature the fences and the swap are left out, so the effect of both can be measured (8.3).

The drop AM's consensus loop also needed a weak-fairness rule: an iteration in which no user thread moved is
followed by a wait for some user thread to move. Without it loom explores schedules in which the AM repeats
identical rounds while a message in flight is never delivered (the same fairness the SPIN results assume).

### 8.3 Results

| Check | Target | Expect | bound 1 | bound 2 | bound 3 | bound 4 | bound 5 |
|---|---|---|---|---|---|---|---|
| `upg-vs-drop` | 1 | pass | 10 it, 0.00 s | 49 it, 0.00 s | 390 it, 0.02 s | 1,581 it, 0.08 s | 5,229 it, 0.27 s |
| `two-drops-upg` | 1 | pass | 23 it, 0.00 s | 268 it, 0.01 s | 3,104 it, 0.17 s | 28,354 it, 1.57 s | 228,367 it, 12.80 s |
| `arrive-upg-vs-drop` | 1+3 | pass | 138 it, 0.01 s | 3,039 it, 0.23 s | 50,478 it, 3.86 s | 676,543 it, 52.60 s | 9,390,580 it, 741.54 s |
| `upg-vs-drop/no-guard` | 1 | must fail | 15 it, 0.00 s, **CE** | 52 it, 0.00 s, **CE** | 168 it, 0.01 s, **CE** | 402 it, 0.02 s, **CE** |  |
| `arrive-upg-vs-drop/no-credit` | 1 | pass | 138 it, 0.01 s | 3,039 it, 0.23 s | 49,985 it, 3.83 s | 652,428 it, 50.80 s |  |
| `arrive-upg-vs-drop/no-guard-no-credit` | 1 | must fail | 221 it, 0.02 s | 266 it, 0.02 s, **CE** | 2,669 it, 0.19 s, **CE** | 18,337 it, 1.30 s, **CE** |  |
| `arrive-vs-drop` | 3 | pass | 42 it, 0.00 s | 375 it, 0.03 s | 2,607 it, 0.18 s | 12,901 it, 0.89 s | 52,418 it, 3.63 s |
| `arrive-vs-drop/old-threshold` | 3 | must fail | 50 it, 0.00 s | 77 it, 0.00 s, **CE** | 299 it, 0.02 s, **CE** | 933 it, 0.06 s, **CE** |  |
| `arrive-vs-drop/old-order` | 3 | must fail | 46 it, 0.00 s | 79 it, 0.00 s, **CE** | 330 it, 0.02 s, **CE** | 1,104 it, 0.07 s, **CE** |  |
| `lock-w-w` | 2 | pass | 6 it, 0.00 s | 24 it, 0.00 s | 83 it, 0.00 s | 228 it, 0.01 s |  |
| `lock-r-w` | 2 | pass | 6 it, 0.00 s | 24 it, 0.00 s | 83 it, 0.00 s | 228 it, 0.01 s |  |
| `lock-r-r-w` | 2 | pass | 27 it, 0.00 s | 478 it, 0.02 s | 5,829 it, 0.20 s | 52,095 it, 1.83 s | 356,047 it, 12.47 s |
| `lock-w-r-w` | 2 | pass | 29 it, 0.00 s | 665 it, 0.02 s | 9,637 it, 0.34 s | 90,151 it, 3.22 s | 608,925 it, 21.49 s |
| `lock-r-w-r` | 2 | pass | 26 it, 0.00 s | 463 it, 0.02 s | 5,860 it, 0.20 s | 52,620 it, 1.85 s | 358,918 it, 12.45 s |
| `lock-cancel` | 2 | pass | 24 it, 0.00 s | 335 it, 0.01 s | 4,003 it, 0.13 s | 37,725 it, 1.28 s | 264,218 it, 8.93 s |
| `lock-collective-vs-reader` | 2 | pass | 2,360 it, 0.08 s | 64,932 it, 2.32 s | 912,837 it, 32.54 s | 8,625,961 it, 312.17 s |  |
| `read-guard-clones` | 2 | pass | 2 it, 0.00 s | 4 it, 0.00 s | 4 it, 0.00 s | 4 it, 0.00 s |  |
| `block_on-yield` | 4 | pass | 3 it, 0.00 s | 5 it, 0.00 s | 6 it, 0.00 s | 6 it, 0.00 s | 6 it, 0.00 s |
| `block_on-waker` | 4 | pass | 10 it, 0.00 s | 33 it, 0.00 s | 77 it, 0.00 s | 157 it, 0.00 s | 246 it, 0.00 s |
| `block_on-yield/no-help-once` | 4 | must fail | 1 it, 0.00 s, **CE** | 1 it, 0.00 s, **CE** | 1 it, 0.00 s, **CE** | 1 it, 0.00 s, **CE** |  |
| `block_on-waker/no-help-once` | 4 | pass | 10 it, 0.00 s | 33 it, 0.00 s | 77 it, 0.00 s | 157 it, 0.00 s |  |

`it` = loom executions explored (iterations), wall time on one node (AMD EPYC 7543, loom is single-threaded),
**CE** = counterexample (expected for every must-fail; at bound 1 three must-fails are not yet reached). Iteration
counts are deterministic. Whole runs (all 21 checks): bound 1 0.13 s, bound 2 2.9 s, bound 3 42 s, bound 4 7 min 8 s
(312 s of it `lock-collective-vs-reader`), peak RSS 3 MB, 9 MB, 88 MB and 810 MB. Bound 5 was run for the 10 checks
expected to finish within 20 minutes, from the same source before `cargo fmt` (bounds 1-4 were rerun from the
commit and gave the same iteration counts as before it). Bound-2 counterexample traces:
`darc-loom/traces/mustfail-bound2.txt`.

Without the workarounds (`--features loom-acqrel`, bound 2), 7 of the 15 checks that must pass report a
counterexample: all five Darc checks (a false use after free, a consensus ending with a live Darc, or a hang) and
both `block_on-waker` checks (a lost wake). The lock checks are unaffected (their state changes are made under the
queue mutex). Every must-fail still fails. So for this code, loom without the SC workaround is not usable: it
cannot tell the guarded code from the unguarded.

### 8.4 Findings

- **No bug in the runtime at 77320f1e** in the extracted code, at preemption bound 4 for every check and bound 5
  for most. The DARC-UPG2 guard holds against every interleaving of upgrade, last drop, arrival and the drop AM;
  the C1 order and threshold hold; the FIFO lock is mutually exclusive, FIFO, and loses no wakeup with 2-3 threads,
  under cancellation and with a collective write; the `block_on` slot is never double-filled.
- Every must-fail is found at preemption bound 2 or lower (bound 1 for the missing guard and GRWD-T1), with short
  traces that match the Stateright counterexamples:
  - no guard: the drop AM ends the consensus, then `upgrade` (still `valid`) makes a Darc;
  - C1 old order: the arrival's `ref_cnt` increment is seen by iteration 1, iteration 2's threshold wait passes with
    `local_cnt` 0 and its `send_finished` returns the credit, the snapshot window sees no change, and the loop ends
    before the arrival's `local_cnt` increment (the Stateright trace, now on the real access order);
  - C1 old threshold: the consensus ends while the arrived Darc is alive (and has just been sent to PE 1);
  - GRWD-T1 removed: one execution suffices: the yielding future refills the slot every round and `help` never runs.
- **The failed-upgrade credit is not needed on this PE once the guard is in** (`arrive-upg-vs-drop/no-credit`
  passes up to bound 4). With the guard, a failed upgrade can bring `local_cnt` back to 0 only while the drop AM is
  still before or inside the consensus loop, and the AM's next threshold wait is followed by `send_finished`; after
  the consensus has ended no received reference is left to return. The credit stays useful as defence in depth.
  Without the guard the credit matters (Stateright's N=2 hang), but loom stops at the earlier violation.
- `block_on-waker/no-help-once` passes: the help-once matters only for a future that wakes itself.

### 8.5 What is not extracted

The H-1 generation handshake with a conversion running (the generation is read but never changes), team Darcs
(`extra_cnt` 6), `release_unclaimed` (C3), `await_all` and the per-Darc barrier (PE 1 is instantaneous), the
mode-word puts arriving late (C4), the requesting PE's side of the lock AMs, and async_task itself (the `block_on`
check uses a re-implementation of its documented state machine). More than one PE with real threads would exceed
loom's limit of 5 threads per model.

## 9. UCX start-up/teardown progress (UCX-OOB1/F1, UCX-TEARDOWN2), 22 Dec 2026

`ucx-progress-model/` is a Stateright model, built the same way as `darc-model/`, with the same toolchain, Stateright
version, `run.sh` and output format. It asks one question: with AM-emulated RMA (UD lanes, which UCX uses when RC
drops out above its endpoint cap), can the PEs get stuck waiting for each other's UCX progress between
`UcxWorld::new` and the end of `UcxWorld::final_teardown`? It follows three versions of
the runtime on `runtime/ucx-hard-0.9`: before F1 (`ff92137c^`), with F1 (`f2107df0`), and with the UCX-TEARDOWN2 fix
on top. The fix makes `UcxWorld::barrier`/`pmi_barrier` progress (`progress_through_barrier`), and its follow-up
makes `drop_barrier`'s spin progress. The hangs it models were seen at 512 PEs (32 nodes) with RC + UD lanes.

### 9.1 What is modelled

N PEs (2-4 checked; 5 attempted, out of memory). Each PE runs a fixed program. Every step carries the name of the code it stands for,
and the traces print that name:

- **World build** (`fabric.rs` `UcxWorld::new` ~292-500, `comm.rs` `UcxComm::new`). The warm-up puts to every peer
  and `warmup_flush_all`. The progressing barrier after the warm-up (~408). The bare PMI barrier after the initial
  allocations (~461). The `world.barrier()` calls at ~475/~479/~482. Two UCC OOB allgathers, one in `UccContext::new`
  and one in `UccTeam::new`. The `UcxComm::new` barrier. Then the worker threads start.
- **UCC OOB allgather** (`ucc.rs` `oob_collective` ~1086-1197), root-serial. Root: spin on every PE's flag, a
  blocking get of each PE's data, data puts plus `wait_rma`, flag puts plus `wait_rma`. Others: a flag put to root,
  a spin on root's flag, then (F1 only) `wait_rma`.
- **User program**: one Lamellar world barrier. `barrier.rs` `barrier_internal` puts its flags, calls `wait_rma`, and
  spins with `flush_all`. The model collapses the dissemination rounds into one all-to-all round.
- **`LamellarWorld::drop`** (`lamellar_world.rs` ~649-698): team barrier, `wait_all`, team barrier, then
  `LamellarTeamRT::destroy` (`lamellar_team.rs` ~1220-1262), which does:
  - `wait_all`, `quiesce` (a flush) and `lamellae.comm().barrier()`;
  - `put_dropped`: a flag put to every PE, itself included, then `wait_all`;
  - `drop_barrier`: a spin until every PE's flag is in;
  - `lamellae.shutdown()` and `scheduler.shutdown()`.

  After `destroy`: the lamellae barrier (`lamellar_world.rs` ~690), the `UcxComm::drop` barrier, `final_teardown`'s
  two `pmi_barrier`s (~1338, ~1371), and `close_endpoints` (start every close, progress until all are done, then
  `progress_through_barrier`).

Operations:

- **AM-emulated** (`emulated = true`). A progress step of the target delivers a put: its AM handler runs and the flag
  lands. The put is complete, as far as the initiator's flush can see, either in that same progress call (`inline`)
  or only in a later progress call of the target (deferred). Both choices are explored. Deferral stands for the
  completion the initiator's flush waits for: the UCP software-RMA reply, or the answer to the ack request that UD's
  flush sends when the last ack is missing (`uct/ib/ud/base/ud_ep.c` `uct_ud_ep_flush_nolock` ~1191-1198, vendored
  UCX 1.20.0). A get is served in one target progress step.
- **Hardware RMA** (`emulated = false`, RC/DC). The network completes an operation without progress on either side.

Who progresses:

- **Main-thread waits.** There are three wait kinds:
  - progressing: F1's OOB spin loops, the Lamellar barrier spin, `progress_through_barrier`, and a flush while it has
    its own operations outstanding;
  - flush-spin: the OOB loops before F1, which call `wait_rma`. They progress only while this PE has operations of
    its own outstanding, because a flush with nothing outstanding returns without progress;
  - none: `drop_barrier`'s atomic loads, a bare PMI barrier, and a PE that has exited.
- **PMI barrier.** A PE leaves a barrier instance once every PE has entered it.
- **Background progress (`bg_progress`).** From the start of the worker threads until `destroy` shuts down the
  lamellae and the scheduler, a PE progresses whatever its main thread does. Two things provide it in the code: the
  command queue's receive task calls `background_flush` while the lamellae is active (`command_queues.rs` ~992-1033),
  and idle workers call the progress hook (`scheduler/work_stealing.rs` ~240-256). Nothing provides it during the
  world build, because the scheduler starts after the fabric. The UCX async thread is not an actor. The stacks show it
  only in `epoll_wait`, and changing the UD timer tick did not change the hang, so it delivers nothing in the model.

Configurations (`configs` in `src/lib.rs`):

| Config | Code | F1 OOB progress | World/PMI barriers progress | RMA |
|---|---|---|---|---|
| `base-f1` | before `ff92137c` | no (flush-spin) | no | emulated |
| `base-teardown2` | `f2107df0` | yes | no (bare `pmi.barrier`) | emulated |
| `fixed` | TEARDOWN2 fix | yes | yes (`progress_through_barrier`) | emulated |
| `*-rc` | the same three | | | hardware |
| `fixed-nobg` | TEARDOWN2 fix, but no background progress | yes | yes | emulated |
| `fixed2` | TEARDOWN2 fix plus follow-up: `flush_all()` in `drop_barrier`'s spin | yes | yes | emulated |
| `fixed2-nobg` | fix plus follow-up, worker threads stop progressing at `scheduler.begin_shutdown()` | yes | yes | emulated |

Properties:

- **`always` "no deadlock"**: a state without successors is one where every PE has exited. Two variants split it by
  phase, "in the world build" and "after the world build". The split is there because a start-up deadlock is shorter
  and would otherwise hide the teardown one in the BFS.
- **`always` progress rule**: no PE is stuck in a wait that makes no progress, or has exited, while an emulated
  operation targeting it is unacknowledged. This is the general rule that F1 and TEARDOWN2 enforce. It implies "no
  deadlock" here, and it is stronger: it also flags a non-progressing wait that happens to be released later.
- **`eventually` "every PE exits"**: bounded, as in the Darc model. The model has no cycles, so every maximal path
  ends.
- **`sometimes` reachability checks**: world built; every PE exits; a put delivered but not acknowledged; a PE past
  `drop_barrier` while a peer is still in `put_dropped`'s flush. The last one is the TEARDOWN2 race window, which the
  fixed code still reaches but survives.

### 9.2 What is not modelled

- UCX internals: lanes, the UD window and retransmit timing, the UD async timer, UCP requests, the CMPL protocol
  details, endpoint wire-up. "Inline or deferred completion" is the whole abstraction of them. Message loss and
  timeouts are not modelled, so the model has no timing either: a deferred completion waits for the target's next
  progress, however long that takes.
- Data, addresses and UCC itself. Only the flag words and the program order matter.
- The real barrier algorithm: the Lamellar barrier is one all-to-all round instead of dissemination rounds. Active
  messages, team counters in `wait_all`, sub-teams, the xpmem barrier (~1360), and the single extra progress pass
  that F1 added to an inline `Worker::wait_all`. Leaving that pass out is conservative: it may serve nothing.
- `base-f1` keeps the `f2107df0` teardown (F7 `wait_rma`, F8 `close_endpoints`). Its start-up deadlock comes first in
  any case.
- Threads within a PE, other than the background-progress switch. Panics and `LAMELLAR_PANIC_ABORT`.

### 9.3 Results

One node (AMD EPYC 7502, 16 checker threads), rustc 1.100.0, stateright
0.31.0, release build, BFS. "Unique" counts distinct states and "Depth" is the longest path. The BFS stops
once every property has a discovery, so a must-fail configuration's count can be below a full exploration.

| Config | N | States | Unique | Depth | s | RSS MB | Verdict |
|---|---|---|---|---|---|---|---|
| fixed | 2 | 821 | 466 | 131 | 0.00 | 2 | pass |
| fixed | 3 | 88,413 | 18,746 | 222 | 0.05 | 7 | pass |
| fixed | 4 | 103,360,401 | 9,929,498 | 323 | 22.4 | 2,179 | pass |
| fixed-rc | 2 / 3 / 4 | 577 / 11,188 / 741,907 | 354 / 3,920 / 143,682 | 131 / 218 / 317 | 0.26 (N=4) | 32 | pass |
| base-teardown2-rc | 2 / 3 / 4 | as fixed-rc | as fixed-rc | | 0.28 (N=4) | 32 | pass |
| base-f1-rc | 2 / 3 / 4 | 567 / 11,080 / 741,087 | 348 / 3,874 / 143,412 | 129 / 214 / 311 | 0.28 (N=4) | 35 | pass |
| base-f1 | 2 | 66 | 45 | 20 | 0.00 | 2 | **deadlock in the world build** (19 steps) |
| base-f1 | 3 | 6,280 | 1,423 | 33 | 0.00 | 2 | same (32 steps) |
| base-f1 | 4 | 7,573,328 | 710,453 | 48 | 2.3 | 135 | same (47 steps) |
| base-teardown2 | 2 | 813 | 466 | 131 | 0.00 | 2 | **deadlock after the build** (102 steps) and **in the build** (54) |
| base-teardown2 | 3 | 88,147 | 18,746 | 220 | 0.05 | 8 | same (172 / 89 steps) |
| base-teardown2 | 4 | 100,947,703 | 9,792,747 | 323 | 21.7 | 2,136 | same (262 / 127 steps) |
| fixed-nobg | 2 / 3 / 4 | 617 / 69,633 / 92,999,057 | 415 / 17,674 / 9,648,277 | 132 / 224 / 320 | 19.7 (N=4) | 2,080 | **deadlock after the build** (98 / 174 / 245 steps) |
| fixed2 | 2 | 821 | 466 | 131 | 0.00 | 2 | pass |
| fixed2 | 3 | 88,413 | 18,746 | 221 | 0.06 | 7 | pass |
| fixed2 | 4 | 103,360,401 | 9,929,498 | 321 | 22.7 | 2,027 | pass |
| fixed2-nobg | 2 | 829 | 478 | 133 | 0.00 | 2 | pass |
| fixed2-nobg | 3 | 88,656 | 19,214 | 225 | 0.06 | 7 | pass |
| fixed2-nobg | 4 | 103,678,617 | 10,043,018 | 333 | 22.7 | 2,578 | pass |

The `fixed2` rows are from a later run on the same node type with 16 threads, after the follow-up was added.

N=5 (32 threads, 200 GB) did not finish. It was still on its first configuration (`fixed`) at 207 GB
resident after 15 min, and it was cancelled (unique states grew about 530x from N=3 to N=4). Symmetry reduction
over the non-root PEs (Stateright supports it) would be the way to reach N=5. The bugs need only N=2.

Every `pass` configuration reaches "every PE exits" and its reachability checks, and every `always` and `eventually`
property holds in it. Each must-fail configuration also violates the progress rule and "every PE exits". With
hardware RMA, all three code versions pass. Emulation is what makes the barrier kind matter, as in the observed hangs.
`cargo test --release` runs 13 tests (N=2 and N=3, pass and must-fail, including the shape of each counterexample's
final state) in 3 s on a login node.

### 9.4 Counterexamples (N=2 unless stated; full traces in `traces/`, written by `run.sh`)

**base-f1, the start-up deadlock (UCX-OOB1).** All PEs pass the warm-up and the start-up barriers. Then PE 1 puts its
flag to root and spins on root's flag. Root spins on PE 1's flag with nothing of its own outstanding, so its
`wait_rma` returns without progress, and PE 1's flag is never delivered. PE 1's flush progresses, but it waits for
root. Final state at N=4, matching the stacks of the start-up hang (every PE in `oob_collective`, in `wait_rma` → `Worker::wait_all`):

```
PE0: UccContext::new OOB allgather  Wait{FlushSpin}  out=0 in=3  WAIT(no progress)
PE1..3: UccContext::new OOB allgather  Wait{FlushSpin} on root's flag  out=1  WAIT(progressing)
in flight: PE1/2/3 -> PE0 flag puts, not delivered
```

**base-teardown2, the teardown deadlock (UCX-TEARDOWN2).** It is steps 93-102 of 102, after a clean build and a clean
`destroy` barrier:

```
 93. PE0 put_dropped puts (to PE0 itself: lands; to PE1: in flight)
 94. PE0 put_dropped wait_all                      WAIT(progressing), bg=on
 95. PE1 put_dropped puts
 96. PE1 put_dropped wait_all                      WAIT(progressing), bg=on
 97. PE1 progresses: PE0's flag lands, completion deferred
 98. PE0 progresses: PE1's flag lands, completed inline
 99. PE1 has every flag: leaves drop_barrier
100. PE1 lamellae.shutdown + scheduler.shutdown    bg=off
101-102. PE1 enters the lamellae barrier (lamellar_world.rs ~690), a bare PMI fence: WAIT(no progress)
final: PE0 in put_dropped's wait_all (out=1), waiting for the completion that only PE1's progress can send;
       PE1 in the PMI fence, waiting for PE0.
```

At N=4 it is the same, with one PE in `put_dropped`'s flush (its puts to two PEs delivered, not completed, worker
threads still on) and three PEs in the lamellae PMI barrier. That matches the stacks of the teardown hang: 48-59 PEs had a worker
thread in `put_dropped` → `Worker::wait_all`, spinning in `ucp_worker_progress`, and the rest were in
`Pmi2::barrier`. The model also settles which barrier those PEs were in. It must be the
lamellae barrier at `lamellar_world.rs` ~690. The `destroy` barrier (~1248) comes before `put_dropped`, so every PE
has passed it before any flag is put.

### 9.5 Findings

- **The fix holds at N = 2, 3, 4**, with emulated and hardware RMA, under every ordering of delivery and inline or
  deferred completion: no deadlock, every PE exits, and the progress rule holds.
- **`f2107df0` also has a start-up instance of TEARDOWN2, not seen in the runs.** A non-root PE sees root's OOB flag,
  finishes its own `wait_rma`, and enters the bare `world.barrier()` after the OOB allgather (here after `UccTeam::new`,
  into `UcxComm::new`'s barrier; after `UccContext::new` it is ~479). Meanwhile root's final `wait_rma` waits for that
  PE to complete root's flag put. It needs the completion to be deferred. At start-up, with one flag per peer, that
  is evidently rare: start-up passed 8/8 at 512 PEs and in every run with RC capped. These barriers are `UcxWorld::barrier`,
  so the TEARDOWN2 fix already covers them.
- **The fix relies on background progress during `drop_barrier`** (`fixed-nobg`). `drop_barrier`'s spin calls no
  progress. A PE that finishes its own `put_dropped` flush before a peer's flag reaches it is served only by its worker
  threads: the command queue's `background_flush` and the progress hook, which run until `lamellae.shutdown()`.
  Without them the fixed code deadlocks there. Final state at N=4: two PEs in `drop_barrier`, two in `put_dropped`'s
  flush, puts to the waiting PEs undelivered. This is not a bug in the runtime as configured, where the workers run
  until after `drop_barrier`. But it is a dependency that nothing states. **Closed by the follow-up**:
  `drop_barrier`'s spin calls `lamellae.comm().flush_all()`, as the Lamellar barrier's spin does.
  `fixed2` passes at N = 2, 3, 4. So does `fixed2-nobg`, where the worker threads stop progressing at
  `scheduler.begin_shutdown()`, before `put_dropped`. The teardown no longer relies on background progress at all:
  from `begin_shutdown` on, every main-thread wait progresses by itself.
- **The rule, as checked:** no PE may block without progressing, or exit, while an operation targeting it can still
  need its progress. Every deadlock found violates it. With hardware RMA it is vacuous, and every version passes.

### 9.6 Running it

```sh
cd verification/ucx-progress-model
cargo test --release                                       # 13 small checks, seconds
cargo run --release -- list
cargo run --release -- base-teardown2 2 4 traces           # one check: config, PEs, threads, trace directory
./run.sh                                                    # every configuration at N = 2, 3, 4 (~2 min, 16 threads)
sbatch -A <account> modelcheck.sbatch                       # the same as a one-node Slurm job
NS=5 sbatch -A <account> --mem=200G --cpus-per-task=32 modelcheck.sbatch
```

`modelcheck.sbatch` uses whatever `cargo` is on `PATH` (or `$CARGO_HOME/bin`); build once beforehand
(`cargo build --release`) if the compute nodes have no network.
