---
title: Verifying Darcs
parent: Technical notes
nav_order: 1
---

# Verifying Darcs with model checking
{: .no_toc }

1. TOC
{:toc}

---

## What is being checked

A [Darc](../concepts.md#darcs) is Lamellar's distributed reference-counted pointer: every PE of a team holds a
copy of the object, handles can be cloned and sent to other PEs inside active messages, and the object must stay
alive on every PE while any handle or in-flight message refers to it. Every LamellarArray is built on a Darc.
Three cross-PE protocols keep this correct:

- **Drop consensus.** When a PE's last local handle goes away, it marks itself as dropping, returns credits to
  the PEs that sent it references, and runs a loop of team barriers that compares sent and received counts. The
  loop ends when no PE saw a count change in its window and the totals match; then every PE frees the object.
- **Conversion.** `into_globalrw` turns a Darc into a `GlobalRwDarc`. Every PE calls it; the PEs run the same
  consensus, replace the object by a distributed reader-writer lock, and pass a closing barrier. A per-PE
  generation counter stops a `WeakDarc` taken before the conversion from upgrading afterwards.
- **Distributed reader-writer lock.** The lock state lives on team rank 0. A PE sends a lock request as an active
  message; it is granted there and returns, and dropping the guard sends the unlock.

These steps run concurrently with user active messages that may carry or re-send Darcs, so their correctness
depends on the ordering of events across PEs. That is hard to cover with tests at scale, so the protocols were
also checked with model checkers.

## The models

All verification code lives in [`verification/`](https://github.com/pnnl/lamellar/tree/master/verification). It is development tooling: standalone
crates with their own lock files, outside the runtime's workspace and dependency tree, built on the same stable
Rust toolchain.

| Directory | Tool | What it models |
|---|---|---|
| [`darc-model/`](https://github.com/pnnl/lamellar/tree/master/verification/darc-model) | [Stateright](https://github.com/stateright/stateright) 0.31.0 | The cross-PE drop, conversion and lock protocols, for 2 and 3 PEs: safety invariants and reachability |
| [`darc-spin/`](https://github.com/pnnl/lamellar/tree/master/verification/darc-spin) | [SPIN](https://spinroot.com) 6.5.2 (Promela) | The same model, step for step, for liveness (LTL) under weak fairness; plus a lock-only model |
| [`darc-loom/`](https://github.com/pnnl/lamellar/tree/master/verification/darc-loom) | [loom](https://github.com/tokio-rs/loom) 0.7.3 | The per-PE atomics and locking code, extracted from the runtime, under all thread interleavings |
| [`ucx-progress-model/`](https://github.com/pnnl/lamellar/tree/master/verification/ucx-progress-model) | Stateright 0.31.0 | The UCX backend's start-up and teardown progress protocol |

**How the Stateright model is built.** One global state holds each PE's Darc counters, its tasks, the per-Darc
barrier, the lock on rank 0, and the messages in flight. Each action is one atomic step of one task, or the
delivery of one message, and messages are delivered in any order. Every state variable and action carries a
comment naming the runtime source lines it models, so the model can be reviewed against the code. Ghost state
(which object is in place, which object each handle was typed for, whether it was freed, who holds a guard)
carries the properties.

**Abstractions.** Counter updates are sequentially consistent (as the code's `SeqCst` atomics are; weaker
orderings are loom's part), barrier arrivals merge into the neighbouring step, and puts are either visible at
the next barrier or arrive as late messages. Team Darcs, other conversions and Darcs in active-message return
values are not modelled.

**Must-fail switches.** A model that passes may be too weak to fail. Each known bug is a switch: with its fix
turned off, the model must produce a counterexample; with every fix on, every configuration must pass and must
reach the states it is meant to exercise (a re-sent Darc, a repeated consensus round, a refused upgrade, a writer
holding the lock while a reader waits). The SPIN encoding was cross-checked against the Stateright one: in all 33
configurations compared, the two give the same state counts (SPIN has one extra initial state) and fail the same
properties.

## Properties

Safety, checked in every state: no message reaches a PE after that PE freed the Darc; the object is freed only
when no handle and no Darc message remains; the header is released only after the last `WeakDarc`; lock
requests see the lock, never the pre-conversion object; no `WeakDarc` upgrades across a conversion; every
handle is typed for the object in place; lock mutual exclusion; no counter underflow; no deadlock.

Liveness (SPIN, LTL): every drop and every conversion terminates, every lock request is granted, and the
consensus loop does not repeat forever. These hold under **weak fairness** (a task or a message delivery that
stays enabled eventually runs); no property needed strong fairness.

## Bounds and results

The checks are bounded: 2 and 3 PEs, at most 2 Darc sends and 1 re-send per received Darc, one `WeakDarc` and
one lock per PE. Within these bounds, with every fix on, every safety configuration passes at 2 and 3 PEs. The
largest exhaustive Stateright run explores about 351 million distinct states in under 8 minutes on one 64-core
node with about 40 GB of memory; most configurations finish in seconds. Each of the seven known bugs, switched
back on one at a time, gives a counterexample at both 2 and 3 PEs, and every one needs only 2 PEs. A pass is a
proof only within the bounds.

The loom checks run the extracted per-PE code (reference counts, the upgrade guard, the FIFO lock queue, the
`block_on` loop) under all interleavings up to a preemption bound of 4 for every check and 5 for most, with a
must-fail twin for each fix. loom treats `SeqCst` accesses as acquire/release, so the extraction places
sequentially consistent fences around them to check the code as written.

## What changed in the runtime

The models were built during the 0.9.2 hardening work, and their results fed back into the code:

- The drop consensus now waits for the exact expected count, and a received reference raises the local count
  before the remote one. The model showed that each half on its own closes a separate use-after-free window.
- `WeakDarc::upgrade` returns `None` once this PE's drop has started. Without that guard the model found both
  a use-after-free on a peer and, at 2 PEs, a drop that waits forever.
- A PE whose final wait times out now warns and keeps waiting; the earlier restart path could deadlock.
- The distributed lock queues waiters in arrival order and grants from the front. The lock-only SPIN model shows
  that the earlier lock could starve readers even under strong fairness; with the FIFO queue every request is
  granted under weak fairness.
- In the UCX backend, an allocation now releases its remote keys before its UCX context, worker and endpoints,
  because each remote key is returned to the memory pool of the worker it was unpacked on. This was found while
  modelling UCX shutdown; `ucx-progress-model/` covers the related start-up and teardown progress rules.

Issues found by the models were also reproduced by new runtime tests before their fixes.

## Running the checks

```sh
# Stateright model of the Darc protocols
cd verification/darc-model
cargo test --release                       # small configurations, including the must-fail ones
cargo run --release -- list                # configuration names
cargo run --release -- drop 3 16 traces    # one check: configuration, PEs, checker threads, trace directory
./run.sh                                   # every configuration at 2 and 3 PEs (needs a large-memory machine)

# loom checks of the per-PE code
cd ../darc-loom
cargo build --release
cargo test --release                       # every check at preemption bound 2 (seconds)
./run.sh 2 3 4                             # every check at the given bounds

# SPIN (build SPIN 6.5.2 from source first)
cd ../darc-spin
./run-spin.sh list
./run-spin.sh drop 2 ltl "drop_term drop_done loop_fin" "none wf"

# UCX start-up and teardown progress model
cd ../ucx-progress-model
cargo test --release
```

Each Stateright check prints a `RESULT` line (states, unique states, depth, seconds) and the status of every
property; a counterexample is written as a readable step-by-step trace. Versions, every configuration and
switch, expected run times and known pitfalls are in
[`verification/TOOLCHAIN.md`](https://github.com/pnnl/lamellar/blob/master/verification/TOOLCHAIN.md); the full result tables are in
[`verification/README.md`](https://github.com/pnnl/lamellar/blob/master/verification/README.md).
