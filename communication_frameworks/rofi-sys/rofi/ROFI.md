# ROFI: platform, static analysis and fixes

This file records the static-analysis pass over ROFI, what it found, and what was changed in response. It covers the
sources in this directory. `rofi-sys/rofi` is the published copy of this directory, kept in step by
`rofi-sys/tools/sync-rofi.sh` (`--check` must report "in sync"). Everything here applies to the bundled `rofisys` build too.

## Platform: Linux only

ROFI is a Linux-only library.
- It depends on Linux interfaces: `syscall(__NR_gettid)` in every diagnostic macro, the `__data_start`/`_end` linker
  symbols for the data segment, and anonymous `mmap` hints for the symmetric heap.
- It runs over the verbs (InfiniBand/RoCE) and CXI (Slingshot) libfabric providers, and both are Linux-only.
- Lamellar's macOS support targets the shared-memory backend on Apple silicon, never ROFI.

The `__APPLE__` code was **removed, not analysed**:
- the mach-o `get_etext()`/`get_end()` branch in `src/mr.c`;
- the matching `__APPLE__` branch of the data-segment check in `configure.ac`;
- `src/include/ft_osd.h` and `src/include/unix/osd.h`. Nothing included them, and they were never shipped in `rofi-sys`.

That configuration could not build anyway, because `syscall(__NR_gettid)` does not exist on macOS (finding H19).

## Static analysis

### Tools

| Tool | Version | How it was run |
|------|---------|----------------|
| gcc | 8.5.0 | `-std=gnu11 -fsyntax-only -Wall -Wextra -Wformat=2 -Wshadow -Wconversion -Wsign-compare -Wnull-dereference -Wcast-qual -Wpointer-arith -Wmissing-prototypes -Wstrict-prototypes -Wundef -Wduplicated-cond -Wlogical-op -Wjump-misses-init -Wformat-signedness -Wreturn-type` |
| gcc static analyzer | 14.2.0 | `-std=gnu11 -O1 -fanalyzer -Wall -Wextra -Wformat=2 -Wshadow` |
| clang static analyzer | 16.0 (ROCm 5.6 LLVM) | `--analyze`, checkers `core,unix,security,deadcode,nullability` plus `alpha.core,alpha.unix,alpha.security,alpha.deadcode` |
| clang static analyzer | 13.0.1 | `--analyze`, default checkers |
| clang `-Weverything` | 16.0 | CXI configuration, `-Wno-padded`, to catch `-Wreturn-type` and similar |
| clang-tidy | 16 | `bugprone-*,cert-*,clang-analyzer-*,concurrency-*,misc-*`, minus `bugprone-easily-swappable-parameters`, `bugprone-reserved-identifier`, `cert-dcl37-c`, `cert-dcl51-cpp`, `misc-unused-parameters`, `bugprone-assignment-in-if-condition` |
| cppcheck | 2.4 | `--enable=warning,style,performance,portability --inconclusive --std=c11 --force` |

All tools used the libfabric 2.7 headers vendored in this repository, with the CXI extension header for the CXI builds,
and a `config.h` from a configure run.

### Configurations

The defines are those set by configure and by `rofi-sys/build.rs`: `-D__OFI_PROV_{VERBS,CXI}__ -D__OFI_VERSION__=N`, with
or without `-D_DEBUG`.

| Provider | `__OFI_VERSION__` | `_DEBUG` |
|----------|-------------------|----------|
| verbs | 207 (libfabric >= 1.20 branch) | off, on |
| verbs | 119 (< 1.20 branch) | off, on |
| cxi | 207 | off, on |
| cxi | 119 | off, on |

Each tool ran over `src/{api,core,mr,rt,transport}.c` in all 8 configurations. There were two more passes:
- **PMI layer.** The simple PMI (`src/pmi-simple/simple_pmi.c`, `simple_pmiutil.c`) and the PMIx shim (`pmix_pmi.c`,
  built with `ROFI_USE_PMIX` against the PMIx headers that `pmix-sys` installs) were run through gcc 8, the gcc 14
  analyzer, clang 16 `--analyze` and cppcheck.
- **Tests.** `tests/*.c` were run through gcc 8 (`-Wall -Wextra -Wformat=2`) and cppcheck.

The `< 120` builds use the 2.7 headers with the version macro forced. That exercises ROFI's `#if` branches but not an old
libfabric ABI.

### Not analysed

- The `__APPLE__` configuration. It was removed (see above).
- `_STATS` (`--enable-stats`). It defines a macro that nothing in `src/` reads.
- `src/context.c`. It is not built (`#context.c` in `src/Makefile.am`) and not shipped in `rofi-sys`.
- The vendored uthash, except where its macros expand inside ROFI's code.
- Run-time behaviour on CXI. There is no CXI hardware on the test cluster, so the CXI findings come from reading the code
  against the CXI provider's source.
- Dynamic tools, beyond one PE. ASan, UBSan, TSan and fault injection ran on one PE (see "Dynamic checks"); the
  multi-PE runs are prepared as Slurm jobs but have not run yet. valgrind was not used.

## Findings

Classes:
- **real**: a bug with a concrete failure scenario.
- **likely**: a bug whose trigger depends on how the caller behaves.
- **hygiene**: no failure today, but it is undefined behaviour, a latent bug, or noise that hides real warnings.
- **FP**: a false positive, kept here so that it is not reported again.
- **perf**: no failure, but a measured cost on the hot path that a change removes without changing behaviour.

"Manual" means the finding came from reading the code against libfabric's semantics; no tool reported it. Line numbers
are those of the analysed tree, before the fixes.

| ID | Class | Configs | Location | Description | Found by |
|----|-------|---------|----------|-------------|----------|
| R1 | real | all | transport.c `rofi_transport_get_small/_large` | error return inside the EAGAIN loop leaves `rofi->lock` held, so the next ROFI call on the PE deadlocks | manual |
| R2 | real | all | transport.c `rofi_transport_inner_barrier` | progress-error return leaves `rofi->lock` held | manual |
| R3 | real | all | transport.c `rofi_transport_{locked_,}wait_on_cntr` | waits for the *success* count only, with `fi_cntr_wait(-1)`, so after any failed op the wait never ends (with the lock held) | manual; partly gcc `-Wshadow`, clang `deadcode.DeadStores` |
| R4 | real | all | transport.c `ctx_check_err`, `check_rma_err`, `wait_on_context_comp` | `fi_cq_err_entry.err` is positive, but is compared with `-FI_EACCES`; error entries are consumed unreported | manual |
| R5 | real | CXI | core.c `rofi_prepare_atomic_iov` | atomics send the remote virtual address where CXI expects an MR offset | manual |
| R6 | real | CXI | core.c put/get, transport.c barrier | offset formula `offset + (remote_start - local_start)` is wrong when a region's address differs between PEs | manual |
| R7 | real | CXI (no FI_COLLECTIVE) | transport.c manual MR exchange, `inner_barrier` | one process-wide barrier counter shared by every team; sub-team allocations desynchronise it (hang or stale MR info) | manual |
| R8 | real | all (one part debug only) | core.c `rofi_init_internal`, transport.c `rofi_transport_init`/`select_provider` | transport init result ignored; failed `fi_getinfo` dereferences NULL; DEBUG print before the NULL check; leaks and no ERR status on early returns | clang 13 `core.NullDereference`; rest manual |
| R9 | real | all | core.c `rofi_wait_internal`, `rofi_get_internal`; api.c `rofi_flush` | `rofi_wait` always returns 0, sync get drops wait errors, `rofi_flush` has no `return` | clang `-Wreturn-type`; rest manual |
| R10 | real | all, release too | api.c every entry point, core.c `rofi_finit_internal` | `assert(status == ACTIVE)` turns any call during or after `rofi_finit` into SIGABRT (NDEBUG is never set) | manual |
| R11 | real | CXI / all | mr.c `mr_add`; core.c alloc/sub_alloc | CXI bind/enable failure leaks the registered MR; a failed exchange leaves the region registered and in the table | manual |
| R12 | real | all | transport.c `rofi_transport_progress` | inner `ret` shadows the loop condition, so one error entry is drained per call | gcc `-Wshadow` |
| R13 | real | CXI | transport.c `rofi_transport_barrier_msg`, `wait_on_cq` | send/recv results ignored, no return value, a failed read counted as a completion, `abort()` on a CQ error | clang `-Wreturn-type`; rest manual |
| R14 | real | 1 PE | rt.c `rt_get` | singleton `rt_get` repoints the global `kvs_value` at a table entry; the next `rt_put` overwrites that entry | manual |
| R15 | real | all | transport.c `rofi_transport_init` | `rt_put`/`rt_exchange` results ignored during the address exchange | manual |
| R16 | real | all | transport.c `rofi_transport_fini`, `close_coll_groups` | NULL fids closed after a partial init; wrong fields cleared on close failure; real error code not reported | manual |
| R17 | real | all | transport.c `rofi_transport_dissemination_barrier`; core.c `rofi_barrier_internal` | the barrier fails when its progress call reads another operation's CQ error entry (a positive errno), so that PE leaves the barrier before its partners; `rofi_barrier_internal` drops the result, so nothing reports it | manual (review of an internal Rust study of ROFI, which had the same code) |
| R18 | perf | verbs (all but CXI) | transport.c `rofi_transport_cntr_wait_locked` (every counter wait: `rofi_wait`, sync put/get, send/recv, the manual MR exchange) | each pass of the counter wait calls `fi_cntr_wait(..., 10 ms)` on the counter's fd wait object, with `rofi->lock` held. On verbs that sleeps in epoll and is woken by an interrupt (plus a signal-socket read/write per wait), which adds 25-60% to every blocking operation and saves no CPU, since Lamellar's worker threads spin anyway | measurement (a trade study on an internal Rust copy of this wait, 2 nodes, verbs) |
| R19 | perf | all | transport.c `rofi_transport_wait_on_cntr` (`rofi_wait`, the sync put/get waits, the CXI barrier's send wait) | a wait with nothing outstanding on its counter still takes `rofi->lock` and reads the counters and the CQ; the get-counter half of `rofi_wait` after puts only, and a `rofi_wait` with nothing in flight (as Lamellar issues before a barrier), pay a lock round trip and a progress pass for nothing | measurement (the same trade study: idle-counter skip) and a soundness review of the skip |
| B1 | likely | all | mr.c `mr_add`, `mr_add_external`, region release; core.c `rofi_query_*` (the atomic-valid queries) | under FI_THREAD_DOMAIN libfabric takes no locks and the caller must serialise every call on the domain's objects. `fi_mr_reg` (with CXI's `fi_mr_bind`/`fi_mr_enable`) and the region's `fi_close` ran under `mr_lock` only, and `fi_query_atomic` under no lock, so they could run at the same time as posts and progress under `rofi->lock` on another thread (provider state corrupted; nothing seen yet) | Goblint (the FI_THREAD_DOMAIN model); the concurrency review |
| B2 | real | all | transport.c every blocking wait | a get or fetch-atomic in flight to a dead peer neither completes nor fails on verbs, so a survivor waits for good (R3 covers only failures that libfabric reports) | kill tests (the concurrency review: 3 of 4 runs hung; every `mp_killed_peer` run) |
| B3 | real | all | transport.c `rofi_transport_exchange_mr_info`, `sub_exchange_mr_info` | with one PE the exchange is skipped, so `iov[0]` stays zero: put/get/atomics to self fail ("No Key found", "No address found") | rofi_c `network_atomics` on 1 PE |
| L1 | likely | all | mr.c `mr_get` and its callers | descriptor returned after the lock is dropped; a concurrent `rofi_release` frees it (use after free) | manual |
| L2 | likely | all | core.c put/get/atomics, address translation; mr.c `mr_get_from_remote` | no end-of-region check; PE id not checked before indexing `el->iov`; no-op `el == NULL;` | cppcheck `constStatement`; rest manual |
| L3 | likely | FI_COLLECTIVE path | transport.c `sub_exchange_mr_info`, `get_user_coll_group` | `pes == NULL` dereferenced; `pes[i]` not range-checked; "this PE is in the set" check was dead code | clang 13 `core.NullDereference`, cppcheck `nullPointerRedundantCheck`, clang `DeadStores` |
| L4 | likely | all | transport.c `get_coll_group`, `get_user_coll_group` | join context is a stack slot that the in-flight join outlives on the error return | manual |
| L5 | likely | FI_COLLECTIVE path | transport.c `wait_on_context_comp` | no exit when its own op completes in error; `buf` not cleared between reads | manual |
| L6 | likely | all | transport.c `rofi_transport_barrier` | unsynchronised `global_barrier_id`; `(int)pow()` overflow beyond about 2^19 PEs | manual |
| H1 | hygiene | all | every ERR/WARN/DEBUG macro and about 100 call sites | format/argument mismatches (`%d` for `long` thread id, `size_t`, `fi_addr_t`; `%lu` for a pointer; `%o` for a node id) | gcc `-Wformat`, cppcheck `invalidPrintfArgType_*` |
| H2 | hygiene | all | core.c put/get, transport.c barrier put | local descriptor taken from the remote buffer's region | manual |
| H3 | hygiene | all | throughout | unchecked returns (`fprintf`, `snprintf`, `fi_close`, `munmap`, `pthread_*`) | clang-tidy `cert-err33-c` |
| H4 | hygiene | all | transport.c, mr.c, rt.c | parameter `rofi` shadows the global; rt.c parameters shadow file statics | gcc `-Wshadow`, cppcheck `shadowVariable` |
| H5 | hygiene | all | throughout | integer narrowing and sign conversions (`ssize_t` into `int`, `int rofi_mr_size`, `int invallen`, loop indices) | gcc `-Wconversion`/`-Wsign-compare`, clang-tidy `bugprone-narrowing-conversions` |
| H6 | hygiene | all | mr.c `mr_add` | page round-up of the size wraps near `SIZE_MAX` | manual |
| H7 | hygiene | all | mr.c `mr_add` | `HASH_FIND_PTR(&addr)` while `addr == NULL`; unused `err_iov` label | cppcheck `unusedLabel`, gcc `-Wunused-label` |
| H8 | hygiene | all | mr.c lookups | linear scan of every region on every RMA (performance) | manual |
| H9 | hygiene | all | core.c `rofi_parse_names_internal` | unchecked `calloc`/`strndup`; names leaked on early returns | gcc `-fanalyzer`, clang `unix.Malloc` |
| H10 | hygiene | all | transport.c `fi_getname`, `init_av` | `len = 64` for a 512-byte buffer; every PE assumed to share the local address length | manual |
| H11 | hygiene | all | rt.c, PMI | PMI value sizing: checked and sound (no change needed) | manual |
| H12 | hygiene | all | rt.c `rt_util_populate_node`, `rt_util_decode` | prefix hostname match (`node1` equals `node10`); decode accepts non-hex characters | manual |
| H13 | hygiene | all | rt.c `rt_abort` | dead `HAVE___BUILTIN_TRAP` block referring to an undefined SOS symbol | manual |
| H14 | hygiene | non-debug | transport.c provider selection | if/else with identical (empty) branches | clang `alpha.core.IdenticalExpr`, cppcheck `duplicateBranch` |
| H15 | hygiene | CXI | transport.c `rofi_transport_barrier_msg` | `floor((my_rank-1)/2)` on an unsigned rank wraps for rank 0 | gcc `-Wfloat-conversion`/`-Wsign-conversion` |
| H16 | hygiene | CXI | transport.c `rofi_transport_barrier_msg` | send buffers on the stack are not waited for before return | manual |
| H17 | hygiene | all | core.c `rofi_init_internal` | `hints` (and its `strdup`'d provider name) leaked on early returns | manual |
| H18 | hygiene | all | vendored simple PMI | unbounded key/value table index; `MPL_strncpy` with `n == 0`; socket fd leaks; `-Wformat-truncation` | gcc `-fanalyzer`, clang `alpha.security.ArrayBound`, gcc |
| H19 | hygiene | macOS | mr.c, configure.ac, ft_osd.h, unix/ | `__APPLE__` configuration cannot build; dead mach-o branch | manual |
| H20 | hygiene | all | transport.c every post | `atomic_max_u64(pending, fi_cntr_read(cntr))` lets the pending count catch up to completions | manual |
| H21 | hygiene | all, release too | transport.c, mr.c, rt.c | side-effect-free asserts in the hot path and as argument checks, live in release builds | manual |
| H22 | hygiene | tests | tests/ | `randperf.c` incompatible function-pointer type; signed/unsigned compares; wrong formats | gcc `-Wincompatible-pointer-types`, `-Wsign-compare`, cppcheck |
| H23 | hygiene | all | rofi.h | the public header uses `ssize_t` without including `<sys/types.h>`, so it does not compile on its own (the bindgen wrapper includes that header first) | Goblint (a minimal driver failed to parse) |
| H24 | hygiene | all | transport.c MR exchange (`sub_exchange_mr_info_coll`, `_manual`); mr.c `mr_lookup_from_remote` | a new region is in `mr_tab` before its `iov[]` is filled. The exchange writes `iov[]` holding `rofi->lock` or `sub_alloc_lock` but not `mr_lock`, while `mr_lookup_from_remote` (`rofi_get_local_addr_from_remote_addr`) reads every region's `iov[pe].addr` under the read lock: a C data race. No wrong result is known: aligned 8-byte stores are not torn on x86-64, and a zero entry matches no real address | Goblint (driver) |
| H25 | hygiene | all | transport.c `rofi_transport_exchange_mr_info` | `malloc` result written unchecked (NULL dereference when the allocation fails) | Infer Pulse |
| H26 | hygiene | all | tests/index_gather.c, tests/sub_alloc.c | test programs never free their index, result and PE-list buffers | LeakSanitizer (multi-PE ASan run) |
| FP1 | FP | all | mr.c, rt.c `HASH_ADD` | `core.DivideZero` in uthash bucket arithmetic; the bucket count is a nonzero constant | clang |
| FP2 | FP | all | mr.c `HASH_DEL` | `alpha.core.CastToStruct` on uthash's internal casts | clang |
| FP3 | FP | all | mr.c `mr_init` | `&_end - &__data_start` pointer subtraction is intended (linker symbols; configure checks it) | clang `alpha.core.PointerSub`, cppcheck `comparePointers` |
| FP4 | FP | all | transport.c exchange paths | `pes` "uninitialised": callers the analyzer does not see initialise it | clang `alpha.unix.cstring.UninitializedRead` |
| FP5 | FP | all | `nodes * sizeof(...)` allocations | 64-bit `size_t` with `nodes` <= 2^32 cannot overflow | clang `alpha.security.MallocOverflow` |
| FP6 | FP | all | mr.c `HASH_ITER` | `HASH_ITER` never yields NULL inside the loop body | cppcheck `nullPointer` |
| FP7 | FP | all | memset/memcpy/snprintf/strncpy | Annex K advice; every call is bounded | clang `security.insecureAPI.DeprecatedOrUnsafeBufferHandling` |
| FP8 | FP | all | uthash OOM, singleton `exit()` | `concurrency-mt-unsafe` on init-time-only `exit()` | clang-tidy |
| FP9 | FP | all | transport.c collective dispatch | `UnreachableCode`: the op comes from the caller | clang `alpha.deadcode.UnreachableCode` |
| FP10 | FP | CXI | transport.c barrier token buffers | `unassignedVariable`: the token content does not matter | cppcheck |
| FP11 | FP | all | rt.c encode/decode, transport.c `init_av` | implicit widening of small bounded products | clang-tidy `bugprone-implicit-widening-of-multiplication-result` |
| FP12 | FP | all | transport.c collective exchange | `core.uninitialized.ArraySubscript`: the same path as L3's NULL `pes`, reported there | clang 13 |
| FP13 | FP | all | vendored mpl.h `MPL_strncpy` via singleton `PMI_KVS_Put` | `alpha.security.ArrayBound` on `dest[n - 1]`: `n` is the key or value limit (256) and the destination holds 1024 bytes. The `n == 0` case was real and is fixed under H18 | clang 16 |
| FP14 | FP | all | core.c `rofi_parse_names_internal` cleanup, `rofi_free_names` | `-Wanalyzer-malloc-leak` of "<unknown>": the cleanup loops free every slot of a `calloc`'d array, which the analyzer does not follow (found by the re-run; it replaces the real H9 leaks) | gcc 14 `-fanalyzer` |

## Changes

Every change carries a `ROFI-<ID>` comment at the change site.

**Commits.** The bug fixes (R1-R16, L1-L6) are one commit. Several findings meet in the same few functions, so a split
commit would not build, or would build only by reverting parts of other fixes:
- R3, R4, R12 and L5 all rewrite the completion and error path in transport.c.
- R2, R7 and L6 all change the barrier.
- L1, L2, R5 and R6 all change the region lookup that put, get and the atomics share.

The Linux-only clean-up (H19), the hygiene work (in three commits: library, vendored PMI, tests), and a small follow-up
from re-running the analysis are separate commits. So are the later fixes B1, B3, H24 and B2 (one commit each, on
dev/rofi-open-0.9).

**Validation, for every change:**
- every configuration compiles, debug and non-debug;
- all tools were re-run over the 8 configurations, the PMI layer and the tests (results below);
- the bundled crate builds with `cargo check --features rofi-pmix`;
- the single-process tests were run on a login node with an mlx5 device: init, alloc, sub_alloc, put, get, barrier,
  add_u32, multi_mr, sharray and pp. Each gives the same result before and after the fixes. On one PE, put, get, barrier
  and add_u32 fail in the same way before and after, because there is no remote key to use.

Rows below add only the validation specific to that finding. "Slurm" means the multi-PE checks listed under "Tests
still to run".

### Bugs

| ID | Change (file: function) | Specific validation | Residual risk |
|----|-------------------------|---------------------|---------------|
| R1 | transport.c: `rofi_transport_get_small`, `_get_large` unlock before the error returns. | Slurm (error injection). | None known. |
| R2 | transport.c: new `rofi_transport_dissemination_barrier` unlocks on every error return. It also returns the result of its initial progress call, which used to be discarded. | Slurm. | None known. |
| R3 | transport.c: new `rofi_transport_cntr_wait_locked`. It takes the target from the pending count at entry and loops until successes plus errors reach it, waiting at most 10 ms per `fi_cntr_wait` and progressing between waits (since R18, CXI only; other providers poll). It returns `-FI_EIO` when the counter's error count has grown since the last wait on it reported errors (new per-counter `*_err_seen` fields). Send and recv count an op as pending only after a successful post, and return the wait result. `rofi_transport_locked_ctx_check_err` is removed. | Fault injection, one PE (`put_drop_wait`, `get_drop_sync`, `send_drop`: hang before, an error after); Slurm (out-of-window put, killed peer). | **The lock is still held for the whole wait**, as before. Decided: lock stays held across waits in 0.9.x; revisit in 0.10 (ROFI-LOCK1). The cost: while one thread waits, every other thread's ROFI call on that PE blocks behind it. R3 covers failures that libfabric reports, through the error counter or the CQ: such waits no longer hang. It does not cover operations that never complete: a get or fetch-atomic in flight to a dead peer still waits for good unless the B2 wait deadline (`ROFI_WAIT_TIMEOUT_MS`) is set. |
| R4 | transport.c: new `rofi_transport_print_cq_err` (`fi_strerror` for `err`, `fi_cq_strerror` for `prov_errno`). `ctx_check_err` prints every entry and returns it as an error. `check_rma_err` no longer reads error entries; progress reads, prints and returns them all. | Tool re-run; Slurm. | Error entries are diagnostics. With selective completion, the counters (R3) decide success or failure. |
| R5 | transport.h: new `rofi_transport_rma_addr()` (CXI: `addr - local_start`; otherwise `offset + remote_start`). core.c: `rofi_prepare_atomic_iov` uses it; the "no address" check is now on the remote start, since offset 0 is valid on CXI. | Compile only. | **Needs CXI validation by collaborators** (AtomicArray on rofi_c). |
| R6 | core.c: put and get, and transport.c: the barrier put, use `rofi_transport_rma_addr()`. | Compile only. | **Needs CXI validation by collaborators** (`register_external` regions whose address differs between PEs). |
| R7 | transport.c: the manual MR exchange uses per-peer token counts (`sub_alloc_seq_sent[]`, `sub_alloc_seq_recvd[]`, allocated in init). These stay consistent for teams of any membership. `sub_alloc_barrier_id` is no longer used. | Compile only. | **Needs CXI validation by collaborators** (overlapping sub-team allocations). It is also exercised on verbs only if `fi_query_collective` fails. |
| R8 | transport.c: `select_provider` handles NULL; no `fi_allocinfo` leak; a failed `fi_getinfo` returns an error; the info NULL check now comes before the DEBUG print. core.c: `rofi_init_internal` checks the transport init result. Every failure goes through one error path, which frees `hints`, the names, `remote_addrs` and the barrier arrays, tears down a partial transport, and sets `ROFI_STATUS_ERR`. | `FI_PROVIDER=nonexistent`: before, SIGSEGV (rc 139); after, an error chain and `rofi_init` returns an error. | None known. |
| R9 | core.c: `rofi_wait_internal` returns the first wait error; sync `rofi_get_internal`/`rofi_iget` return -1 when the wait fails; `flush_internal` returns the progress result. api.c: `rofi_flush` returns it. | Slurm. | See the Rust-visible changes below. |
| R10 | rofi_internal.h: `status` is `_Atomic`. api.c: `ROFI_REQUIRE_ACTIVE` replaces the asserts; calls on an inactive transport print an error and return -1 (0 for `rofi_has_atomics`; `rofi_barrier` returns). `rofi_wait`/`rofi_flush` return 0 once the transport is down. core.c: `finit` sets the END status under the lock right after `fini`, and `wait_on_cntr` checks `cq != NULL`. | Single-process test calling put, barrier, has_atomics, finit, wait and flush after `rofi_finit`: before, SIGABRT on the first call; after, the return values listed above. | A call racing `rofi_finit` can still pass the status check just before the transport closes. The `cq` check under the lock covers the waits; posts in that window fail in libfabric with an error. |
| R11 | mr.c: the CXI `err_mr` path closes the MR. core.c: alloc and sub_alloc call `mr_rm` after a failed exchange. | Compile (CXI); Slurm. | A peer that completed the exchange still holds the region. |
| R12 | transport.c: `rofi_transport_progress` drains every error entry, with no shadowed `ret`, and stops on `-FI_EAGAIN`. | Tool re-run (`-Wshadow` clean). | None known. |
| R13 | transport.c: new `barrier_msg_post` (retries `-FI_EAGAIN`, counts pending), `barrier_msg_poll`/`barrier_msg_wait` (count only real completions, print error entries and return them), no `abort()`. The function returns a value and waits for its sends before returning (also H16). | Compile only. | **Needs CXI validation by collaborators** (init at scale). |
| R14 | rt.c: singleton `rt_get` decodes straight from the table entry. | Single-process test: before, a value read back after a later `rt_put` was wrong (0x2222); after, it is correct (0x1111). | None known. |
| R15 | transport.c: `rt_put`/`rt_exchange` results are checked and returned. | Slurm. | None known. |
| R16 | transport.c: `ROFI_TRANSPORT_CLOSE` (NULL-safe, clears the right field); `info` set to NULL after freeing; `close_coll_groups` reports the real error code. | Exercised by the R8 test (fini after a failed init). | None known. |
| R17 | transport.c: the dissemination barrier fails only on a negative progress result (the CQ could not be read). A positive result is an unrelated operation's error entry: progress has printed it, and that operation's counter wait reports it (R3). core.c: `rofi_barrier_internal` returns the barrier result. api.c: `rofi_barrier` prints a failure. Its signature stays `void`, because the Rust bindings are generated from `rofi.h` and lamellar must keep building against a published `rofisys`. | Slurm, after only: the lamellar example regression (barrier_turn_wait_test, darc, collective_write, array_ops, stress_test and others) passes on `rofi_c` at 4 PEs on 2 nodes and 3 PEs on 1 node, verbs. The failure path was not provoked. | A real failure (CQ unreadable, failed token put) is only printed on this path, and the PE still leaves the barrier early. An internal Rust study returned it to lamellar, which panicked. Returning it from C needs a `rofi.h` signature change, which is the maintainer's decision. |
| L1 | mr.h/mr.c: new `rofi_mr_info` and `mr_lookup`/`mr_lookup_from_remote`, which copy start, size, descriptor, key and the peer's iov under the read lock. core.c: put, get, atomics, address translation and local descriptors use them. | Slurm (release while RMA is in flight). | The copied key can be stale if a region is released during an op. That gives a remote access error, not a use-after-free. |
| L2 | core.c: new `rofi_check_window` (start and end inside the region) for put, get and the atomics. mr.c: the lookups and `mr_get_from_remote` check `pe < nodes`; the no-op statement is now `el = NULL`. | Slurm (out-of-window put). | Out-of-window ops now fail locally with -1. |
| L3 | transport.c: new `rofi_transport_check_pes` (range check); NULL `pes` becomes the explicit all-PEs set; the exchange fails if this PE is not in the set; `get_user_coll_group` checks `pes`. | Tool re-run. | None known. |
| L4 | transport.c: heap join context in both join paths. On the error return after the join was posted, it is deliberately leaked (with `av_set`/`mc`), because the join may still complete. | Compile. | A small leak on that error path only. |
| L5 | transport.c: `wait_on_context_comp` clears `buf` every read, returns its own error, and completes other collectives' entries. | Slurm. | None known. |
| L6 | transport.c: `rofi_transport_barrier` takes the new `barrier_lock`; the stride is `uint64_t` arithmetic. | Slurm. | None known. |
| B1 | Every libfabric call on the domain's objects now runs under `rofi->lock`. mr.c: new `mr_register` (`fi_mr_reg`, CXI `fi_mr_bind`/`fi_mr_enable`, and the close on their error path) and `mr_deregister` (`fi_close`) take `rofi->lock` and are called with neither lock held. `mr_add` reserves the key and the address under `mr_lock`, unlocks, registers, then publishes the region (`HASH_ADD`) under `mr_lock` again; `mr_add_external` re-checks the duplicate after registering. `mr_rm` and `mr_free` unlink under `mr_lock` and deregister after unlocking, one region at a time. core.c: the atomic-valid queries go through `rofi_query_atomic_provider`, which takes `rofi.lock`, and their answers are cached per (mode, datatype, op) in relaxed atomics, reset by `rofi_init`, so a valid-check costs the lock once per combination. **Lock order:** `barrier_lock`, `sub_alloc_lock`, `coll_join_lock` before `rofi->lock`; `sub_alloc_lock` before `mr_lock` (the manual exchange's gets look up regions); `mr_lock` and `rofi->lock` are never held together, in either order. rofi_internal.h re-declares the four mr.c entry points with EXCLUDES(`rofi->lock`, `rofi->mr_lock`) (mr.h cannot: the struct is incomplete there). | clang `-Wthread-safety` clean in 8 configurations (clang 13.0.1, 16); Goblint: the FI_THREAD_DOMAIN race and the 5 model `fid.ops` races are gone (below); login-node fault set unchanged; Slurm (below). | A registration now waits for a counter wait holding `rofi->lock` (ROFI-LOCK1), as every post already did. |
| B3 | transport.c: new `rofi_transport_set_self_iov` writes this PE's own `{start, key}` into `iov[me]` under `mr_lock`; `exchange_mr_info` and `sub_exchange_mr_info` call it when `nodes == 1` instead of leaving the entry zero. | Login node, 1 PE: `rofi_put`, `rofi_get`, `rofi_add_u32` and `rofi_index_gather` now pass (before: "No Key found" / "No address found", index_gather rc 1); the other tests unchanged (`rofi_barrier` fails in its own setup, alloc of size 0, before and after). Slurm: Lamellar `network_atomics` on 1 PE rc 0 (before 101, "No address found"). | None known. |
| B2 | Opt-in wait deadline `ROFI_WAIT_TIMEOUT_MS`; see "Wait deadline (ROFI-B2)" for the design, the per-wait progress counts and what is safe after a timeout. transport.c: `rofi_deadline_t` and `rofi_transport_deadline_expired` (no clock read when unset) in every blocking wait; `rofi_transport_timed_out` sets the sticky `wait_failed` flag. api.c: `ROFI_REQUIRE_LIVE` on every communicating entry point; `rofi_barrier` aborts on a timeout; `rofi_finit` returns its result. core.c: blocking put/get return -110 for a timeout; finit skips its barriers when failed. lamellar-runtime rofi_c `fabric.rs`: `wait_all`/`thread_wait` panic on a failed wait (they ignored it), `progress_all` on -110. | Login node, fault shim (`lose`, `late=MS`): lost_wait and lost_get_sync return -110 after 2.0 s with the deadline 2000 ms, then every call -110 and finit -1; slow_peer (completions 4 s late, deadline 2 s) completes; unset, lost_wait hangs as before. Slurm kill tests (below): every survivor returns -110 at 5.0 s (2 and 4 PEs) or aborts in the barrier. | Off by default, so a dead peer still hangs a job that does not set it. A barrier partner later than the deadline (skew) is taken for failed. After a timeout the lost operations stay outstanding until finit. |

### Performance

| ID | Change (file: function) | Specific validation | Residual risk |
|----|-------------------------|---------------------|---------------|
| R18 | transport.c: `rofi_transport_cntr_wait_locked` no longer calls `fi_cntr_wait`; each pass reads the success and error counts and runs one progress pass (`fi_cq_read`), which drives verbs' manual progress. `rofi->lock` is still held for the whole wait (ROFI-LOCK1 unchanged), so no operation is posted during it and the entry-time target stays exact. Error accounting (R3, R4, R12) is unchanged, and the wait still ends when an operation fails. **CXI keeps the bounded `fi_cntr_wait(..., 10 ms)` unchanged** (`#ifdef __OFI_PROV_CXI__`; compile-only here). The counters keep their `FI_WAIT_UNSPEC` wait objects. | Login node, one PE, verbs: the fault-injection set (run-local.sh) gives the same outcome for every test before and after (put_drop_wait, get_drop_sync and send_drop still return an error, not a hang); the ASan+UBSan and TSan builds of both raise no report. Slurm, 2 nodes, verbs (srun --mpi=pmi2): `tests/` suite and mt_stress at 2 and 4 PEs and the multi-PE fault set, same results before and after (mp_killed_peer times out on both, ROFI-B2). Lamellar rofi_c example regression (188 runs: 2 PEs on 2 nodes and 4 PEs on 2 nodes) passes before and after. Benchmarks, 2 nodes x 1 PE, 5 runs per side, ratio of medians new/old with disjoint ranges: small blocking ops 0.75-0.85 (UnsafeArray 8 B put_buffer 0.94 at 4 threads/PE, 0.79 at 1; P2P AM 0.79; AtomicArray put_buffer 0.83), barrier 0.85 (4 threads) and 0.63 (1 thread); bulk bandwidth, histo and small reductions unchanged; no metric worse. CXI: compile only. | A waiting thread now spins on its core instead of sleeping; Lamellar's worker threads spin anyway, and the study measured no extra CPU. A standalone ROFI program that blocks in `rofi_wait` for a long time uses a full core while it waits. |
| R19 | transport.c: `rofi_transport_wait_on_cntr` returns at once, without the lock, when the counter's pending count is not above the highest count a finished wait saw complete (new `put_done`/`get_done`/`send_done`/`recv_done` in `rofi_internal.h`, raised only at the end of `rofi_transport_cntr_wait_locked`, under the lock, with release; read with acquire). The locked send/recv waits are not skipped (they always have an operation outstanding). Sound under three conditions, stated at the site: **(A1)** what the caller waits for must happen-before the call (posted earlier by the same thread, or by a thread that synchronised with it through a mutex or an atomic); a post that is only earlier in wall-clock time is no longer guaranteed to be covered, as it was by the lock-held wait. **(A2)** the counting invariants: every operation on these counters goes through the counted post paths, which raise the pending count under `rofi->lock` in the same critical section as the post; nothing else completes on the counters; done <= pending. **(A3)** a skipped wait makes no libfabric call, so it makes no progress: a caller that needs progress without waiting for anything must call `rofi_flush`. The `rofi_wait` doc comment (api.c) says so. | Compile-checked in all 8 configurations (clang thread-safety analysis clean). Login node: fault-injection set, ASan+UBSan and TSan builds (including the 4-thread mt_stress) as R18, no report. Slurm, 2 nodes, verbs: `tests/` suite and mt_stress at 2 and 4 PEs, multi-PE fault set, and the 188-run Lamellar rofi_c regression all pass with R18+R19. Benchmarks (as R18, vs R18 alone): barrier 0.81 (4 threads) and 0.88 (1 thread) further, AM and put latencies equal or slightly better. array.sum() (histo `sum`) measured 7% slower than the R18 build, but that is the rebuilt binary's code layout, not the skip (R19-L under "Field observations"): in one binary with the skip switched at run time, 2 nodes x 1 PE, 5 runs per side, at 4 and 1 threads/PE, the sum is unchanged (1.00) and with the skip on, barrier 0.82 / 0.88 (disjoint), UnsafeArray 8 B put_buffer 0.95 (disjoint) / 0.98, P2P AM 0.97 (disjoint) / 0.99; none of the requested metrics worse. | Under A1 none known; Lamellar's rofi_c callers satisfy A1 (they wait for their own posts, or for posts ordered by its ticket scheme and mutexes). A program relying on the wall-clock reading of `rofi_wait` from another thread could return before an unsynchronised post completes. |

### Hygiene

| ID | Change, or the reason for none | Residual risk |
|----|--------------------------------|---------------|
| H1 | rofi_debug.h / transport.h: `(int)` thread id; all call sites given formats that match their arguments (`PRIx64`/`PRIu64`, `%zu`, `%u`, `%p`). The pending counter is printed in place of a counter's fid pointer. mr.c includes `<inttypes.h>`. | None. |
| H2 | core.c: new `rofi_local_desc()`. It uses the remote region's descriptor only when the local buffer lies entirely in that same region (no extra lookup), and otherwise looks up the local buffer's own region (NULL if there is none). The barrier put passes NULL. The providers in use ignore `desc` today (rxm without `FI_MR_LOCAL`, CXI without hybrid MR descriptors), so nothing changes on the wire. | One extra region lookup per put/get when the local buffer is outside the target's region. |
| H3 | Diagnostic `fprintf`s are `(void)`-cast in the macros. rt.c: `snprintf` truncation of a KVS key is an error. mr.c: new `mr_release` reports a failed `fi_close`/`munmap` (results unchanged: the region is gone either way); error-path closes are `(void)`. **Not changed:** `pthread_*` returns. Default mutexes fail only on misuse, and checking every lock call adds noise without catching anything. | None. |
| H4 | rofi_internal.h: the global `rofi` is hidden behind `ROFI_TRANSPORT_NO_GLOBAL`, which transport.c and mr.c define. rt.c: parameters renamed. | None. |
| H5 | Explicit `(int)` on the `ssize_t` libfabric returns (errno or count); `size_t` in `rofi_mr_size`, `rt_util_encode` and `parse_names`; unsigned loop indices; `uint64_t` team ids in the manual exchange; `(uint64_t)` on the pointer differences passed to `MIN`. | None. |
| H6 | mr.c: `mr_add` fails if the page round-up would wrap. | None. |
| H7 | mr.c: removed the `HASH_FIND_PTR` on NULL (it never matched) and the `err_iov` label. | None. |
| H8 | **Not changed.** It is a performance issue that needs a new data structure (an interval map). It is not a hygiene edit. | Lookup cost grows with the number of regions. |
| H9 | core.c: `rofi_parse_names_internal` checks every allocation and frees everything on failure; `rofi_init_internal` returns `-ENOMEM` through its error path. | None. |
| H10 | transport.c: `len = sizeof(epname)`; `init_av` names the address-length mismatch case in its error message. | PEs must still share one address length (a mismatch fails cleanly). |
| H11 | No change: checked and sound. | None. |
| H12 | rt.c: exact hostname match (with a length check before the decode); `rt_util_decode` rejects non-hex characters. | None. Only `rt_get_node_rank` uses the node table, and nothing calls it. |
| H13 | rt.c: removed the dead `__builtin_trap` block. | None. |
| H14 | transport.c: one `DEBUG_MSG` with a conditional argument. | None. |
| H15 | transport.c: unsigned tree arithmetic; the parent is computed only for rank > 0. | None. |
| H16 | Fixed with R13: the barrier waits for its sends. | None. |
| H17 | Fixed with R8: `fi_freeinfo(hints)` on every path. | None. |
| H18 | simple_pmiutil.c: bounded key/value table index and value terminator. mpl.h: `MPL_strncpy` with `n == 0` reports failure. simple_pmi.c: sockets closed on the error returns of `PMII_singinit` and `PMII_Connect_to_pm`; bounded `%s` in two error messages. The remaining gcc `-Wconversion` hits in vendored code are left alone. | The vendored PMI now differs from upstream MPICH in these lines. |
| H19 | macOS code removed (see "Platform"). `configure` was regenerated with `sync-rofi.sh --regenerate`, using the same autoconf 2.69 and automake 1.16.1 as before. Only `configure` (9 lines) and `.autotools-stamp` changed. | None. |
| H20 | **Not changed.** The `atomic_max_u64` catch-up protects against counter increments that ROFI does not track. Removing it changes when waits finish. With R3, a lost count no longer causes a hang. | Pending counts can overstate the work that was posted. |
| H21 | The hot-path asserts went with the R3 rewrite and the API asserts with R10. transport.c: `init_av` returns `-ENOMEM` instead of asserting. rt.c: the singleton size asserts are checks and `rt_get_node_rank` range-checks its argument. mr.c: a redundant `assert(err == 0)` is removed. No `assert` remains in `src/`. | None. |
| H22 | randperf.c: `put_op` takes its value by pointer like `get_op`. Before, the call through `op_ptr` put the bits of a pointer, read from a dead stack slot. Also fixed: signed/unsigned compares, `%p`/`%llu` formats, and an uninitialised pointer printed by `sub_alloc.c`. Unused variables in the tests are left alone. | randperf's put mode now writes the intended value. |

| H23 | rofi.h includes `<sys/types.h>`. | None. |
| H24 | Changed: the exchanges write `iov[]` under `mr_lock` for writing. Manual path: the copy from `sub_alloc_buf` inside `sub_alloc_lock` (that order already existed: the exchange's gets take `mr_lock` for the lookup). Collective path: `rofi->lock` is released first, then the copy runs under `mr_lock`, so `mr_lock` is still never taken inside `rofi->lock`. Init exchange: it gathers into a scratch array and copies under `mr_lock`. The other option, filling `iov[]` before the region goes into `mr_tab`, was not taken: it splits `mr_add` into a register step and a publish step and moves the publish after the exchange in core.c's alloc, sub_alloc and R11 error paths, which is more change in more places for the same result, while the lock keeps every `iov[]` write and read under `mr_lock`, which Goblint can check. Goblint: no race names either copy any more. | None known. |
| H25 | transport.c: `rofi_transport_exchange_mr_info` returns `-ENOMEM` when the allocation fails. | None. |
| H26 | tests: `index_gather` frees `indices` and `gathered`, `sub_alloc` frees `first_half_pes` before exit. | None (test programs only). |

### Not classed as findings, left unchanged

These categories came out of the tool runs but were not classed as findings. They were not changed:
- `-Wpointer-arith` / cppcheck `arithOperationsOnVoidPointer`: GNU `void *` arithmetic throughout (the follow-up commit
  removed the instances that the fixes had added).
- `-Wmissing-prototypes`: internal functions without a header prototype.
- `-Wcast-qual`: in the CXI extension header and one cast in transport.c.
- `-Wunused-*`: unused variables and parameters.
- The `FI_MR_BASIC` deprecation warning. Changing `mr_mode` changes addressing and registration behaviour.

## Analysis before and after

The same scripts and flags were run over the same 8 configurations. A diagnostic is counted once per unique
(tool, location, message), across all configurations.

**Library sources** (`src/*.c`). These are unique diagnostics, so the same warning in several configurations
counts once:

| Tool | Before | After |
|------|-------:|------:|
| gcc 8 (analysis flags) | 322 | 59 |
| gcc 14 `-fanalyzer` | 138 | 13 |
| clang 16 `--analyze` | 49 | 28 |
| clang 13 `--analyze` | 26 | 3 |
| clang-tidy 16 | 401 | 18 |
| cppcheck 2.4 | 116 | 59 |
| **Total** | **1052** | **180** |

No checker reports more diagnostics after the fixes than before. The signatures that belong to findings:

| Finding | Signature | Before | After |
|---------|-----------|-------:|------:|
| R3, R12, H4 | gcc `-Wshadow` | 122 | 0 |
| R3, H4 | cppcheck `shadowVariable`/`shadowArgument`/`shadowFunction` | 4 | 0 |
| R3, R2 | clang `deadcode.DeadStores` (both clangs and clang-tidy) | 51 | 0 |
| R8, L3 | clang `core.NullDereference` | 4 | 0 |
| R9, R13 | clang `-Wreturn-type` | 2 | 0 |
| L2 | cppcheck `constStatement` | 1 | 0 |
| L3 | cppcheck `nullPointerRedundantCheck` | 2 | 0 |
| H1 | gcc `-Wformat=` | 73 | 0 |
| H1 | cppcheck `invalidPrintfArgType_*` | 57 | 29 |
| H3 | clang-tidy `cert-err33-c` | 287 | 0 |
| H5 | gcc `-Wconversion` / `-Wsign-conversion` / `-Wsign-compare` / `-Wfloat-conversion` | 65 / 41 / 46 / 2 | 0 / 0 / 0 / 0 |
| H5 | clang-tidy `bugprone-narrowing-conversions` | 70 | 0 |
| H7 | gcc `-Wunused-label`, cppcheck `unusedLabel` | 3 | 0 |
| H9 | gcc `-fanalyzer` null/leak | 6 | 2 (FP14) |
| H9 | clang `unix.Malloc` | 6 | 0 |
| H14 | clang `IdenticalExpr`, cppcheck `duplicateBranch` | 2 | 0 |
| (tool) | gcc `-Wjump-misses-init` | 6 | 0 |

What remains:
- **FP1-FP12**, unchanged. Nothing was suppressed, so there are no tool-silencing comments or pragmas.
- **The 29 cppcheck `invalidPrintfArgType_uint` hits** are `%lu` for `size_t`/`uint64_t`. Both are `unsigned long` on
  every Linux ABI that ROFI supports, and gcc's `-Wformat` is clean. cppcheck reports these as "portability".
- **The categories that were not classed as findings** (listed above).
- **FP14**, which came out of the re-run.

**clang 16 `-Weverything`** (CXI configuration, `api.c` and `transport.c`; the same command on both trees):
- To zero: `-Wformat` (110), `-Wshorten-64-to-32` (55), `-Wshadow` (50), `-Wsign-conversion` (15), `-Wsign-compare` (14),
  `-Wreturn-type` (2), `-Wfloat-conversion` (2), `-Wimplicit-int-float-conversion` (2).
- Up because of the fixes:
  - `-Watomic-implicit-seq-cst` (0 to 25): R10 made the status field `_Atomic`. Its plain reads and writes are
    sequentially consistent on purpose, the strongest and simplest ordering for a once-per-call state check.
  - `-Wgnu-zero-variadic-macro-arguments` (92 to 117): the new error messages without arguments use the existing GNU
    `args...` macros.
  - `-Wbad-function-cast` (0 to 1): the barrier's existing `ceil(log2(...))` round count is now cast explicitly.
- All three are pedantic `-Weverything`-only categories, and none is enabled in any build.

**PMI layer** (`src/pmi-simple/`), 89 to 84:
- The two `-Wformat-truncation` hits and three of the four gcc `-fanalyzer` fd leaks are gone (H18).
- The one fd leak left is on the parent's error returns after the singleton `mpiexec` spawn. Upstream never closes the
  listening socket on that path, success included. The path is not used under srun or prterun, so it was left as it is.
- clang's `alpha.security.ArrayBound` in `MPL_strncpy` remains (FP13).
- The rest is `DeprecatedOrUnsafeBufferHandling` (FP7) and cppcheck style in vendored code.

**Tests** (`tests/`), 60 to 38:
- `-Wincompatible-pointer-types`, `-Wsign-compare`, `-Wformat=` and `uninitvar` are gone (H22).
- What remains is unused variables and cppcheck `%d`-for-`unsigned` style.

**Compiler warnings in normal builds.** `gcc -O2 -Wall` over all 8 configurations, debug and non-debug, and all five
library sources: 2082 warnings before, 36 after, and 0 errors in both. The 36 are unused variables and the
`FI_MR_BASIC` deprecation, both pre-existing and left alone. A full single-configuration build of the library and tests
(verbs, libfabric 2.7, `-Wall`) gives 189 warnings before and 11 after.

## Lock annotations (clang -Wthread-safety)

ROFI's locks carry clang thread-safety annotations, and `rofi-sys/tools/thread-safety-check.sh` builds the five library
sources in all 8 configurations under `-Wthread-safety -Wthread-safety-beta` and fails on any diagnostic.

**What is annotated.**
- `rofi_internal.h` defines `ROFI_REQUIRES`, `ROFI_EXCLUDES`, `ROFI_ACQUIRE`, `ROFI_RELEASE`, `ROFI_TRY_ACQUIRE` and
  related macros. They expand to clang attributes on clang and to nothing on gcc, so gcc builds are unchanged (the gcc
  `-Wall` count over the 8 configurations stays at 36).
- The locks are `rofi_mutex_t` and `rofi_rwlock_t`: the pthread types, marked as capabilities. Every lock and unlock
  goes through small inline wrappers (`rofi_mutex_lock`, `rofi_mutex_trylock`, `rofi_rwlock_rdlock`, ...) that carry
  ACQUIRE/RELEASE.
- 29 transport.h prototypes and 14 static functions in transport.c state the lock they need (REQUIRES `rofi->lock`:
  progress, error checks, the locked counter wait, the collective-group table) or must not be called with (EXCLUDES:
  every entry point that takes the lock itself, including barrier, sub-allocation and collective join with their
  second lock).
- `ROFI-TSA` comments explain the annotations that are not obvious.

**Limits in C.** clang cannot resolve a GUARDED_BY on a struct member that names a sibling member. Clang 13 and 16 give
"undeclared identifier", and clang 21's late parsing resolves the name to a free `lock`, not `rofi->lock`.
ACQUIRED_BEFORE between members fails the same way. So the data is covered through the functions that touch it, and
lock order is left to Goblint (below).

**Lock order (since B1).** Outer to inner: `barrier_lock`, `sub_alloc_lock` and `coll_join_lock` are taken before
`rofi->lock`; `sub_alloc_lock` is also taken before `mr_lock` (the manual MR exchange's gets look up regions, and since
H24 its `iov[]` copy takes `mr_lock` for writing). `mr_lock` and `rofi->lock` are never held together, in either
order: mr.c drops `mr_lock` before it registers or closes a region under `rofi->lock`, and the collective exchange
drops `rofi->lock` before its `iov[]` copy. Every libfabric call on the domain's objects runs under `rofi->lock`
(FI_THREAD_DOMAIN). The mr.c entry points (`mr_add`, `mr_add_external`, `mr_rm`, `mr_free`) are annotated
EXCLUDES both, through re-declarations in `rofi_internal.h` (in `mr.h` the transport struct is incomplete, and an
annotation naming its members does not compile).

**R3 / ROFI-LOCK1.** `rofi_transport_cntr_wait_locked` is annotated as it is: REQUIRES `rofi->lock`. The analysis has no
notion of blocking, so the decided design (the lock stays held across counter waits in 0.9.x; revisit in 0.10 under
ROFI-LOCK1) needs no workaround and raises no diagnostic. The one code change the annotations needed: the init error
path now takes `rofi.lock` around `rofi_transport_fini`, as `rofi_finit` does (nothing else can hold it during init).

**Results.** Clean in all 8 configurations with clang 16.0 (ROCm 5.6) and clang 13.0.1.

**Demonstration (R1/R2 class).** In a scratch copy of the fixed tree, two fixes were reverted: the R1 unlock before
`get_small`'s error return, and the R2 unlock before the dissemination barrier's progress-error return. Every
configuration then gives two diagnostics: "mutex 'rofi->lock' is not held on every path through here", one at the end
of each function, each with a note pointing at the acquire. A second scratch change also fails the check:
- dropping the lock from `rofi_flush_internal` gives "calling function 'rofi_transport_progress' requires holding mutex
  'rofi.lock' exclusively";
- calling `rofi_transport_wait_on_cntr` with the lock held gives "cannot call function ... while mutex 'rofi->lock' is
  held" (a self-deadlock).

## Dynamic checks

### Tools and builds

| Tool | Version | Use |
|------|---------|-----|
| ASan + UBSan | gcc 14.2.0 (`-fsanitize=address,undefined`) | `rofi-sys/tools/sanitizer-build.sh asan` |
| TSan | clang 16.0 (ROCm 5.6) (`-fsanitize=thread`) | `rofi-sys/tools/sanitizer-build.sh tsan` |
| Fault injection | `tests/fault-inject/fi_inject.c` (LD_PRELOAD shim) | `tests/fault-inject/run-local.sh`, `run-multi.sh` |
| libfabric | 2.7.0 (the bundled build), shared | provider `verbs;ofi_rxm`, mlx5 |

`rofi-sys/tools/build-rofi-tests.sh` builds a ROFI tree, its `tests/` programs, the shim and the fault tests outside
autotools, in the verbs / `__OFI_VERSION__=207` / non-debug configuration. The same script built both trees: the
fixed tree and the pre-fix tree (09456ab9). `tests/fault-inject`, `tests/goblint` and `tests/sanitizers` are
development-only, and `sync-rofi.sh` keeps them out of `rofi-sys/rofi`.

### The fault-injection shim

libfabric's data path is static inline: `fi_read`, `fi_write`, `fi_inject_write`, the atomics, `fi_send`/`fi_recv`,
`fi_cq_*`, `fi_cntr_*`, `fi_av_insert`, `fi_endpoint` and the `*_open` calls all jump through per-object ops tables.
Neither LD_PRELOAD nor `--wrap` can intercept them. Of the calls ROFI makes, only `fi_getinfo` and `fi_fabric` are
exported, so the shim interposes those two. It looks up the real versioned symbols with `dlvsym`, because
`dlsym(RTLD_NEXT)` returns the 1.0 compatibility `fi_getinfo`, which loops. It then replaces the ops table of every
fabric, domain, endpoint, CQ, counter and AV that ROFI opens with a wrapped copy. Objects that providers open
internally (rxm's verbs objects) are not wrapped. ROFI must link libfabric shared.

Rules come from `ROFI_FI_FAIL=fn:selector:action[,...]`:
- selectors: `N` (Nth call), `N-M`, `N+`, `*`, `pX` (probability X);
- actions: an error code (`-FI_EAGAIN`, `-5`), returned without reaching the provider. For operations, also:
  - `fake`: post nothing and count the operation as completed (the bound counter's success count grows);
  - `drop`: post nothing and count it as completed in error (the error count grows), which is all a provider reports
    for a failed operation under selective completion;
  - `cqerr[=code]`: as `drop`, plus an error entry on the CQ.

  For `fi_cq_read`, `cqerr` queues an error entry; for `fi_av_insert`, `short` inserts one address fewer than asked.

Other settings: `ROFI_FI_RANKS` limits rules to some PEs, `ROFI_FI_DEFER` arms them only from `rofi_fi_inject_arm()`
(after init), and `ROFI_FI_LOG` and `ROFI_FI_SEED` control logging and the random seed.

### Fault injection, one PE (login node, verbs, mlx5)

Single-process runs: one PE, so the peer is this PE. The tests give the region a self key, through ROFI's
exported `mr_get`, so put/get go out to the NIC. Timeout 20 s per test.

| Test (finding) | Injected | Before (09456ab9) | After |
|----------------|----------|-------------------|-------|
| init_fail_getinfo (R8) | `fi_getinfo` fails | CRASH (SIGSEGV; UBSan: NULL member access in `select_provider`) | `rofi_init` = -61; a later put returns -1 |
| init_fail_cq_open (R8, R16) | `fi_cq_open` fails | CRASH (SIGSEGV; UBSan: NULL `cq` in `fi_cq_read` from the init barrier) | `rofi_init` = -12 |
| init_fail_av_insert (R8, R16) | `fi_av_insert` fails | `rofi_init` returns 0 | `rofi_init` = -22 |
| get_error_then_call (R1) | `fi_read` returns -EIO | HANG: the next call blocks on `rofi->lock` (gdb: `__lll_lock_wait` in `rofi_flush_internal`) | get -1; flush and put work |
| get_eagain_cqerr (R1, R4) | `fi_read` -EAGAIN; a CQ error queued | HANG | get -1; flush and put work |
| put_drop_wait (R3, R9) | put `drop` | HANG (`fi_cntr_wait(-1)`) | `rofi_wait` = -5 |
| get_drop_sync (R3, R9) | sync get `drop` | HANG | get -1 |
| send_drop (R3) | send `drop` | HANG | send -1 |
| cqerr_lost (R4) | one put `cqerr` | the entry is consumed and the next put returns 0 | the next put returns -1 |
| cq_drain (R12, R9) | three puts `cqerr` | one flush drains 1, returns 0 (or garbage: no `return`) | one flush drains 3, returns -5 |
| put_out_of_window (L2) | none (a 64-byte put 8 bytes before the end of the region) | posted to the NIC | rejected locally, nothing posted |
| bad_pe (L2) | none (PE 1000) | put rejected; `rofi_get_remote_addr` reads `iov[1000]` (ASan heap-buffer-overflow) | both rejected |
| coll_join_bad_pe (L3) | none (`pes` = {1000}) | join returns 0 after reading past `remote_addrs` (ASan heap-buffer-overflow in one run of two) | -22 |
| eagain_storm (control) | `fi_inject_write` -EAGAIN 1000 times, `fi_read` -EAGAIN with probability 0.9 | retried, no failed calls | the same |
| atomic_error (control) | `fi_atomic` returns -EIO | -5 | -5 |
| mt_stress (control) | none; 4 threads x 200 put/get/atomic/barrier iterations | completed | completed |
| lost_wait (B2), `ROFI_WAIT_TIMEOUT_MS=2000` | put `lose` (posted, never completes) | HANG | `rofi_wait` = -110 after 2.0 s; a later put, flush and wait -110; `rofi_finit` -1 |
| lost_get_sync (B2), 2000 ms | sync get `lose` | HANG | get -110 after 2.0 s |
| slow_peer (B2), 2000 ms | 8 puts `late=500` (they complete one by one, 500 ms apart: 4 s in all, longer than the deadline, but the count moves every 500 ms) | completed | completed, `rofi_wait` = 0 after 4.0 s |
| lost_wait_nodeadline (B2) | put `lose`, variable unset | HANG | HANG (the default is unchanged) |
| mt_stress_real (control) | none; mt_stress with a real self key | completed | completed |

For the B2 rows and mt_stress_real, "Before" is bc809b28 (they were added with B2).

### Sanitizers, one PE

| Build | Result |
|-------|--------|
| ASan+UBSan, fixed | every test above has the same outcome as the plain build; no report |
| ASan+UBSan, pre-fix | the crashes above (UBSan NULL accesses, R8), the L2/L3 overflows above, and a LeakSanitizer leak of the KVS value buffer in `rt_init` (the R14 repointing) in four tests |
| TSan, fixed and pre-fix | no report in any test, `mt_stress` included (4 threads on one PE). The pre-fix init failures crash under TSan too (R8) |
| Lamellar `array_put_get`, 1 PE, rofi_c, ASan `librofi.so.0` | rc 0; no ASan or UBSan report; LeakSanitizer reports only PMIx's own allocations (now suppressed) |

**Lamellar with a sanitized rofi_c (stable Rust).**
- How: the example is built as usual (features `rofi-pmix,rofi-shared`, stable toolchain). Its RUNPATH names the
  rofisys `out/lib`, so an `LD_LIBRARY_PATH` dir holding only the ASan `librofi.so.0` takes precedence (same soname,
  same PMI namespace). The original PMIx-based `libpmi_simple.so.0` follows in `LD_LIBRARY_PATH`.
- libasan is preloaded into the PE only: prterun runs `env LD_PRELOAD=... <example>`. The Rust code is not
  instrumented; ASan sees ROFI's code and every heap allocation.
- `FI_MR_CACHE_MONITOR=uffd` is required. libfabric's default memhooks monitor patches `mmap` in place. With libasan
  preloaded, that is ASan's interceptor, and the PE dies with SIGILL in `ofi_write_patch`. `sanitizer-build.sh` writes
  the setting into its `san-env.sh`.
- One PE runs only examples that need no remote key: `rdma_put` needs 2 PEs, and `network_atomics` on 1 PE failed with
  "No address found" in `rofi_prepare_atomic_iov`. That failure was ROFI-B3 (RMA to self on 1 PE), not a sanitizer
  finding; since B3 it passes on 1 PE (Slurm job 186602).
- TSan on the Lamellar side would need the Rust code instrumented too. That means nightly `-Zsanitizer=thread` with
  `-Zbuild-std`, as an internal-only experiment outside crate code. It was not done.

**False-positive sources and suppressions** (`tests/sanitizers/*.supp`):
- Memory written by the NIC (RDMA writes, atomics, completion entries) is invisible to all sanitizers. ASan reports
  nothing for it, true or false, and TSan cannot see the remote writer.
- libfabric and rdma-core are not instrumented. Their interceptor calls, their own leaks (`leak:` entries) and their
  progress threads and atomics (`race:` entries) are suppressed by library.
- Do not add `called_from_lib:libfabric.so` to `tsan.supp`. It hides libfabric's lock but not the unlock in its
  destructor (`fi_fini`), which then reads as "unlock of an unlocked mutex" at every exit.
- ROFI-L4's deliberate leaks of a join that failed after it was posted are suppressed by function name.
- PMIx, which is linked statically into Lamellar binaries, keeps its key index and cached values until exit
  (`leak:pmix_`).

### Multi-PE jobs

The jobs as first prepared; their results on dev/rofi-open-0.9 follow the table.

| Job | PEs | Builds | Expected |
|-----|-----|--------|----------|
| fault set (`run-multi.sh fault`) | 2 | pre-fix, fixed | mp_init_fail: crash before, INIT-ERROR after (R8, R10). mp_barrier_cqerr: hang before (R2), barrier and flush return after. mp_out_of_window: posted before, rejected with the connection intact after (L2). mp_sub_alloc_bad: rejected after (L3). mp_killed_peer: ERROR-RETURNED, or a timeout when a get is in flight to the dead peer (ROFI-B2; with the B2 deadline set, -110 within the deadline) |
| `tests/` suite and mt_stress (`suite`, `mt`) | 2, 4 | pre-fix, fixed | every test that passes before passes after; `rofi_randperf` builds only after H22; mt_stress COMPLETED on every PE |
| ASan+UBSan (`all`) | 2 | fixed (pre-fix for contrast) | no report from ROFI code on the fixed tree |
| TSan (`mt`, `suite`) | 2 | fixed, pre-fix | no report from ROFI code; a lock-order report about `rofi->lock` held across a wait would be the decided R3 design (ROFI-LOCK1) |
| Lamellar rofi_c examples with the ASan `librofi.so.0` | 2 | fixed | `rdma_put`, `array_put_get` and `network_atomics` with no ASan or UBSan report |

`run-multi.sh` launches with `srun --mpi=pmi2`. ROFI's simple PMI speaks the PMI-1 wire protocol, which Slurm's
pmi2 plugin serves. It spreads 4 PEs over the allocation's nodes, and it does not set `FI_PROVIDER` (ROFI picks verbs).

### Multi-PE results (dev/rofi-open-0.9, Slurm, verbs, 16 Dec)

bc809b28 ("base") against dev/rofi-open-0.9 at c062a8b1 (B1, B3, H24, B2; "new"). `srun --mpi=pmi2`, `FI_PROVIDER`
unset except where a test sets it for its own launch, `LAMELLAR_ROFI_PROVIDER=verbs`. No node rebooted or failed a
snapshot in any job.

| Job | Nodes | What | base | new |
|-----|------:|------|------|-----|
| 186599 | 4 | `tests/` suite (14 programs) and mt_stress at 2 PEs (2 nodes) and 4 PEs (4 nodes) | all rc 0, mt_stress COMPLETED | the same |
| 186608 | 4 | multi-PE fault set (11 entries; 186599 ran it first, with the HANG label below) | see the next table | see the next table |
| 186600 | 2 | ASan+UBSan (gcc 14), fault set, suite and mt_stress | - | same outcomes as the plain build, no ASan, UBSan or LSan report |
| 186604 | 2 | TSan (clang 16), mt_stress and suite | - | all rc 0, no ThreadSanitizer report |
| 186601 / 186602 | 2 | Lamellar rofi_c regression list (188 runs: 2 PEs and 4 PEs on 2 nodes) plus `network_atomics`, `array_put_get`, `rdma_put` on 1 and 2 PEs | 193 of 194 rc 0; `network_atomics` on 1 PE rc 101 ("No address found", B3) | 194 of 194 rc 0 |
| 186609 | 4 | the list's 61 4-PE entries as 4 nodes x 1 PE | 61 of 61 rc 0 | 61 of 61 rc 0 |
| 186605 | 2 | perf, 2 nodes x 1 PE, 1 and 4 threads per PE, 5 runs per side (below) | all 100 runs rc 0 | all 100 runs rc 0 |

Fault set (job 186608, 60 s per launch):

| Test (finding) | PEs | base | new |
|----------------|----:|------|-----|
| mp_init_fail (R8, R10) | 2 | INIT-ERROR (-61), later put -1 | the same |
| mp_barrier_cqerr (R2) | 2 | barrier and flush return | the same |
| mp_killed_peer (R3, R4, R12, B2), no deadline | 2 | HANG | HANG (the default is unchanged) |
| mp_killed_peer_deadline (B2), 5000 ms | 2 | HANG (the variable is not known) | PE 0: wait -110, get -110 at 5.0 s, finit -1 |
| mp_killed_peer_deadline4 (B2), 5000 ms | 4 | HANG | PEs 0, 2, 3: -110 at 5.0 s (one survivor's put already -110: its post retried -FI_EAGAIN to the dead peer), finit -1 |
| mp_killed_peer_barrier (B2), 5000 ms | 4 | HANG | PEs 0, 2, 3 abort in `rofi_barrier` with the deadline message, about 5 s after entering it |
| mp_provider_nonexistent (R8, R16), `FI_PROVIDER=nonexistent` | 2 | every PE INIT-ERROR (-61), later put -1 | the same |
| mp_provider_nonexistent4 | 4 | the same | the same |
| mp_sub_alloc_overlap (R7): 4 rounds of {0,1}, {1,2}, world, each with a put to every member and a check | 4 | COMPLETED, 0 errors | the same |
| mp_out_of_window (L2): put and get 8 bytes before the end | 2 | both rejected (-1), the next put and get work | the same |
| mp_sub_alloc_bad (L3) | 2 | rejected | the same |

Perf (job 186605; Lamellar `put_latency`, `am_latency`, `coll_latency`, `am_bw`, `histo` on rofi_c, same Lamellar
source, only rofisys differs; ROFI_WAIT_TIMEOUT_MS unset). Ratio of medians new/base; a difference counts only when
the 5-run ranges are disjoint:

| Metric | 1 thread/PE | 4 threads/PE |
|--------|-------------|--------------|
| barrier | 0.98 (disjoint; 2.59 us base) | 1.01 (overlap; 3.68 us) |
| RDMA put_buffer 8 B: UnsafeArray / AtomicArray / LocalLockArray / GlobalLockArray | 0.98 / 1.00 / 1.00 / 0.99 (overlap) | 1.00 / 0.99 / 0.99 / 1.02 (overlap) |
| AM batch_store and batch_fetch_add, 8 B, 4 array types | 0.99-1.01 (overlap) | 0.98-1.02 (overlap; GlobalLockArray batch_store sz=64 0.99 disjoint) |
| AM latency, P2P and all-to-neighbour, 0-4096 B | 0.99-1.00 (overlap) | 0.99-1.00 (overlap) |
| gather_all / sum_all, 8 B-256 KiB | 1.00-1.02 (overlap) | 0.97-1.01 (overlap) |
| histo hist / sum | 0.98 / 1.01 (overlap) | 1.03 (overlap) / 1.01 (disjoint: 1.150 vs 1.16 s) |

No fine-grained metric is worse. The remaining disjoint differences are in bulk transfers, which are not the target
and swing both ways from run to run (AM 16-64 KiB, `am_bw` 1 KiB-8 MiB mostly faster on new by 4-80%, P2P exec_am
16 KiB 1.15 and all-to-neighbour 128 KiB 1.55 slower at 1 thread). histo `sum` at 4 threads, 1% slower, is the
code-layout effect R19-L describes (no ROFI call in its loop). Small gets and ROFI's own atomics (the path of the B1
atomic-valid cache) are not in these benchmarks; the C `tests/` programs ran once per side, rc 0, and were not timed.

`run-multi.sh` labelled the kill tests HANG in job 186599 even where the survivors returned at 5 s: srun exits 137
when the victim is SIGKILLed, and the script took 137 for a timeout. It now reports HANG only when the launch ran
into the timeout (186608 is the rerun with that fix).

## Further static analysis (Goblint, Infer)

### Goblint

Goblint 2.9.0 ran with its race, deadlock, may-lock and thread-join analyses (`tests/goblint/run-goblint.sh`), in
the verbs / 207 / non-debug configuration, over the five library sources plus a driver and two models:
- **driver.c**: `rofi_init`, then two worker threads (from two create sites, so worker/worker races count) and one
  control thread, then `rofi_finit` after the joins. The workers loop over put, get, iput, iget, flush, wait, the three
  atomics, send/recv, address translation, the queries and collectives. The control thread loops over alloc,
  sub_alloc, release, barrier, collective join and `register_external`.
- **fake_fabric.c and fake_pmi.c**: libfabric and the PMI with nondeterministic results, so the error paths are
  analysed too.
- **FI_THREAD_DOMAIN in the model.** Every call on a domain's objects updates one model variable, so calls that ROFI
  can make concurrently without a common lock show up as races.
- An earlier smoke run with `--enable allfuns` and no driver produced mostly noise.

| Warning class | Pre-fix | Fixed | Verdict |
|---------------|--------:|------:|---------|
| Deadlock: `rofi.lock` acquired while it may already be held | 130 | 0 | **known R1** (116, `get_small`/`get_large` error returns) and **R2** (14, barrier progress error) |
| Race: region descriptor fields read in core.c after `mr_get` dropped `mr_lock`, against the free in `mr_rm` | 12 | 0 | **known L1** |
| Race: the MR exchange writes a new region's `iov[]` without `mr_lock`; `mr_lookup`/`mr_lookup_from_remote` read it under the read lock | 8 | 8 | **new H24** for `mr_lookup_from_remote`, which scans every region. For `mr_lookup` it is FP: it reads only the matching region, whose address the caller cannot have before the allocation returns |
| Race: domain-level libfabric calls without a common lock (`fi_mr_reg` and the MR `fi_close` under `mr_lock` only; the atomic-valid queries under no lock) | 1 | 1 | **known ROFI-B1** (mr.c, core.c `rofi_query_*`; FI_THREAD_DOMAIN asks the caller to serialise them) |
| Race: fields of objects being built before they are published, and error-path frees of unpublished objects (MR descriptors, `iov[]`, collective groups, allgather results) | 28 | 40 | FP: Goblint merges every object from one allocation site, so a fresh object looks like the published ones |
| Race: collective request list and the request free | 8 | 8 | FP: a request is unlinked under `rofi->lock`, then freed by its owner, which the analysis cannot see as ownership transfer |
| Race: `(void)` (memory reached through unknown pointers, user buffers) | 1 | 1 | FP (imprecision) |
| Race: model objects (`fid.ops` of objects the model allocates) | 5 | 5 | FP (model) |
| May-lock: "exiting thread while still holding a mutex" | 5 | 5 | FP: Goblint 2.9.0's may-lock analysis does not release a rwlock on `pthread_rwlock_unlock`; a 10-line program with one rdlock/unlock pair gives the same warning. The lock is `mr_lock` |

Two Goblint behaviours matter for reruns:
- Threads created in a loop are not known to be joined, so every access in `rofi_finit` then races with the workers.
  Create the threads at distinct sites and activate `threadJoins`.
- Goblint keeps its preprocessed files in `./.goblint`, so parallel runs must use separate working directories (the
  script runs in its output directory).

Goblint has no notion of a blocking wait, so the R3 lock-held-across-wait design (ROFI-LOCK1) raises nothing.

**Re-run after B1, B3, H24 and B2** (dev/rofi-open-0.9, same driver, models and configuration). Totals: 63 races and
0 deadlocks on bc809b28 (the "Fixed" column above), 70 and 0 after.

| Warning class | bc809b28 | After | Why |
|---------------|---------:|------:|-----|
| Race: domain-level libfabric calls without a common lock (the model's `m_domain_calls`) | 1 | 0 | **B1 fixed**: registration, close and the queries run under `rofi->lock` |
| Race: model objects (`fid.ops`) | 5 | 0 | same: every call on them now runs under `rofi->lock` |
| Race: the MR exchange's `iov[]` copy without `mr_lock` (H24) | 8 | 0 | **H24 fixed**: no race names either copy. The same `iov` locations are still listed, through the free and alloc-site classes below, and through the exchange's own `sub_alloc_buf` (a different array of the same type, which Goblint merges by type) |
| Race: a region freed after it was unlinked from `mr_tab` | part of the 40 | +13 | FP, new because B1 moved the close and the free out of `mr_lock`: the region is unreachable once unlinked (lookups copy what they need under `mr_lock`, L1), the same ownership transfer as the collective request free |
| Race: `posted_ns` of a collective request | - | +2 | FP: B2's new field, written before the request is published under `rofi->lock` (alloc-site class) |
| Race: `(struct rofi_coll_req).next` | 2 | 0 | request-list FP class; these two entries went away with B2's edits to the collective post and progress, which changed no locking there |
| everything else (alloc-site, request list, `(void)`) | | | unchanged classes, all FP as above |

The NULL-dereference errors Goblint prints are in the bc809b28 run too, and are FP: three in libfabric inline wrappers
(`fi_cm.h`, `fi_collective.h`), where the model leaves ops tables NULL that a real provider fills, and one in the
dissemination barrier (`*barrier_id` when `seq_recvd` is NULL), a combination no caller passes: the R7 exchange barrier
passes the sequence arrays (checked non-NULL first) and a NULL id, the global barrier an id and no arrays.

### Infer

Infer 1.3.0 (`rofi-sys/tools/infer-check.sh`): `infer capture` per file, then `infer analyze --pulse --racerd
--starvation`, in all 8 configurations, on both trees, with and without the Goblint driver and models
(`WITH_DRIVER=1`).

| Issue | Pre-fix (per configuration) | Fixed | Verdict |
|-------|------------------------|-------|---------|
| Null dereference, core.c `rofi_parse_names_internal` | 3 | 0 | known H9 |
| Null dereference, transport.c `exchange_mr_info` (`pes[i] = i`) | 1 | 0 | **new H25**, fixed |
| Uninitialised `pes` into `get_user_coll_group` | 2 | 0 | known L3 (the NULL `pes` path; FP12) |
| Memory leak, `rofi_init_internal` (`hints`, names) | 1-2 (without the driver) | 0 | known H17/H9 |
| Dead store | 7-19 | 2 in non-debug builds | pre-fix: the discarded results in the wait loops, the barrier and the CXI message barrier, which are known R2, R3 and R13 (clang `deadcode.DeadStores` found the same stores). Both trees: `buflen = 256`, which only `DEBUG_MSG` reads. That one is not classed (unused variables), the same as gcc's unused-`buflen` warning |
| RacerD, starvation | 0 | 0 | no report on this C code with or without the driver, not even for R1/R2. In this code base they add nothing to Goblint and `-Wthread-safety` |

With the driver, the first runs reported NULL dereferences of `hints->domain_attr` and similar fields. The cause was the
model: its `fi_dupinfo` could return a half-allocated `fi_info`, which libfabric never does. The model now returns all
of it or NULL, and those reports are gone.

## Wait deadline (ROFI-B2)

**Why.** R3 made every wait end when libfabric *reports* a failure (error counter, CQ error entry). An operation that
never completes is not covered: on verbs a get or fetch-atomic in flight to a dead peer neither completes nor fails,
so the survivors waited for good (3 of 4 kill tests in the concurrency review, every `mp_killed_peer` run on the
cluster). The decision for 0.9.x is an opt-in deadline, documented well, with the default behaviour unchanged.

**Switch.** `ROFI_WAIT_TIMEOUT_MS=<ms>`, read once by `rofi_init` (`rofi_transport_parse_wait_timeout`). Unset, empty
or 0: no deadline, and the waits read no clock, so they behave exactly as before. Not a number: a warning, and no
deadline. The README section "Peer failure and the wait deadline" is the user-facing description.

**"No progress", per wait.** A wait times out only when its progress count stays put for the whole interval; the
deadline restarts whenever the count moves (`rofi_transport_deadline_expired`, one `rofi_deadline_t` per wait):

| Wait | Progress count | Notes |
|------|----------------|-------|
| `rofi_transport_cntr_wait_locked` (R18; `rofi_wait`, sync put/get, send/recv, the manual MR exchange's gets) | successes + errors on that counter | `rofi->lock` is held for the whole wait (ROFI-LOCK1), so nothing is posted meanwhile: a count that stays put means the remaining operations are not completing at all. A slow but live peer whose operations keep completing is never cut off |
| `wait_on_context_comp` (collective MR exchange), `wait_on_event` and the user-group join loop | CQ entries / EQ events read | any entry counts, even one for another operation |
| `-FI_EAGAIN` retry loops of every post (`check_rma_err`), the collective post | none: the post going through ends the wait | a provider queue full of operations to a dead peer never gives room back |
| dissemination barrier (global barrier, R7 MR-exchange barrier) | none: the partner's token arrives or not | counts from the start of the wait for each partner: a partner that arrives later than the deadline (skew) is taken for failed |
| `rofi_collective_progress` | none: polled by the caller | counts from the post (`posted_ns`) |
| CXI message barrier (init) | completions counted | compile-only |

**After a timeout.** `rofi_transport_timed_out` sets the sticky `wait_failed` flag and the wait returns
`-FI_ETIMEDOUT` (-110). The first timeout on a PE prints the explanation. From then on:
- every entry point that communicates returns -110 at once (`ROFI_REQUIRE_LIVE` in api.c): put/get and their
  blocking forms, the atomics, send/recv, alloc/sub_alloc/register_external, collective post/join, `rofi_wait` and
  `rofi_flush`; a wait already queued on `rofi->lock` returns -110 as soon as it gets it;
- `rofi_barrier` (void in `rofi.h`) prints a message and calls `abort()`, after a timeout inside it or on entry when
  ROFI has already failed. Returning would let the caller read data that its partners never wrote, and a
  `rofi.h` change to return the error is out of scope for 0.9.x (it would be the clean API: an `int` barrier);
- blocking put/get return -110 instead of R9's -1 when the failure is the deadline (other failures still -1), so a
  caller can tell a failed PE from a failed operation; none of these is -FI_EAGAIN;
- `rofi_finit` skips its two PMI barriers (the peers may be dead), releases this PE's resources (closing the endpoint
  ends the lost operations), and returns -1; `rofi_finit`'s result used to be always 0;
- local calls (sizes, address translation, the queries, `rofi_release`) still work.

What is safe after a timeout: only teardown. The operations the wait was for are still outstanding; a get that
completes late still writes into its destination, so its buffer must not be reused, and data that other PEs were to
write may be missing. The PE should treat the job as failed and exit or call `rofi_finit`.

**R19 skip.** A timed-out counter wait returns before it records `done`, so the idle-counter skip can never pass over
the lost operations (pending stays above done). `rofi_wait` checks the failed flag before the skip, so a failed PE never
reports a clean wait; only an internal wait racing the first timeout on another thread can still skip, and then only
over operations that did complete.

**Lamellar (`rofi_c`).** `RofiCAlloc::wait` already panicked on a failed `rofi_wait`. `RofiC::wait_all` and
`thread_wait` ignored the result, so a wait error (R3's -5 as well as -110) let the PE go on reading data that might
not have arrived; they now panic the same way. `progress_all` panics on -110 from `rofi_flush`, so Lamellar's own
polling loops (which wait on memory and only flush) end once ROFI has failed; other flush errors stay ignored, as
before (they are CQ error entries that the waits report). With `LAMELLAR_PANIC_ABORT` (default on) the PE then exits
with 101.

**Validation.** Login node (one PE, the fault shim's `lose` and `late` actions): see the B2 rows of "Fault injection,
one PE". Slurm (job 186608, "Multi-PE results"): with 5000 ms, every survivor of a SIGKILLed peer returns -110 at
5.0 s, on 2 PEs and on 4 PEs over 4 nodes, and the survivors of a barrier abort about 5 s after entering it; unset,
the survivor hangs as before. The Lamellar regression (194 runs) and the `tests/` suite pass with the variable unset.

**Choosing the value.** Above the longest single transfer and the longest expected skew between PEs at a barrier or
collective: tens of seconds. The tests use 2000 ms (one PE) and 5000 ms (multi-PE).

## Known open issues

From the concurrency review on dev/rofi-lock-exp:

| ID | Issue | Seen by these checks |
|----|-------|----------------------|
| ROFI-LOCK1 | `rofi->lock` is held across counter waits (R3), so one waiting thread blocks every other thread's ROFI call on the PE (since B1 that includes region registration). Decided: the lock stays held in 0.9.x; revisit in 0.10, together with the libfabric backend consolidation. | Annotated as it is; no tool flags it |

ROFI-B1, B2, B3 and H24, listed here before, are fixed on dev/rofi-open-0.9 (findings and changes tables). What B2
leaves open: the deadline is off by default, and `rofi_barrier` can only abort on it, because it returns `void`.
An `int`-returning barrier (and a way to ask whether ROFI has failed) would be the clean API; that is a `rofi.h`
change, so it is a suggestion for 0.10, not done here.

## Tests still to run (multi-node, Slurm)

The `tests/` suite at 2 and 4 PEs, the multi-PE fault set (including the kill, `FI_PROVIDER=nonexistent`, R7
overlapping sub-team and L2 put/get past the end tests), multi-PE ASan and TSan, and the Lamellar rofi_c regression
list ran on dev/rofi-open-0.9 ("Multi-PE results"). Still to run:
- CXI, by collaborators: AtomicArray (R5), `register_external` regions (R6), overlapping sub-team allocations (R7),
  init at scale (R13, H15), and the CXI message barrier's deadline (B2, compile-only here).
- The Lamellar rofi_c examples with the ASan `librofi.so.0` swapped in (needs a `rofi-shared` build); not rerun after
  B1-B2. ROFI's own multi-PE ASan run covers the C code.

## Behaviour visible to the Rust bindings

No C function used by the bindings changed its signature, and no type in `rofi.h` changed. Return values change only
where the old behaviour was a hang, an abort or silent corruption:
- `rofi_wait` returns `-FI_EIO` (-5) after operations completed in error, where it used to hang. `RofiCAlloc::wait` and
  the atomic wait paths call `expect`, so they now panic in that case.
- Put, get, the atomics and the other entry points return -1 when ROFI is not active (during or after `rofi_finit`, or
  after a failed init), where they used to abort with SIGABRT. The Rust put/get wrappers return an `RdmaError`.
- `rofi_flush` now returns a real value (0 or a negative error). The Rust side ignores it.
- `rofi_barrier` no longer ends early on another operation's CQ error, and prints a real failure (R17). It still
  returns nothing.
- `rofi_wait` (and the sync put/get waits) poll instead of sleeping in `fi_cntr_wait` on every provider but CXI (R18),
  and return at once when nothing is outstanding on a counter (R19): the covered operations are those whose issue
  happens-before the call; use `rofi_flush` for progress without a wait. Signatures and return values are unchanged.
- An out-of-window or out-of-range-PE put/get/atomic returns -1 locally, where it used to go out to the NIC. The Rust
  wrappers return an `RdmaError`, or panic through `expect` for the atomics.
- `rofi_init` with an unusable provider returns an error where it used to segfault.
- `rofi_alloc` returns an error when the exchange cannot allocate its PE list, where it used to crash (H25).
- RMA to self on 1 PE works (B3), where put/get/atomics used to fail with "No address found".
- With `ROFI_WAIT_TIMEOUT_MS` set, a wait that makes no progress for that long returns `-FI_ETIMEDOUT` (-110), and
  every later communicating call returns -110 at once; `rofi_barrier` aborts; `rofi_finit` returns -1 (it returned 0
  always). Unset (the default), nothing changes. The rofi_c backend panics on a failed wait (`wait_all`,
  `thread_wait`: they ignored the result) and on -110 from `rofi_flush` (B2).
- None of the new error returns is `-FI_EAGAIN` (-11), the value that the Rust wrappers retry on, so none of them can
  turn into a retry loop.

## Field observations

- **R19-L: the 7% array.sum() slowdown measured with R19 is code layout, not the skip.** The R19 code adds 16 bytes
  of unwind data (`.eh_frame`), which precedes `.text`, so every Lamellar function in the R18+R19 binary sits 16 bytes
  later than in the R18 one. histo's `sum` is one task per PE looping over 50 M `AtomicArray<usize>` elements, with five
  out-of-line calls per element (`CommAllocInner::addr_full`, `UnsafeArrayInner::local_as_mut_ptr`,
  `start_index_for_pe`, ...); no ROFI call runs in that loop. A user-space profile of PE 0 shows the same mix of
  functions in both builds, and the loop alone runs 1.09 s vs 1.17 s. Diagnostic builds (not committed) made the skip
  switchable at run time, and some moved the code with 16-64 bytes of padding: in all 7 binaries the time follows where
  the hot functions fall, not the skip. With them at 16 mod 64 (the R18+R19 build and 3 diagnostic ones) the median sum
  is 1.17-1.18 s with the skip on or off; at 0 mod 64 (the R18 build) 1.09 s; at 48 mod 64 (2 diagnostic ones)
  1.06-1.07 s, on or off. Nothing points to a progress dependence (A3): the command queue's receive loop calls
  `rofi_flush` on every pass, and Lamellar's barrier loops call it too. The underlying sensitivity is Lamellar's
  per-element native-atomic reduction (about 20 ns per element), which a slice-based loop would remove; that is a
  Lamellar change, not a ROFI one.
- **rc 134 on the rofi_c 4x1 `w-at-root` stress run is not a ROFI abort.** All four PEs panic as the test expects and exit
  with 101. The last line of the log is a glibc assertion in `__pthread_tpp_change_priority` inside the launcher
  (`prterun`), which raises the SIGABRT. That glibc assertion usually means a mutex in the launcher was unlocked by a
  non-owner, or was corrupted or destroyed. It belongs to PRRTE. ROFI's own abort paths, which are now gone (R10 asserts,
  R13 `abort()`), would have printed a ROFI line, and no such line appears.
- **InfiniBand `resp_cqe_error` / `resp_cqe_flush_error` grow by 64-128 per rofi_c run.** Responder CQE errors and flushes
  come from receive WQEs. ROFI posts none itself; on verbs they belong to rxm, which pre-posts
  `RXM_MSG_RXTX_SIZE = 128` receives per connection. A queue pair moved to the error state with that queue partly or fully
  posted gives exactly 64-128 flushed CQEs. So the count fits a connection being disconnected at teardown. These are the
  ROFI-specific teardown differences:
  - `rofi_finit` deregisters every region before closing the collective groups and the endpoint;
  - it closes the collective groups just before the endpoint, while peers may still have collective traffic in flight;
  - before R3/R9, a PE could enter teardown believing failed operations had completed.

  The much larger counts after panics fit survivors spinning in progress loops against dead peers (R2, R3, R4).

  **Proposed test:** rerun the rofi_c baseline with `FI_OFI_RXM_MSG_RX_SIZE=32`. If the per-run delta drops to about 32
  per connection, the counts are the rxm receive-queue flush. As a second step, swap the `mr_free`/`fini` order in a
  scratch build and see whether the counts disappear.
