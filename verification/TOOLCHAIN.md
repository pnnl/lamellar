# Model-checking toolchain for the Darc protocols (VERIFY-DARC1)

How to build and run the two models and the loom checks in this directory, how to read their output, and how to
extend them. The results themselves are in `README.md` (sections 5, 7 and 8). Everything here is internal development tooling: nothing
is part of the `lamellar` crate, its dependency tree, or a release.

Contents:

1. Versions
2. Why these tools
3. Building SPIN from source
4. The Stateright model (`darc-model/`)
5. The SPIN models (`darc-spin/`)
6. Reading counterexamples
7. Adding a property or a fix switch
8. Running on a cluster through a batch job
9. Expected run times and memory
10. Pitfalls we hit
11. The loom checks (`darc-loom/`)

## 1. Versions

| Component | Version | Notes |
|---|---|---|
| Rust toolchain | 1.100.0 (stable) | pinned by `darc-model/rust-toolchain.toml` (components rustfmt, clippy); `rust-version = "1.100"` in `Cargo.toml` |
| Rust edition | 2024 | |
| stateright | 0.31.0 | pinned exactly (`stateright = "=0.31.0"`); the full dependency set is in `darc-model/Cargo.lock` |
| SPIN | 6.5.2 (6 December 2019) | built from the official source, not vendored |
| SPIN source | `https://github.com/nimble-code/Spin/archive/refs/tags/version-6.5.2.tar.gz` | tag `version-6.5.2` |
| SPIN source tarball sha256 | `e46a3bd308c4cd213cc466a8aaecfd5cedc02241190f3cb9a1d1b87e5f37080a` | check before building |
| SPIN build | `cd Src && make` (`cc -O2 -DNXT -Wall -pedantic`) | gcc 8.5.0, bison 3.0.4 |
| C compiler for `pan` | gcc 8.5.0 | `run-spin.sh` uses `$CC` (default `gcc`) |
| Python | python3 (standard library only) | for `trail2txt.py` |
| Other tools used by the scripts | bash, GNU `time` (`/usr/bin/time`), `bc`, `timeout`, `mktemp` | |

The runtime code that both models follow is `lamellar-runtime/src/darc.rs`, `darc/global_rw_darc.rs` and
`darc/handle.rs` at hardening-0.9 `36a9c37d`. The FIFO lock option follows the GLA-SLOW1 fix A commit `0f572e1f`.
The fixed behaviours (C1, C4, the DARC-UPG2 guard) are modelled from the fix descriptions, not yet from the fix
branches' code.

`darc-model` is a standalone crate. It has its own `Cargo.lock` and an empty `[workspace]` table, so it is not a
member of the `lamellar-runtime` workspace and the runtime's dependency tree and lock file do not change.

## 2. Why these tools

The decision record, in short:

- **No Java toolchain.** TLA+ with TLC or Apalache, and other JVM-based tools, were ruled out: the cluster has only
  Java 8, and the lead wants no Java tooling in the project.
- **Stateright** (Rust, explicit-state, BFS or DFS, multithreaded) for the cross-PE protocol: safety (`always`),
  reachability (`sometimes`) and a bounded `eventually`. The model is ordinary Rust, close to the code it describes,
  and builds on the pinned stable toolchain.
- **loom** for each PE's local atomics and locking code: it explores every interleaving of a few threads over an
  extraction of the runtime code (section 11; loom's SeqCst handling needs the workaround described there).
- **SPIN** (C, Promela) for liveness: LTL with weak fairness and acceptance-cycle search, which Stateright does not
  have. SPIN is also the tool MPI-Spin builds on, so it makes a comparison with MPI verification work direct.
- Considered and not used now: shuttle (randomized and PCT scheduling of Rust code, good at finding bugs, not
  exhaustive), mCRL2 (process-algebra toolset with mu-calculus properties), NuSMV (symbolic BDD/SAT model checking,
  a poor fit for counters and message multisets), CBMC and Kani (bounded model checking of C and Rust code; Kani is
  a candidate for the unsafe helpers, not for the protocol).

## 3. Building SPIN from source

SPIN needs a C compiler, `make` and `bison` (or `yacc`). Pick any install prefix (`$PREFIX` below).

```sh
curl -L -o spin-6.5.2.tar.gz https://github.com/nimble-code/Spin/archive/refs/tags/version-6.5.2.tar.gz
echo "e46a3bd308c4cd213cc466a8aaecfd5cedc02241190f3cb9a1d1b87e5f37080a  spin-6.5.2.tar.gz" | sha256sum -c
tar xzf spin-6.5.2.tar.gz
cd Spin-version-6.5.2/Src
make                                   # builds ./spin
mkdir -p "$PREFIX/bin" && cp spin "$PREFIX/bin/"
"$PREFIX/bin/spin" -V                   # Spin Version 6.5.2 -- 6 December 2019
export PATH="$PREFIX/bin:$PATH"         # or set SPIN=$PREFIX/bin/spin for run-spin.sh
```

Record the binary's sha256 next to it so later runs can show which build they used. SPIN generates a C verifier
(`pan.c`) for each model and configuration; `run-spin.sh` compiles it with `$CC`, so the same C compiler must be
available wherever the checks run.

## 4. The Stateright model (`darc-model/`)

### 4.1 Build and test

```sh
cd verification/darc-model
cargo build --release
cargo test --release           # 15 small checks (pass and must-fail), about 7 s on a 64-thread node
```

`rustup` picks the pinned toolchain from `rust-toolchain.toml`. If no rustup default is configured, commands run from
another directory fail with "rustup could not choose a version of rustc"; run them from `darc-model/`, or pass
`+1.100.0`.

The release profile keeps line tables (`debug = 1`) for profiling; the test profile builds with `opt-level = 3`,
since the tests explore up to millions of states.

### 4.2 One check

```sh
cargo run --release -- list                        # every configuration name
cargo run --release -- <config> <n_pes> [threads] [trace_dir]
cargo run --release -- drop 3 16 traces            # example
```

- `n_pes` is 2 or 3 (the model supports at most 3, `MAXP`).
- `threads` defaults to all hardware threads.
- With `trace_dir`, each counterexample is written to `<trace_dir>/<config>-n<N>-<property>.trace.txt`; without it,
  it is printed.

Output: a `RESULT` line (`states` generated, `unique` states, `max_depth`, `secs`), the bounds and fixes of the
configuration, one line per property (`holds`, `VIOLATED`, `reached`, `not reached`), and `outcome: PASS` or
`outcome: COUNTEREXAMPLE`.

### 4.3 `run.sh`

```sh
./run.sh              # the pass set, then the must-fail set, at N=2 and then N=3
./run.sh pass         # only the pass set
./run.sh mustfail     # only the must-fail set
THREADS=16 ./run.sh   # checker threads (default: nproc)
TRACES=dir ./run.sh   # where counterexamples go (default ./traces, which is git-ignored)
```

It prints a header with the date, rustc and stateright versions, CPU and memory, then each check's output plus
`maxrss_kb` and `wall` from GNU `time`. The full run needs a large-memory machine: `drop-sends2` at N=3 holds 351 M
unique states and peaks at about 39 GB.

### 4.4 Configurations

Bounds (fields of `Config` in `src/lib.rs`):

| Field | Meaning |
|---|---|
| `scenario` | `Drop` (send, downgrade, drop) or `Convert` (send, downgrade, `into_globalrw`, then optionally lock and drop) |
| `sends` | Darc-carrying AMs the main programs may send, all PEs together |
| `hops` | re-sends allowed per received Darc |
| `senders` | bit mask of PEs whose main program may send |
| `weak`, `weak_pes` | whether a PE may make one WeakDarc (upgrade once, drop), and which PEs |
| `lock` | convert scenario: each PE takes one read or write lock after the conversion (the checker chooses the kind) |
| `drop_after_convert` | convert scenario: each PE drops its GlobalRwDarc afterwards, running the drop protocol |
| `timeouts` | how many `wait_on_state(.., reset=true)` timeouts may happen in total (reachable only with C4 unfixed and late puts) |
| `visible_puts` | `true`: a mode put is visible at its target once `thread_wait` returns; `false`: it may arrive arbitrarily late (the stalled put that C4's timeout was for) |

At N=3, `by_name` restricts every configuration to `senders = 0b010` (only PE 1 sends) and `weak_pes = 0b001` (only
PE 0 makes a WeakDarc), to keep the state space tractable.

Fix switches (`Fixes`; on in `Fixes::ALL` except the last):

| Switch | Off means |
|---|---|
| `h1_generation` | H-1: `upgrade` checks only `valid`; conversions do not touch the generation |
| `grwd_swap_before_barrier` | GRWD-DROP1: the closing barrier of `into_globalrw` comes before the item swap |
| `c1_exact_threshold` | C1: the consensus tolerates one live local Darc (`local_cnt > 1 + extra_cnt`) on the drop path |
| `c1_local_before_ref` | C1, second half: `from_network_darc` raises the ref count before `local_cnt` |
| `c4_no_restart` | C4: a timed-out PE, or one that sees a RestartDrop word, restarts the protocol on its own |
| `upg2_fail_once_dropping` | DARC-UPG2 guard (on means: `upgrade` fails once this PE's own mode is Dropping or Dropped). Off in `Fixes::ALL` |

`Fixes::HARDENING_36A9C37D` is the hardening tip before the darc-drop fixes: H-1 and GRWD-DROP1 on, C1 (both halves)
and C4 off.

Configurations (`configs::by_name`):

| Name | Scenario and bounds | Fixes | Expected |
|---|---|---|---|
| `drop` | drop, sends 1, hops 1 | all | pass |
| `drop-sends2` | drop, sends 2, hops 1 | all | pass |
| `drop-weak` | drop, WeakDarcs, no main-program sends (the upgraded handle may be sent) | all, no DARC-UPG2 guard | fail (the DARC-UPG2 gap) |
| `drop-weak-upg2` | as `drop-weak` | all plus the DARC-UPG2 guard | pass |
| `conv-lock` | `into_globalrw`, one lock per PE, no sends | all | pass |
| `conv-weak` | `into_globalrw`, WeakDarcs, sends 1, hops 1 | all | pass |
| `conv-weak-small` | as `conv-weak`, no sends | all | pass |
| `conv-lock-drop` | `into_globalrw`, lock, drop | all | pass |
| `conv-full` | `into_globalrw`, WeakDarcs, lock, drop | all | pass |
| `c4fix-late-puts` | drop, no sends, late mode puts, 1 timeout | all | pass |
| `mf-c4-visible` | drop, no sends, C4 off, puts visible, 1 timeout | C4 off | pass (the restart cannot trigger) |
| `mf-h1` | as `conv-weak-small` | H-1 off | fail |
| `mf-grwd-drop1` | as `conv-lock` | GRWD-DROP1 off | fail |
| `mf-c1` | as `drop` | C1 threshold off | fail |
| `mf-c1-order` | as `drop` | C1 order off | fail |
| `mf-c4` | drop, no sends, late mode puts, 1 timeout | C4 off | fail |
| `hardening` | as `drop` | `HARDENING_36A9C37D` | fail |

### 4.5 Properties

`always`: no message after free; free only without strong refs; header released after the last WeakDarc; lock AM
sees the DistRwLock; WeakDarc never upgrades across a conversion; no stale-typed handle; lock mutual exclusion; modes
agree after conversion; no count underflow; no deadlock (a state with no enabled step is a finished one).

`sometimes` (reachability, so that a pass is not vacuous): every PE freed; every PE converted; a re-sent Darc;
consensus loop repeats; a Darc AM received during a drop; upgrade succeeds; upgrade refused by the generation;
upgrade after this PE's consensus; lock granted; write lock held with a reader waiting; RestartDrop; finished.

`eventually` (bounded): every PE freed; every PE converted; every lock granted. Stateright 0.31 checks `eventually`
only at terminal states (states with no successor). A run that ends in a cycle is not reported and there is no
fairness, so these are "deadlock freedom with a goal". Use SPIN for liveness.

A `sometimes` property that is not reached in a configuration where it should be is a sign the bounds or the model
are wrong. `tests/model.rs` asserts the important ones.

## 5. The SPIN models (`darc-spin/`)

| File | What |
|---|---|
| `darc.pml` | Promela translation of the Stateright model: same state, same steps (one `d_step` per Stateright action, same names and `code:` references), same switches, plus `LOCK_FIFO` and up to 3 timeouts. Per PE: `User`, `Coll`, `Net` processes; rank 0 also runs `LockExec` |
| `lock.pml` | the DistRwLock on rank 0 alone, with N clients that request, hold and release forever |
| `run-spin.sh` | builds and runs one check, prints a `RESULT` line |
| `trail2txt.py` | turns a SPIN replay into a readable trace |

### 5.1 `run-spin.sh`

```sh
cd verification/darc-spin
./run-spin.sh list                                           # configuration names
./run-spin.sh <config> <n> safety                            # every safety property + no deadlock
./run-spin.sh <config> <n> ltl "<properties>" "<fairness>"   # LTL; fairness: none, wf, or "none wf"
./run-spin.sh drop 2 ltl "drop_term drop_done loop_fin" "none wf"
MODEL=lock.pml LOCKFLAGS="-DLOCK_FIFO=1" ./run-spin.sh lock-fifo1 3 ltl "dlf sf0 sf1 sf2" wf
TRAILS=traces ./run-spin.sh drop-weak 2 ltl drop_done wf     # keep the trail and a replay
```

The configuration names are those of the Stateright model plus `drop-weak-s1`, `drop-weak-s1-upg2` (WeakDarc plus
one send), `conv-lock-fifo`, `conv-lock-drop-fifo`, `conv-full-upg2`, `mf-c4-t2` and `mf-c4-t3` (2 and 3 timeouts).
For `lock.pml` the configuration name is only a label; the flags come from `LOCKFLAGS`.

Environment variables:

| Variable | Default | Meaning |
|---|---|---|
| `SPIN`, `CC` | `spin`, `gcc` | the tools |
| `MODEL` | `darc.pml` | or `lock.pml` |
| `LOCKFLAGS` | empty | `lock.pml` flags: `-DLOCK_FIFO=0/1`, `-DRMASK=..`, `-DWMASK=..` (bit masks of clients allowed to read / write) |
| `STORE` | `collapse` | state storage: `collapse` (`-DCOLLAPSE`, exhaustive), `hc4` (`-DHC4`, hash compaction), `plain` |
| `HASH` | 26 | pan `-w`: hash table of 2^HASH slots |
| `DEPTH` | 10000000 | pan `-m`: maximum search depth |
| `MEMLIM` | 200000 | `-DMEMLIM`, in MB: pan stops when it reaches this much memory |
| `LIMIT` | none | wall-time limit per pan run (`timeout` syntax, e.g. `2h`) |
| `NFAIR` | 4 | `-DNFAIR` for LTL runs: memory pan sets aside for weak fairness; raise it if pan asks |
| `SEENFLAG` | empty | `-DSEEN` keeps Stateright's reachability ghost bits in the state (safety runs), so the state counts can be compared |
| `CFLAGS_EXTRA`, `PANFLAGS` | empty | extra `-D` flags for `pan.c`, extra pan options |
| `STOPAT` | 0 | safety runs: pan `-c`; 0 means report every violated property, not stop at the first |
| `WORK`, `KEEP` | fresh temp dir, removed | work directory; set `KEEP=1` to keep it |
| `TRAILS` | unset | if set, copy the trail and a `spin -t` replay there as `<config>-n<N>-<prop>-<fair>.{trail,spin-trace.txt}` |

What the script compiles:

- **Safety:** `spin -DSAFETY_CHECKS -a darc.pml`, then `gcc -O2 -DSAFETY -DNOREDUCE <store> -DMEMLIM=..`, then
  `pan -c0 -E -m.. -w..`. `-DSAFETY` builds a safety-only verifier (no cycle detection). `SAFETY_CHECKS` makes the
  model assert every `always` property after every step. `-E` turns off SPIN's own invalid-end-state check; deadlock
  freedom is checked by the model's `timeout` watchdog instead (a state where nothing can move must be a finished
  one), which matches Stateright's definition.
- **LTL:** `spin -a darc.pml`, then `gcc -O2 -DNOREDUCE -DNFAIR=.. <store> -DMEMLIM=..`, then
  `pan -a [-f] -N <property> -m.. -w..`. `-a` searches for acceptance cycles (counterexamples to an LTL property),
  `-f` adds weak fairness, and `-N` selects one of the `ltl` blocks.
- `-DNOREDUCE` turns partial-order reduction off in both modes, so that SPIN's state counts can be compared with
  Stateright's.
- `-DCOLLAPSE` compresses each state vector and is exhaustive. `-DHC4` stores a 4-byte hash of each state instead:
  much smaller, but two different states can hash alike, so a few states may be missed. pan prints the hash factor
  and the probability estimate; the script echoes them.

`RESULT` fields: `outcome`, `errors`, `states` (pan's stored states), `transitions`, `depth`, `vector` (state vector
bytes), `mem_mb` (pan's own count), `maxrss_kb`, `pan_s`, `build_s` (spin + gcc), `store`. Then each violated
property once (`VIOLATED: <name>`, in the Stateright property names for safety runs).

Outcomes:

| Outcome | Meaning |
|---|---|
| `PASS` | pan finished with `errors: 0` |
| `FAIL` | at least one error (assertion, acceptance cycle, invalid end state) |
| `FAIL(depth-limit)` | an error was found, but pan also hit `-m`; the verdict is the counterexample found, and the search was not complete |
| `INCOMPLETE(memory-limit)` | pan reached the `-DMEMLIM` bound and stopped. No counterexample found **so far**; this is not a pass |
| `INCOMPLETE(out-of-memory)` | pan ran out of memory before `MEMLIM` |
| `INCOMPLETE(time-limit)` | `LIMIT` expired |

A pass under `STORE=hc4` is strong evidence, not a complete proof (see section 9).

### 5.2 LTL properties

`darc.pml` (each wrapped as `([] SAFE) -> ...`, so a run that crashes is left to the safety check):

| Name | Property |
|---|---|
| `drop_term` | once no handle and no Darc AM is left anywhere, every PE eventually frees |
| `drop_done` | every PE eventually frees |
| `conv_term` | every PE eventually returns from the conversion |
| `lock_prog0`..`lock_prog2` | PE P's lock request is eventually granted |
| `cons_term0`..`cons_term2` | PE P's `block_on_outstanding_inner` call eventually returns |
| `loop_fin` | eventually no PE is ever again in the five-barrier loop |

`lock.pml`: `dlf` (some client waits implies some client eventually holds), `sf0`..`sf2` (client I is eventually
granted), `rsfI`/`wsfI` (the same for a read or a write request), `ssfI`/`srsfI`/`swsfI` (the same assuming strong
fairness of client I's AM task, written into the formula with `_last`; run with `-f`). The `N=3` variants are
compiled only when `N` is 3.

### 5.3 Cross-checking state counts with Stateright

Run the safety check with `SEENFLAG=-DSEEN`. SPIN's stored states should then be Stateright's unique states plus one
(SPIN's initial state, before `init` starts the processes). This held in all 33 configurations compared. Without
`-DSEEN` SPIN stores fewer states, because Stateright's reachability bits split otherwise equal states.

## 6. Reading counterexamples

**Stateright.** Traces are written by `DarcModel::format_path`: one line per step (the action, with its PE), then
the fields of the PE(s) the step changed. BFS gives short traces (41-112 steps for the must-fail set).

**SPIN.** Run with `TRAILS=<dir>`. The script copies the `.trail` file and runs `spin <flags> -t -p -g -l` to replay
it into `<name>.spin-trace.txt`. Then:

```sh
python3 -I trail2txt.py darc.pml 2 < traces/drop-weak-n2-drop_done-wf.spin-trace.txt
python3 -I trail2txt.py lock.pml 2 < traces/lock-fifo0-w0r1-n2-ssf1-wf.spin-trace.txt
```

The first argument is the model (used to name each step from the `d_step` that starts at that source line, by its
macro or the comment above it); the second is N. Output: one line per step with PE, process and action, then the
global variables that changed. For an LTL failure SPIN marks where the cycle starts, and the formatter prints
`---- start of the cycle (repeats forever) ----` there: the steps after it repeat forever. DFS trails are long (100-350 steps), so look for the cycle first.

## 7. Adding a property or a fix switch

Keep the two models in step; the state-count cross-check (section 5.3) catches most divergence.

A safety property:

1. `darc-model/src/lib.rs`: write `fn p_<name>(&self, s: &State) -> bool`, add
   `Property::always("<name>", ..)` to `properties()`, with a `// code:` comment naming the code it is about. If it
   needs facts the code does not keep (which item a handle was typed for, whether the item was freed), add ghost
   fields to `State` and set them in the actions.
2. `darc-spin/darc.pml`: a `P_<NAME>` macro and a `REPORT(<new bit>, P_<NAME>)` line in the `SAFETY_CHECKS` block;
   add the bit's expression to `propname()` in `run-spin.sh` so the violation is named.
3. Add a must-fail case: a switch or configuration where the property should fail, and check that it does.
4. `tests/model.rs`: an `assert_pass` / `assert_fails` test if the configuration is small.

A liveness property: an `ltl <name> { ([] SAFE) -> ... }` block in `darc.pml` (or `lock.pml`), with a predicate
macro over the global state. Run it with and without `wf`: a failure only without fairness is usually a fairness
artefact (a message never delivered, a task never run); read the cycle to be sure.

A fix switch:

1. A `bool` in `Fixes` with a doc comment saying what "off" does and a `// code:` reference; decide whether it is in
   `Fixes::ALL`.
2. Branch on `self.cfg.fixes.<switch>` in the affected actions.
3. A must-fail configuration in `configs::by_name` (and in `NAMES`), the matching `#ifndef FIX_<X>` macro in
   `darc.pml`, and a `cfg_flags` case in `run-spin.sh`.
4. Show both directions: with the switch off the model finds the bug, with it on every configuration passes.

Every new state variable or action gets a `// code:` (Rust) or `/* code: */` (Promela) line reference to the
runtime source at the commit the model follows. When the runtime changes, update those references and re-run both
sets.

## 8. Running on a cluster through a batch job

Large checks are single-node jobs: Stateright wants all cores and memory of one node, pan is single-threaded but
memory-bound. A generic Slurm script:

```sh
#!/bin/bash
#SBATCH --nodes=1
#SBATCH --exclusive
#SBATCH --time=04:00:00
#SBATCH --output=modelcheck-%j.out
set -eu
cd "$REPO/verification/darc-model"
git -C "$REPO" log -1 --format='model commit %h'      # record what was run
./run.sh                                               # Stateright, all configurations
cd ../darc-spin
export PATH="$SPIN_PREFIX/bin:$PATH"
WORK="${TMPDIR:-/tmp}/spin-$SLURM_JOB_ID" KEEP=1 SEENFLAG=-DSEEN ./run-spin.sh drop 3 safety
STORE=hc4 HASH=30 MEMLIM=44000 LIMIT=2h ./run-spin.sh drop 3 ltl "drop_term drop_done" wf
```

Notes:

- Build the model once on a login node (`cargo build --release`) if compute nodes have no network; `run.sh` tries
  `cargo build --offline` first. Point `CARGO_HOME` at a shared directory that already holds the registry if needed.
- Several independent pan runs can share a node (one core each) if their `MEMLIM`s add up to less than the node's
  memory.
- Put pan's work directories on node-local storage; `pan.c` and the compiled `pan` are small, but trails and
  replays of long runs are not.
- Record in each output file the model commit, the runtime commit it follows, the rustc and stateright versions and
  the SPIN binary hash.

## 9. Expected run times and memory

Measured on one node with 64 hardware threads (AMD EPYC 7543) and 251 GB; Stateright with 64 threads, pan
single-threaded. Full tables are in `README.md` sections 5 and 7.

| Check | States | Time | Peak memory |
|---|---|---|---|
| `cargo test --release` (15 checks) | | 7 s | small |
| Stateright, most configurations at N=2 | 230 to 6.7 M unique | under 10 s each | under 1 GB |
| Stateright `conv-weak` N=2 | 50.9 M unique | 67 s | 4.7 GB |
| Stateright `mf-c4` N=3 | 43.7 M unique | 66 s | 9.7 GB |
| Stateright `drop-sends2` N=3 (largest) | 2.54 G generated, 351 M unique | 453 s | 39 GB |
| SPIN safety `mf-c4` N=3, `-DCOLLAPSE` | 43.7 M stored | 318 s | 27 GB |
| SPIN safety `drop-sends2` N=3, `-DHC4 -w32` | 335 M stored (4.5 % fewer than exist) | 1,550 s | 43 GB |
| SPIN LTL, N=2 with `-f` | up to about 10 M stored | seconds to 11 min | up to about 2.2 GB |
| SPIN LTL, `drop` N=3 `drop_done` with `-f`, `-DHC4` | 49 M stored | 253 s | 4.4 GB |
| SPIN LTL, `drop-weak-s1-upg2` N=2 with `-f`, `-DHC4 -w30` | 137-622 M stored | up to 37 min per property | up to 37 GB |
| `lock.pml`, any property, N=2 or 3 | under 10 M stored | under 15 s | about 1-1.8 GB (mostly the fixed hash table) |

Rules of thumb:

- pan's RSS includes its fixed hash table: 512 MB at `-w26`, 2-32 GB at the sizes used for the large runs.
- With `-DCOLLAPSE` a stored state costs about 400 bytes at N=3 (the state vector is 444-468 bytes of small
  counters), so about 100 M states is the limit on a 251 GB node with room to spare; beyond that use `-DHC4`.
- Hash compaction with an effective 32-bit fingerprint falsely matches a new state with probability (stored states)
  / 2^32. At 335 M stored states that is 7.8 % at the end of the run; under 50 M stored it is about 1 % or less.
- Under `-DHC4` with `-f`, pan's stored count includes the fairness copies of each state; under `-DCOLLAPSE` it does
  not. Compare state counts only within one store.

## 10. Pitfalls we hit

- **MEMLIM runs were labelled PASS.** When pan reaches the `-DMEMLIM` bound it stops and still prints `errors: 0`.
  The first version of `run-spin.sh` read only the error count and reported those runs as passes. The script now
  checks for "reached -DMEMLIM bound", "out of memory" and the `timeout` exit status and reports
  `INCOMPLETE(...)`. When reading old outputs, check for those messages by hand.
- **Stale outputs.** Some early output files came from an earlier model version and were superseded by later runs.
  Every output file should start with the model commit (the queue scripts print `start <commit>`); compare it with
  the commit you are reporting, and rerun after any model change. With a fixed `WORK` directory, an old `pan` or
  `.trail` from a previous configuration can be left behind; the default fresh temporary directory avoids that.
- **Counterexample lengths vary between runs.** Stateright's BFS with several threads is not deterministic: a
  counterexample is short but not always the shortest, and its length can change from run to run. State counts do
  not change. For a reproducible shortest trace, run with 1 thread.
- **`.gitignore` hid files.** The repository ignores `**/Cargo.lock`, `run*.sh` and `*.out`. The model's
  `Cargo.lock` and `run.sh` needed negation entries (`!verification/darc-model/Cargo.lock`,
  `!verification/darc-model/run.sh`), and `darc-spin/run-spin.sh` still matches `run*.sh` and is tracked only
  because it was added with `git add -f`. A new script with a `run` prefix, or a log named `*.out`, is silently left
  out of a commit; check `git status --ignored` before committing.
- **No rustup default.** On a machine where rustup has no default toolchain, `cargo` and `rustc` work only inside
  `darc-model/` (where `rust-toolchain.toml` applies). Scripts that call `rustc --version` from elsewhere print an
  error instead of a version.
- **Strong fairness is expensive in SPIN.** It must be written into the formula. Assuming it for one task is cheap;
  for every task at once the never-claim grows to thousands of states. Formulas with a `[]<>` antecedent can also
  make `pan -f` follow a very deep path before closing a cycle; those runs end as `FAIL(depth-limit)`.

## 11. The loom checks (`darc-loom/`)

### 11.1 Versions

| Component | Version | Notes |
|---|---|---|
| Rust toolchain | 1.100.0 (stable) | `darc-loom/rust-toolchain.toml`, `rust-version = "1.100"` |
| loom | 0.7.3 (released 8 Nov 2026) | pinned exactly, `loom = { version = "=0.7.3", features = ["futures"] }` (the `futures` feature gives `loom::future::{block_on, AtomicWaker}`) |
| other dependencies | `darc-loom/Cargo.lock` | every locked version is at least two weeks older than the crate (several fresher transitive versions were pinned back with `cargo update -p <crate> --precise <version>`: generator 0.8.13, libc 0.2.191, smallvec 1.16.6, tracing 0.1.44, tracing-core 0.1.36, tracing-subscriber 0.3.23) |

The extracted code follows hardening-0.9 `77320f1e`; `darc-loom/MAPPING.md` gives the file and line of each item.
Like `darc-model`, the crate is standalone (empty `[workspace]`, own `Cargo.lock`). No `--cfg loom` is needed: the
crate uses loom directly.

### 11.2 Build and run

```sh
cd verification/darc-loom
cargo build --release
cargo test --release                      # every check at preemption bound 2 (about 3 s), plus the litmus tests
cargo test --release --test litmus -- --ignored   # the two litmus tests that show the loom defect (they FAIL)
./target/release/darc-loom list           # the checks, their target and expected outcome
./target/release/darc-loom <check> <bound>
./target/release/darc-loom all 3          # or pass / mustfail
./run.sh 2 3 4                            # every check at each bound, RESULT lines only
cargo build --release --features loom-acqrel   # loom's own SeqCst treatment, for comparison only
```

Each check prints `RESULT <name> bound=<b> iterations=<n> secs=<t> outcome=PASS|COUNTEREXAMPLE`, then for a
counterexample the failure and the event trace of the failing execution (actor, event, value), then whether that
was the expected outcome. `darc-loom` exits 1 on any unexpected outcome.

- **Bound.** The second argument is loom's preemption bound (`LOOM_MAX_PREEMPTIONS` semantics; the program sets it
  itself, the environment variable is not read). Blocking, joining and `yield_now` are not preemptions.
- `LOOM_MAX_BRANCHES` (default here 100,000) caps the branches per execution.
- `iterations` counts loom executions (one per call of the model closure); loom does not report states.
- For a full loom log of one failing execution set `LOOM_LOG=1` (very verbose) and `LOOM_CHECKPOINT_FILE`.

### 11.3 Times and bounds

One node, AMD EPYC 7543 (loom uses one core). All checks: bound 2 3 s, bound 3 42 s, bound 4 7 min (5 min of it
`lock-collective-vs-reader`, 8.6 M executions, 810 MB). Bound 5: the Darc checks up to about 15 min each. Table:
README section 8.3. Each bound costs roughly 10x the previous one on the largest checks.

### 11.4 Pitfalls

- **loom's SeqCst is AcqRel, and an RMW can read past a racing plain store** (README 8.2). Use the wrappers in
  `src/sc.rs` for every atomic the extracted code accesses with SeqCst; never use `loom::sync::atomic` directly in
  extracted code, or false alarms come back.
- **`yield_now` is a strong hint in loom**: the yielding thread is not run again until another thread has moved.
  A yield at a point that is not a wait (for example at each team barrier) keeps the drop AM from running ahead
  without preemptions and hides executions; yield only inside real wait loops.
- **Stale builds on NFS.** A source edit from another machine was sometimes not seen by `cargo` on the compute node
  (attribute caching), and an old binary ran. Touch the sources on the build node before `cargo build`
  (`touch src/*.rs tests/*.rs`), or check the `Compiling darc-loom` line.
- **Thread limit.** loom allows at most 5 threads per model, including the main thread; the largest scenario uses 4.
