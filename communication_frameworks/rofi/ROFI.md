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
- Dynamic tools (ASan, TSan, valgrind). They need multi-node runs.

## Findings

Classes:
- **real**: a bug with a concrete failure scenario.
- **likely**: a bug whose trigger depends on how the caller behaves.
- **hygiene**: no failure today, but it is undefined behaviour, a latent bug, or noise that hides real warnings.
- **FP**: a false positive, kept here so that it is not reported again.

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
from re-running the analysis are separate commits.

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
| R3 | transport.c: new `rofi_transport_cntr_wait_locked`. It takes the target from the pending count at entry and loops until successes plus errors reach it, waiting at most 10 ms per `fi_cntr_wait` and progressing between waits. It returns `-FI_EIO` when the counter's error count has grown since the last wait on it reported errors (new per-counter `*_err_seen` fields). Send and recv count an op as pending only after a successful post, and return the wait result. `rofi_transport_locked_ctx_check_err` is removed. | Slurm (out-of-window put, killed peer). | **The lock is still held for the whole wait**, as before. Dropping it between bounded waits changes ROFI's concurrency model, so it is left to the maintainers. Waits no longer hang on a failed op, but other threads still block behind a waiter. |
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
| L1 | mr.h/mr.c: new `rofi_mr_info` and `mr_lookup`/`mr_lookup_from_remote`, which copy start, size, descriptor, key and the peer's iov under the read lock. core.c: put, get, atomics, address translation and local descriptors use them. | Slurm (release while RMA is in flight). | The copied key can be stale if a region is released during an op. That gives a remote access error, not a use-after-free. |
| L2 | core.c: new `rofi_check_window` (start and end inside the region) for put, get and the atomics. mr.c: the lookups and `mr_get_from_remote` check `pe < nodes`; the no-op statement is now `el = NULL`. | Slurm (out-of-window put). | Out-of-window ops now fail locally with -1. |
| L3 | transport.c: new `rofi_transport_check_pes` (range check); NULL `pes` becomes the explicit all-PEs set; the exchange fails if this PE is not in the set; `get_user_coll_group` checks `pes`. | Tool re-run. | None known. |
| L4 | transport.c: heap join context in both join paths. On the error return after the join was posted, it is deliberately leaked (with `av_set`/`mc`), because the join may still complete. | Compile. | A small leak on that error path only. |
| L5 | transport.c: `wait_on_context_comp` clears `buf` every read, returns its own error, and completes other collectives' entries. | Slurm. | None known. |
| L6 | transport.c: `rofi_transport_barrier` takes the new `barrier_lock`; the stride is `uint64_t` arithmetic. | Slurm. | None known. |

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

## Tests still to run (multi-node, Slurm)

These need several PEs, so none was run for this change:
- `tests/`: `rofi_put`, `rofi_get`, `rofi_barrier`, `rofi_add_u32`, `rofi_sub_alloc`, `rofi_multi_mr`, `rofi_pp`,
  `rofi_sharray`, `rofi_put_bw`, `rofi_get_bw`, `rofi_randperf` (put and get modes), `rofi_index_gather`,
  `rofi_index_gather_buffered`, on 2 and 4 PEs, with verbs (R1-R4, R9, R12, R15, L1-L3, L5, L6, H2).
- Lamellar examples on the rofi_c backend: array RDMA put/get, AtomicArray and team (sub-allocation) examples, and the
  rofi_c stress set (`w-at-root`), on verbs (R3, R9, R10, R11, L1, L2).
- Error injection:
  - a put/get past the end of a region, which must now return -1 locally (L2);
  - killing a peer mid-run, after which waits must return `-FI_EIO` and not hang (R3, R4, R12);
  - `FI_PROVIDER=nonexistent` on several PEs (R8, R16);
  - overlapping sub-team allocations, for example {0,1}, then {1,2}, then the world (R7).
- CXI, by collaborators: AtomicArray (R5), `register_external` regions (R6), overlapping sub-team allocations (R7), and
  init at scale (R13, H15).

## Behaviour visible to the Rust bindings

No C function used by the bindings changed its signature, and no type in `rofi.h` changed. Return values change only
where the old behaviour was a hang, an abort or silent corruption:
- `rofi_wait` returns `-FI_EIO` (-5) after operations completed in error, where it used to hang. `RofiCAlloc::wait` and
  the atomic wait paths call `expect`, so they now panic in that case.
- Put, get, the atomics and the other entry points return -1 when ROFI is not active (during or after `rofi_finit`, or
  after a failed init), where they used to abort with SIGABRT. The Rust put/get wrappers return an `RdmaError`.
- `rofi_flush` now returns a real value (0 or a negative error). The Rust side ignores it.
- An out-of-window or out-of-range-PE put/get/atomic returns -1 locally, where it used to go out to the NIC. The Rust
  wrappers return an `RdmaError`, or panic through `expect` for the atomics.
- `rofi_init` with an unusable provider returns an error where it used to segfault.
- None of the new error returns is `-FI_EAGAIN` (-11), the value that the Rust wrappers retry on, so none of them can
  turn into a retry loop.

## Field observations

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
