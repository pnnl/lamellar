#ifndef ROFI_INTERNAL_H
#define ROFI_INTERNAL_H

#include <pthread.h>
#include <stdatomic.h>

#include <rdma/fabric.h>
#include <rdma/fi_cm.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_endpoint.h>

#include <uthash.h>

#ifdef __OFI_PROV_CXI__
    #include <stdbool.h>
    #include <rdma/fi_cxi_ext.h>
#endif

#ifndef ROFI_FI_VERSION
#define ROFI_FI_VERSION FI_VERSION(1, 15)
#endif

typedef struct rofi_transport_t rofi_transport_t;

/* Clang thread-safety analysis (-Wthread-safety). The macros expand to nothing on other compilers, so gcc builds are
 * unchanged. rofi-sys/tools/thread-safety-check.sh builds every configuration with them.
 *
 * Limits of the analysis in C: clang cannot resolve a GUARDED_BY on a struct member that names a sibling member
 * (`lock` is not in scope in C, and clang 19+'s late parsing resolves it to a free name, not to `rofi->lock`), nor
 * ACQUIRED_BEFORE between members. So the data that `lock` protects is covered through the functions that touch it
 * (ROFI_REQUIRES), and the lock order is left to Goblint (tests/goblint/). What the analysis does check: every acquire
 * has a matching release on every path (the R1/R2 class), a function that needs a lock is only called with it held,
 * and a function that takes a lock is not called with that lock already held (self-deadlock). */
#if defined(__clang__)
#define ROFI_TSA_ATTR(x) __attribute__((x))
#else
#define ROFI_TSA_ATTR(x)
#endif
#define ROFI_CAPABILITY(x) ROFI_TSA_ATTR(capability(x))
#define ROFI_REQUIRES(...) ROFI_TSA_ATTR(requires_capability(__VA_ARGS__))
#define ROFI_EXCLUDES(...) ROFI_TSA_ATTR(locks_excluded(__VA_ARGS__))
#define ROFI_ACQUIRE(...) ROFI_TSA_ATTR(acquire_capability(__VA_ARGS__))
#define ROFI_ACQUIRE_SHARED(...) ROFI_TSA_ATTR(acquire_shared_capability(__VA_ARGS__))
#define ROFI_RELEASE(...) ROFI_TSA_ATTR(release_capability(__VA_ARGS__))
#define ROFI_RELEASE_GENERIC(...) ROFI_TSA_ATTR(release_generic_capability(__VA_ARGS__))
#define ROFI_TRY_ACQUIRE(...) ROFI_TSA_ATTR(try_acquire_capability(__VA_ARGS__))
#define ROFI_ASSERT_CAPABILITY(x) ROFI_TSA_ATTR(assert_capability(x))
#define ROFI_NO_TSA ROFI_TSA_ATTR(no_thread_safety_analysis)

/* The same types as pthread's, so pthread_*_init/destroy take them unchanged; the attribute makes them capabilities. */
typedef pthread_mutex_t rofi_mutex_t ROFI_CAPABILITY("mutex");
typedef pthread_rwlock_t rofi_rwlock_t ROFI_CAPABILITY("rwlock");

/* ROFI-H3: the pthread results stay unchecked, as before (default mutexes fail only on misuse). */
static inline void rofi_mutex_lock(rofi_mutex_t *m) ROFI_ACQUIRE(*m) ROFI_NO_TSA { (void)pthread_mutex_lock(m); }
static inline void rofi_mutex_unlock(rofi_mutex_t *m) ROFI_RELEASE(*m) ROFI_NO_TSA { (void)pthread_mutex_unlock(m); }
/* 0 when the lock was taken, as pthread_mutex_trylock */
static inline int rofi_mutex_trylock(rofi_mutex_t *m) ROFI_TRY_ACQUIRE(0, *m) ROFI_NO_TSA { return pthread_mutex_trylock(m); }
static inline void rofi_rwlock_rdlock(rofi_rwlock_t *l) ROFI_ACQUIRE_SHARED(*l) ROFI_NO_TSA { (void)pthread_rwlock_rdlock(l); }
static inline void rofi_rwlock_wrlock(rofi_rwlock_t *l) ROFI_ACQUIRE(*l) ROFI_NO_TSA { (void)pthread_rwlock_wrlock(l); }
static inline void rofi_rwlock_unlock(rofi_rwlock_t *l) ROFI_RELEASE_GENERIC(*l) ROFI_NO_TSA { (void)pthread_rwlock_unlock(l); }

#include "context.h"
#include "mr.h"
#include "rt.h"
#include "rofi.h"

#define ROFI_STATUS_NONE 0
#define ROFI_STATUS_START 1
#define ROFI_STATUS_ACTIVE 2
#define ROFI_STATUS_TERM 3
#define ROFI_STATUS_END 4
#define ROFI_STATUS_ERR 5

#define ROFI_SERVER 1
#define ROFI_CLIENT 2

// Room for join completions read by a waiter other than their own. Joins in flight are at most two (the memory-region
// exchange, which holds the transport lock, and one application join, serialized by coll_join_lock).
#define ROFI_JOIN_DONE_SLOTS 8

#define MAX_HOSTNAME_LEN 256
#define KILO 1024UL
#define MEGA 1024UL * KILO
#define GIGA 1024UL * MEGA

#define ROFI_HEAP_NOTALLOCATED 0
#define ROFI_HEAP_ALLOCATED 1
#define ROFI_HEAP_REGISTERED 2
#define ROFI_HEAP_INVALID 3

#define ROFI_ASYNC 0x1
#define ROFI_SYNC 0x2

typedef struct {
    _Atomic unsigned long status; // ROFI-R10: read by every entry point while rofi_init/rofi_finit may change it
    unsigned int nodes;
    unsigned int nid;
    int addrlen;
    unsigned long PageSize;
    uint64_t max_message_size;
    uint64_t inject_size;
} rofi_desc_t;

typedef struct rofi_prov_names_t {
    char **names;
    int num;
} rofi_names_t;

// A collective group (address-vector set + multicast group) joined over `pes`, kept until the transport is torn down.
// libfabric's coll provider hands out group ids from a fixed 256-entry per-endpoint mask on fi_join_collective and
// never returns them on fi_close, so joining (and closing) a group for every MR exchange exhausts the ids after ~254
// allocations; later joins then share id 256 and mark it one byte past the end of the 32-byte mask.
//
// `purpose` keeps the groups of unrelated users apart: libfabric matches the collectives of a group by the order they are
// issued, so the memory-region exchange (purpose 0, issued under the transport lock) must not share a group with the
// collectives the application issues (purpose 1), or the two orders would interleave differently on different PEs.
#define ROFI_COLL_GROUP_MR_EXCHANGE 0
#define ROFI_COLL_GROUP_USER 1
struct rofi_coll_group {
    struct rofi_coll_group *next;
    int purpose;
    uint64_t num_pes;
    uint64_t *pes;
    struct fid_av_set *av_set;
    struct fid_mc *mc;
};

// An in-flight collective issued through rofi_collective_post. The libfabric completion for it carries a pointer to this
// as its context; `done` is set (under the transport lock) when that completion is read from the completion queue.
struct rofi_coll_req {
    struct rofi_coll_req *next;
    _Atomic int done;
    int err;
    // broadcast only, see rofi_transport_collective_post: the padded copy libfabric works on, and what to copy back to the caller
    void *bounce;
    void *user_dst;
    size_t user_bytes;
    uint64_t posted_ns; // ROFI-B2: CLOCK_MONOTONIC time of the post when a wait deadline is set, else 0
};

struct rofi_transport_t {
    struct fi_info *info;
    struct fid_fabric *fabric;
    struct fid_domain *domain;
    struct fid_av *av;
    struct fid_ep *ep;
    struct fid_eq *eq;
    struct fid_cntr *put_cntr;
    struct fid_cntr *get_cntr;
    struct fid_cntr *send_cntr;
    struct fid_cntr *recv_cntr;
    struct fid_cq *cq;
    fi_addr_t *remote_addrs;
    _Atomic uint64_t pending_put_cntr;
    _Atomic uint64_t pending_get_cntr;
    _Atomic uint64_t pending_send_cntr;
    _Atomic uint64_t pending_recv_cntr;
    /* ROFI-R3: per counter, the error count already reported by a wait (replaces the single error_cnt shared by all counters) */
    uint64_t put_err_seen;
    uint64_t get_err_seen;
    uint64_t send_err_seen;
    uint64_t recv_err_seen;
    /* ROFI-R19: per counter, the highest pending count that a finished wait saw complete (written under rofi->lock with
     * release, read without it with acquire by rofi_transport_wait_on_cntr to skip a wait with nothing outstanding) */
    _Atomic uint64_t put_done;
    _Atomic uint64_t get_done;
    _Atomic uint64_t send_done;
    _Atomic uint64_t recv_done;
    /* ROFI-B2: the wait deadline (ROFI_WAIT_TIMEOUT_MS, read once by rofi_init; 0, the default, means wait forever) and
     * the sticky failure it leads to. Once a wait has made no progress for that long, wait_failed is set for good and
     * every later ROFI call on the PE that communicates returns -FI_ETIMEDOUT (rofi_barrier, which cannot return an
     * error, aborts the process). See ROFI.md, "Wait deadline". */
    uint64_t wait_timeout_ns;
    _Atomic int wait_failed;
    rofi_desc_t desc;
    rofi_mr_desc *mr;
    uint64_t global_barrier_id;
    uint64_t sub_alloc_barrier_id;
    uint64_t *global_barrier_buf;
    uint64_t *sub_alloc_barrier_buf;
    struct fi_rma_iov *sub_alloc_buf;
    rofi_mutex_t lock;
    /* ROFI-R7: per peer, the barrier tokens this PE has sent to it and consumed from it in the MR-exchange barrier
     * (rofi_transport_sub_exchange_mr_info_manual); nodes entries each, protected by sub_alloc_lock */
    uint64_t *sub_alloc_seq_sent;
    uint64_t *sub_alloc_seq_recvd;
    rofi_mutex_t barrier_lock; // ROFI-L6: serializes rofi_transport_barrier (global_barrier_id is not otherwise protected)
    rofi_mutex_t sub_alloc_lock; // serializes rofi_transport_sub_exchange_mr_info_manual against the shared sub_alloc_buf/sub_alloc_barrier_* scratch fields above
    rofi_rwlock_t mr_lock;
    uint64_t fi_collective;
    struct rofi_coll_group *coll_groups; // protected by `lock`
    struct rofi_coll_req *coll_pending;  // protected by `lock`
    rofi_mutex_t coll_join_lock;      // serializes the joins of application collective groups (see rofi_transport_get_user_coll_group)
    // contexts of FI_JOIN_COMPLETE events that a waiter read off the shared event queue but that belong to another join
    // (see rofi_transport_park_join); protected by `lock`
    void *join_done[ROFI_JOIN_DONE_SLOTS];
};

/* ROFI-B2: 1 once a wait has timed out (see wait_failed); read without the lock on every gated call */
static inline int rofi_transport_has_failed(rofi_transport_t *r) {
    return atomic_load_explicit(&r->wait_failed, memory_order_relaxed) != 0;
}

/* ROFI-H4: transport.c and mr.c take the transport as a parameter named `rofi`, which shadowed this global;
 * they define ROFI_TRANSPORT_NO_GLOBAL so the global is not visible there. */
#ifndef ROFI_TRANSPORT_NO_GLOBAL
extern rofi_transport_t rofi;
#endif

/* ROFI-B1: mr.c takes rofi->lock around its libfabric calls (registration, deregistration) and never while holding mr_lock,
 * so these must be called with neither held. Redeclared here, where the struct is complete, to carry the annotations. */
rofi_mr_desc *mr_add(rofi_transport_t *rofi, size_t, unsigned long) ROFI_EXCLUDES(rofi->lock, rofi->mr_lock);
rofi_mr_desc *mr_add_external(rofi_transport_t *rofi, void *, size_t, unsigned long) ROFI_EXCLUDES(rofi->lock, rofi->mr_lock);
int mr_free(rofi_transport_t *rofi) ROFI_EXCLUDES(rofi->lock, rofi->mr_lock);
int mr_rm(rofi_transport_t *rofi, void *) ROFI_EXCLUDES(rofi->lock, rofi->mr_lock);

int rofi_init_internal(char *, char *);
int rofi_finit_internal(void);
unsigned int rofi_get_size_internal(void);
unsigned int rofi_get_id_internal(void);
int rofi_flush_internal(void);
int rofi_barrier_internal(void); // ROFI-R17: returns the barrier's result
int rofi_put_internal(void *, void *, size_t, unsigned int, unsigned long);
int rofi_get_internal(void *, void *, size_t, unsigned int, unsigned long);
int rofi_send_internal(unsigned int, void *, size_t, unsigned long);
int rofi_recv_internal(void *, size_t, unsigned long);
void *rofi_alloc_internal(size_t, unsigned long);
void *rofi_sub_alloc_internal(size_t, unsigned long, uint64_t *, uint64_t);
int rofi_register_external_internal(void *, size_t, unsigned long);
int rofi_release_internal(void *);
int rofi_sub_release_internal(void *, uint64_t *, uint64_t);
int rofi_wait_internal(void);
void *rofi_get_remote_addr_internal(void *, unsigned int);
void *rofi_get_local_addr_from_remote_addr_internal(void *, unsigned int);
int rofi_has_atomics_internal(void);
int rofi_query_atomic_internal(rofi_datatype_t, rofi_atomic_op_t);
int rofi_query_collective_internal(rofi_collective_op_t, rofi_datatype_t, rofi_atomic_op_t);
int rofi_collective_post_internal(rofi_collective_op_t, const uint64_t *, uint64_t, uint64_t, const void *, void *, size_t, rofi_datatype_t, rofi_atomic_op_t, void **);
int rofi_collective_progress_internal(void *);
int rofi_collective_join_internal(const uint64_t *, uint64_t);
int rofi_query_fetch_atomic_internal(rofi_datatype_t, rofi_atomic_op_t);
int rofi_query_compare_atomic_internal(rofi_datatype_t, rofi_atomic_op_t);
ssize_t rofi_atomic_op_internal(void *, const void *, size_t, rofi_datatype_t, rofi_atomic_op_t, unsigned int);
ssize_t rofi_atomic_fetch_internal(void *, const void *, void *, size_t, rofi_datatype_t, rofi_atomic_op_t, unsigned int);
ssize_t rofi_compare_atomic_internal(void *, const void *, const void *, void *, size_t, rofi_datatype_t, rofi_atomic_op_t, unsigned int);

// message-based barrier used once by CXI at end of rofi_init_internal
// Note currently not exposed in the rofi API (i.e., in rofi.h or api.c)
#ifdef __OFI_PROV_CXI__
void rofi_barrier_p2p_internal(void);
#endif


#endif
