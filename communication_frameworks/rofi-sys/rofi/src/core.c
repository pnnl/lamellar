#include <assert.h>
#include <inttypes.h>
#include <math.h>
#include <rdma/fi_rma.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <rdma/fi_atomic.h>

#include <rofi.h>
#include <rofi_atomic.h>
#include <rofi_debug.h>
#include <rofi_internal.h>
#include <transport.h>

rofi_transport_t rofi = {0};

static int rofi_to_fi_datatype(rofi_datatype_t datatype, enum fi_datatype *fi_datatype) {
    switch (datatype) {
        case ROFI_DATATYPE_INT8:
            *fi_datatype = FI_INT8;
            return 0;
        case ROFI_DATATYPE_UINT8:
            *fi_datatype = FI_UINT8;
            return 0;
        case ROFI_DATATYPE_INT16:
            *fi_datatype = FI_INT16;
            return 0;
        case ROFI_DATATYPE_UINT16:
            *fi_datatype = FI_UINT16;
            return 0;
        case ROFI_DATATYPE_INT32:
            *fi_datatype = FI_INT32;
            return 0;
        case ROFI_DATATYPE_UINT32:
            *fi_datatype = FI_UINT32;
            return 0;
        case ROFI_DATATYPE_INT64:
            *fi_datatype = FI_INT64;
            return 0;
        case ROFI_DATATYPE_UINT64:
            *fi_datatype = FI_UINT64;
            return 0;
        case ROFI_DATATYPE_FLOAT:
            *fi_datatype = FI_FLOAT;
            return 0;
        case ROFI_DATATYPE_DOUBLE:
            *fi_datatype = FI_DOUBLE;
            return 0;
        case ROFI_DATATYPE_FLOAT_COMPLEX:
            *fi_datatype = FI_FLOAT_COMPLEX;
            return 0;
        case ROFI_DATATYPE_DOUBLE_COMPLEX:
            *fi_datatype = FI_DOUBLE_COMPLEX;
            return 0;
        default:
            return -1;
    }
}

static int rofi_to_fi_atomic_op(rofi_atomic_op_t op, enum fi_op *fi_op) {
    switch (op) {
        case ROFI_ATOMIC_OP_MIN:
            *fi_op = FI_MIN;
            return 0;
        case ROFI_ATOMIC_OP_MAX:
            *fi_op = FI_MAX;
            return 0;
        case ROFI_ATOMIC_OP_SUM:
            *fi_op = FI_SUM;
            return 0;
        case ROFI_ATOMIC_OP_PROD:
            *fi_op = FI_PROD;
            return 0;
        case ROFI_ATOMIC_OP_LOR:
            *fi_op = FI_LOR;
            return 0;
        case ROFI_ATOMIC_OP_LAND:
            *fi_op = FI_LAND;
            return 0;
        case ROFI_ATOMIC_OP_BOR:
            *fi_op = FI_BOR;
            return 0;
        case ROFI_ATOMIC_OP_BAND:
            *fi_op = FI_BAND;
            return 0;
        case ROFI_ATOMIC_OP_LXOR:
            *fi_op = FI_LXOR;
            return 0;
        case ROFI_ATOMIC_OP_BXOR:
            *fi_op = FI_BXOR;
            return 0;
        case ROFI_ATOMIC_OP_READ:
            *fi_op = FI_ATOMIC_READ;
            return 0;
        case ROFI_ATOMIC_OP_CSWAP:
            *fi_op = FI_CSWAP;
            return 0;
        case ROFI_ATOMIC_OP_CSWAP_NE:
            *fi_op = FI_CSWAP_NE;
            return 0;
        case ROFI_ATOMIC_OP_CSWAP_LE:
            *fi_op = FI_CSWAP_LE;
            return 0;
        case ROFI_ATOMIC_OP_CSWAP_LT:
            *fi_op = FI_CSWAP_LT;
            return 0;
        case ROFI_ATOMIC_OP_CSWAP_GE:
            *fi_op = FI_CSWAP_GE;
            return 0;
        case ROFI_ATOMIC_OP_CSWAP_GT:
            *fi_op = FI_CSWAP_GT;
            return 0;
        case ROFI_ATOMIC_OP_MSWAP:
            *fi_op = FI_MSWAP;
            return 0;
        case ROFI_ATOMIC_OP_WRITE:
            *fi_op = FI_ATOMIC_WRITE;
            return 0;
        default:
            return -1;
    }
}

/* ROFI-B1: the provider's answers to the atomic-valid queries, cached per (mode, datatype, op) for the life of the endpoint.
 * The queries (fi_atomicvalid and friends, ep->atomic->*valid) are calls on the endpoint, so under FI_THREAD_DOMAIN they
 * must be serialised with every other call on the domain's objects, which hold rofi.lock; they ran under no lock at all,
 * on every atomic operation. Now the first query of a combination asks the provider under rofi.lock and later ones read
 * the cache without any lock, which is cheaper than the unlocked call it replaces. An entry is 0 while unknown, else
 * 1 - result (result is 0, -1 or a negative libfabric error), stored and read relaxed: it is a value on its own, and two
 * threads that both miss store the same answer. rofi_init clears the cache (rofi_atomic_valid_reset), since the answers
 * belong to one endpoint. */
#define ROFI_NUM_DATATYPES ((int)ROFI_DATATYPE_DOUBLE_COMPLEX + 1)
#define ROFI_NUM_ATOMIC_OPS ((int)ROFI_ATOMIC_OP_WRITE + 1)
static _Atomic int rofi_atomic_valid_cache[3][ROFI_NUM_DATATYPES][ROFI_NUM_ATOMIC_OPS];

static void rofi_atomic_valid_reset(void) {
    for (int m = 0; m < 3; m++) {
        for (int d = 0; d < ROFI_NUM_DATATYPES; d++) {
            for (int o = 0; o < ROFI_NUM_ATOMIC_OPS; o++) {
                atomic_store_explicit(&rofi_atomic_valid_cache[m][d][o], 0, memory_order_relaxed);
            }
        }
    }
}

/* ROFI-B1: asks the provider, under rofi.lock. -1, and *answered = 0, when the endpoint is gone (rofi_finit closed it
 * meanwhile); that result is not cached. */
static int rofi_query_atomic_provider(enum fi_datatype fi_datatype, enum fi_op fi_op, int mode, int *answered) ROFI_EXCLUDES(rofi.lock) {
    size_t count = 0;
    int ret;

    rofi_mutex_lock(&rofi.lock);
    if (rofi.ep == NULL) {
        rofi_mutex_unlock(&rofi.lock);
        *answered = 0;
        return -1;
    }
    *answered = 1;
    switch (mode) {
        case 0:
            ret = fi_atomicvalid(rofi.ep, fi_datatype, fi_op, &count);
            break;
        case 1:
            ret = fi_fetch_atomicvalid(rofi.ep, fi_datatype, fi_op, &count);
            break;
        default:
            ret = fi_compare_atomicvalid(rofi.ep, fi_datatype, fi_op, &count);
            break;
    }
    rofi_mutex_unlock(&rofi.lock);

    if (ret) {
        return ret;
    }
    return count < 1 ? -1 : 0;
}

static int rofi_query_atomic_internal_with_mode(rofi_datatype_t datatype, rofi_atomic_op_t op, int mode) {
    enum fi_datatype fi_datatype;
    enum fi_op fi_op;
    int ret;

    if (rofi_to_fi_datatype(datatype, &fi_datatype) != 0 || rofi_to_fi_atomic_op(op, &fi_op) != 0) {
        ERR_MSG("Invalid ROFI atomic query datatype (%d) or op (%d)", (int)datatype, (int)op); // ROFI-H1: format matches the argument type
        return -1;
    }
    if (mode < 0 || mode > 2) {
        return -1;
    }

    if (rofi.info == NULL || !(rofi.info->caps & FI_ATOMIC) || rofi.domain == NULL || rofi.ep == NULL) {
        return -1;
    }

    // ROFI-B1: the conversions above succeeded, so datatype and op are inside the cache's bounds
    _Atomic int *slot = &rofi_atomic_valid_cache[mode][(int)datatype][(int)op];
    int cached = atomic_load_explicit(slot, memory_order_relaxed);
    if (cached != 0) {
        return 1 - cached;
    }
    int answered;
    ret = rofi_query_atomic_provider(fi_datatype, fi_op, mode, &answered);
    if (answered) {
        atomic_store_explicit(slot, 1 - ret, memory_order_relaxed);
    }
    return ret;
}

int rofi_query_atomic_internal(rofi_datatype_t datatype, rofi_atomic_op_t op) {
    return rofi_query_atomic_internal_with_mode(datatype, op, 0);
}

int rofi_query_fetch_atomic_internal(rofi_datatype_t datatype, rofi_atomic_op_t op) {
    return rofi_query_atomic_internal_with_mode(datatype, op, 1);
}

int rofi_query_compare_atomic_internal(rofi_datatype_t datatype, rofi_atomic_op_t op) {
    return rofi_query_atomic_internal_with_mode(datatype, op, 2);
}

// Collectives are provided by libfabric (see rofi_transport_collective_post). The reduction ops and datatypes are the
// atomic ones.
static int rofi_collective_args(rofi_collective_op_t op, rofi_datatype_t datatype, rofi_atomic_op_t reduce_op, enum fi_datatype *fi_datatype, enum fi_op *fi_op) {
    *fi_op = FI_NOOP;
    if (rofi_to_fi_datatype(datatype, fi_datatype) != 0) {
        return -1;
    }
    if (op == ROFI_COLLECTIVE_ALLREDUCE || op == ROFI_COLLECTIVE_REDUCE_SCATTER || op == ROFI_COLLECTIVE_REDUCE) {
        if (rofi_to_fi_atomic_op(reduce_op, fi_op) != 0) {
            return -1;
        }
    }
    return 0;
}

int rofi_query_collective_internal(rofi_collective_op_t op, rofi_datatype_t datatype, rofi_atomic_op_t reduce_op) {
    enum fi_datatype fi_datatype;
    enum fi_op fi_op;
    if (rofi.info == NULL || !(rofi.info->caps & FI_COLLECTIVE)) {
        return -1;
    }
    if (rofi_collective_args(op, datatype, reduce_op, &fi_datatype, &fi_op) != 0) {
        return -1;
    }
    return rofi_transport_query_collective(&rofi, op, fi_datatype, fi_op);
}

int rofi_collective_post_internal(rofi_collective_op_t op, const uint64_t *pes, uint64_t num_pes, uint64_t root, const void *src, void *dst,
                                  size_t count, rofi_datatype_t datatype, rofi_atomic_op_t reduce_op, void **req) {
    enum fi_datatype fi_datatype;
    enum fi_op fi_op;
    if (req == NULL || rofi_collective_args(op, datatype, reduce_op, &fi_datatype, &fi_op) != 0) {
        ERR_MSG("Invalid collective arguments: op=%d datatype=%d reduce_op=%d", (int)op, (int)datatype, (int)reduce_op); // ROFI-H1: format matches the argument type
        return -1;
    }
    return rofi_transport_collective_post(&rofi, op, pes, num_pes, root, src, dst, count, fi_datatype, fi_op, req);
}

int rofi_collective_progress_internal(void *req) {
    return rofi_transport_collective_progress(&rofi, req);
}

int rofi_collective_join_internal(const uint64_t *pes, uint64_t num_pes) {
    if (rofi.info == NULL || !(rofi.info->caps & FI_COLLECTIVE)) {
        return -1; // the provider has no collectives: nothing to join
    }
    return rofi_transport_collective_join(&rofi, pes, num_pes);
}

int rofi_has_atomics_internal(void) {
    if (rofi.info == NULL || rofi.domain == NULL) {
        return 0;
    }

    return (rofi.info->caps & FI_ATOMIC) ? 1 : 0;
}

void *rofi_get_remote_addr_internal(void *addr, unsigned int id) {
    rofi_mr_info el; // ROFI-L1: a copy taken under mr_lock; ROFI-L2: mr_lookup checks id < nodes (el->iov[id] was read unchecked)

    if (mr_lookup(&rofi, addr, id, &el)) {
        ERR_MSG("MR not found for address %p", addr);
        return NULL;
    }

    DEBUG_MSG("\t Found MR [%p - %p] Addr: %p Key: 0x%" PRIx64, el.start, el.start + el.size, (void *)(addr - (uintptr_t)el.start + el.remote.addr), (uint64_t)el.remote.key);
    return (void *)(addr - (uintptr_t)el.start + el.remote.addr);
}

void *rofi_get_local_addr_from_remote_addr_internal(void *addr, unsigned int id) {
    rofi_mr_info el; // ROFI-L1 / ROFI-L2, as above

    if (mr_lookup_from_remote(&rofi, addr, id, &el)) {
        ERR_MSG("MR not found for remote address %p", addr);
        return NULL;
    }

    DEBUG_MSG("\t Found MR [%p - %p] Addr: %p Key: 0x%" PRIx64, el.start, el.start + el.size, (void *)(addr - el.remote.addr + (uintptr_t)el.start), (uint64_t)el.remote.key);
    return (void *)(addr - el.remote.addr + (uintptr_t)el.start);
}

/* ROFI-L2: 0 when [addr, addr + size) lies inside the region `el`. Only the start address was checked, so a transfer
 * running past the end of a region went out to the NIC (on verbs RC the remote access error moves the QP to the error
 * state and flushes every request queued on that connection). */
static int rofi_check_window(const rofi_mr_info *el, const void *addr, size_t size) {
    uintptr_t off = (uintptr_t)addr - (uintptr_t)el->start;
    if (size > el->size || off > el->size - size) {
        ERR_MSG("\t %zu bytes at %p run past the end of the memory region [%p - %p]", size, addr, el->start,
                (const void *)((const char *)el->start + el->size));
        return -1;
    }
    return 0;
}

int rofi_wait_internal(void) {
    /* ROFI-R9: return the waits' errors; they were ignored and 0 was always returned */
    int ret = rofi_transport_put_wait_all(&rofi);
    int get_ret = rofi_transport_get_wait_all(&rofi);
    // rofi_transport_barrier(&rofi);
    return ret ? ret : get_ret;
}

/* REG-ERR1: a PE whose allocation or registration fails still takes part in the MR exchange, with a NULL region (the
 * failed-entry marker, see rofi_transport_sub_exchange_mr_info), so that the exchange fails on every PE and none waits
 * for it forever. A size of 0 fails here too, so that it is collective as well. */
void *rofi_alloc_internal(size_t size, unsigned long flags) {

    rofi_mr_desc *mr = size ? mr_add(&rofi, size, flags) : NULL;
    if (!mr) {
        ERR_MSG("Error allocating memory for memory region descriptor. Aborting!");
        (void)rofi_transport_exchange_mr_info(&rofi, NULL); // REG-ERR1: tell the other PEs
        return NULL;
    }

    if (rofi_transport_exchange_mr_info(&rofi, mr)) {
        ERR_MSG("Error exchanging memory region info. Aborting!");
        mr_rm(&rofi, mr->start); // ROFI-R11: do not leave a half-exchanged region mapped and registered in mr_tab
        return NULL;
    }

    return mr->start;
}

int rofi_register_external_internal(void *addr, size_t size, unsigned long flags) {
    rofi_mr_desc *mr = mr_add_external(&rofi, addr, size, flags); // NULL for a NULL addr or 0 size
    if (!mr) {
        ERR_MSG("Error registering external memory (%p, %lu bytes). Aborting!", addr, (unsigned long)size);
        (void)rofi_transport_exchange_mr_info(&rofi, NULL); // REG-ERR1: tell the other PEs
        return -1;
    }

    if (rofi_transport_exchange_mr_info(&rofi, mr)) {
        ERR_MSG("Error exchanging memory region info. Aborting!");
        mr_rm(&rofi, addr);
        return -1;
    }

    return 0;
}

void *rofi_sub_alloc_internal(size_t size, unsigned long flags, uint64_t *pes, uint64_t num_pes) {
    rofi_mr_desc *mr = size ? mr_add(&rofi, size, flags) : NULL; // REG-ERR1, as in rofi_alloc_internal
    if (!mr) {
        ERR_MSG("Error allocating memory for memory region descriptor. Aborting!");
        (void)rofi_transport_sub_exchange_mr_info(&rofi, NULL, pes, num_pes); // REG-ERR1: tell the other PEs
        return NULL;
    }

    if (rofi_transport_sub_exchange_mr_info(&rofi, mr, pes, num_pes)) {
        ERR_MSG("Error exchanging memory region info. Aborting!");
        mr_rm(&rofi, mr->start); // ROFI-R11, as in rofi_alloc_internal
        return NULL;
    }

    return mr->start;
}

int rofi_release_internal(void *addr) {
    return mr_rm(&rofi, addr);
}

int rofi_sub_release_internal(void *addr, uint64_t *pes, uint64_t num_pes) {
    return mr_rm(&rofi, addr);
}

unsigned int rofi_get_size_internal(void) {
    return rofi.desc.nodes;
}

unsigned int rofi_get_id_internal(void) {
    return rofi.desc.nid;
}

// NOTE this is needed to ensure progress for something like n-way dissemination barriers
// as recipients of RDMA Put still need to proress their completion queues for others to continue
int rofi_flush_internal(void) {
    // DEBUG_MSG("\t Flushing...");
    rofi_mutex_lock(&rofi.lock);
    int ret = rofi.cq != NULL ? rofi_transport_progress(&rofi) : 0; // ROFI-R10: the transport may have been closed meanwhile
    rofi_mutex_unlock(&rofi.lock);
    // ROFI-R9: report what progress found (a CQ error is a positive errno-style code), as a negative error
    return ret > 0 ? -ret : ret;
}

/* ROFI-R17: returns the barrier's result, which was dropped, so that rofi_barrier can report a failed barrier. */
int rofi_barrier_internal(void) {
    return rofi_transport_barrier(&rofi);
}

static void *rofi_get_local_mr_desc(const void *addr);

/* ROFI-H2: the local descriptor for an RMA buffer. Put and get passed the descriptor of the region holding the remote
 * address for the local buffer, which is only right when the local buffer is in that same region. That is still the
 * fast path (no second lookup); otherwise the region holding the local buffer is looked up (NULL when there is none).
 * The providers in use ignore desc today (rxm without FI_MR_LOCAL, CXI without hybrid MR descriptors). */
static void *rofi_local_desc(const rofi_mr_info *el, const void *buf, size_t size) {
    const char *b = (const char *)buf;
    const char *start = (const char *)el->start;
    if (b >= start && b < start + el->size && size <= (size_t)(start + el->size - b)) {
        return el->mr_desc;
    }
    return rofi_get_local_mr_desc(buf);
}

/* ROFI-B2: what put and get return for a failed post or wait: -1, as before (ROFI-R9), except -FI_ETIMEDOUT after a wait
 * deadline ran out, so that the caller can tell a failed PE from a failed operation. Never -FI_EAGAIN (the Rust
 * wrappers retry on that). */
static int rofi_rma_result(int ret) {
    return ret == -FI_ETIMEDOUT ? -FI_ETIMEDOUT : -1;
}

int rofi_put_internal(void *dst, void *src, size_t size, unsigned int id, unsigned long flags) {
    rofi_mr_info el; // ROFI-L1: copied under mr_lock (was a table entry used after the lock was dropped)
    struct fi_rma_iov rma_iov;
    int ret = 0;

    if (mr_lookup(&rofi, dst, id, &el)) {
        ERR_MSG("\t No mr found for address %p on node %u", dst, id);
        return -1;
    }
    if (rofi_check_window(&el, dst, size)) { // ROFI-L2
        return -1;
    }
    DEBUG_MSG("\t Found MR [%p - %p] Key: 0x%" PRIx64 " for dst address %p", el.start, el.start + el.size, el.mr_key, dst);
    DEBUG_MSG("remote addr: %u %p", id, (void *)(uintptr_t)el.remote.addr);

    rma_iov.addr = rofi_transport_rma_addr(dst, el.start, el.remote.addr); // ROFI-R6: CXI offset no longer assumes equal VAs
    rma_iov.key = el.remote.key;
    if (rma_iov.key == 0) {
        ERR_MSG("\t No Key found for address %p on node %u", dst, id);
        return -1;
    }
    DEBUG_MSG("\t Writing %zu bytes from %p to address 0x%" PRIx64 " at node %u with key 0x%" PRIx64 " (threshold %" PRIu64 ", in-flight msgs: %" PRIu64 ") sync: %lu",
              size, src, (uint64_t)rma_iov.addr, id, (uint64_t)rma_iov.key, rofi.desc.inject_size,
              (uint64_t)rofi.pending_put_cntr,
              flags & ROFI_SYNC); // ROFI-H1: matching formats; "in-flight" printed the counter's fid pointer with %lu

    
    ret = rofi_transport_put(&rofi, &rma_iov, id, src, size, rofi_local_desc(&el, src, size), NULL); // ROFI-H2
    if (ret) {
        ERR_MSG("\t Error writing %lu bytes from %p to address 0x%lx at node %u with key 0x%lx",
                size, src, rma_iov.addr, id, rma_iov.key);
        return rofi_rma_result(ret);
    }
    if (flags & ROFI_SYNC) {
        ret = rofi_transport_put_wait_all(&rofi);
        if (ret) {
            ERR_MSG("\t Error waiting for put");
            return rofi_rma_result(ret);
        }
    }
    DEBUG_MSG("\t Done writing %lu bytes from %p to address 0x%lx at node %u with key 0x%lx",
              size, src, rma_iov.addr, id, rma_iov.key);
    return 0;
}

int rofi_get_internal(void *dst, void *src, size_t size, unsigned int id, unsigned long flags) {
    rofi_mr_info el; // ROFI-L1, as in rofi_put_internal
    struct fi_rma_iov rma_iov;
    int ret = 0;

    if (mr_lookup(&rofi, src, id, &el)) {
        ERR_MSG("\t No mr found for address %p on node %u", src, id);
        return -1;
    }
    if (rofi_check_window(&el, src, size)) { // ROFI-L2
        return -1;
    }
    DEBUG_MSG("\t Found MR [%p - %p] Key: 0x%" PRIx64, el.start, el.start + el.size, el.mr_key);

    rma_iov.addr = rofi_transport_rma_addr(src, el.start, el.remote.addr); // ROFI-R6
    rma_iov.key = el.remote.key;
    if (rma_iov.key == 0) {
        ERR_MSG("\t No Key found for address %p on node %u", src, id);
        return -1;
    }
    DEBUG_MSG("\t Reading %zu bytes from address 0x%" PRIx64 " to %p at node %u with key 0x%" PRIx64 " (threshold %" PRIu64 ", in-flight msgs: %" PRIu64 ") sync: %lu",
              size, (uint64_t)rma_iov.addr, dst, id, (uint64_t)rma_iov.key, rofi.desc.max_message_size,
              (uint64_t)rofi.pending_get_cntr,
              flags & ROFI_SYNC); // ROFI-H1: as above

    ret = rofi_transport_get(&rofi, &rma_iov, id, dst, size, rofi_local_desc(&el, dst, size), NULL); // ROFI-H2
    if (ret) {
        ERR_MSG("\t Error reading %lu bytes from address 0x%lx to %p at node %u with key 0x%lx",
                size, rma_iov.addr, src, id, rma_iov.key);
        return rofi_rma_result(ret);
    }
    if (flags & ROFI_SYNC) {
        ret = rofi_transport_get_wait_all(&rofi);
        if (ret) {
            ERR_MSG("\t Error waiting for get");
            return rofi_rma_result(ret); // ROFI-R9: the error was printed and then 0 returned, as for a completed get
        }
    }
    DEBUG_MSG("\t Done reading %lu bytes from address 0x%lx to %p at node %u with key 0x%lx",
              size, rma_iov.addr, dst, id, rma_iov.key);
    return 0;
}

int rofi_send_internal(unsigned int pe, void *buf, size_t size, unsigned long flags) {
    if (rofi_transport_send(&rofi, buf, size, pe)) {
        ERR_MSG("\t Error sending %lu bytes to node %u", size, pe);
        return -1;
    }
    return 0;
}

int rofi_recv_internal(void *buf, size_t size, unsigned long flags) {
    if (rofi_transport_recv(&rofi, buf, size)) {
        ERR_MSG("\t Error receiving %lu bytes", size);
        return -1;
    }
    return 0;
}

static int rofi_prepare_atomic_iov(void *addr, size_t bytes, unsigned int id, struct fi_rma_iov *rma_iov) {
    rofi_mr_info el; // ROFI-L1, as in rofi_put_internal

    if (mr_lookup(&rofi, addr, id, &el)) {
        ERR_MSG("MR not found for address %p on node %u", addr, id);
        return -1;
    }
    if (rofi_check_window(&el, addr, bytes)) { // ROFI-L2
        return -1;
    }
    DEBUG_MSG("\t Found MR [%p - %p] Key: 0x%" PRIx64 " for dst address %p", el.start, el.start + el.size, el.mr_key, addr);

    /* ROFI-R5: CXI takes an offset into the region, but the atomics sent the remote virtual address on every provider,
     * so on CXI each atomic targeted an offset ~1 GiB or more past the start of the region. The check is now on the
     * remote start (0 when the region was never exchanged with `id`), since offset 0 is a valid CXI target. */
    if (el.remote.addr == 0) {
        ERR_MSG("\t No address found for address %p on node %u", addr, id);
        return -1;
    }
    rma_iov->addr = rofi_transport_rma_addr(addr, el.start, el.remote.addr);

    rma_iov->key = el.remote.key;
    if (rma_iov->key == 0) {
        ERR_MSG("\t No Key found for address %p on node %u", addr, id);
        return -1;
    }

    return 0;
}

static void *rofi_get_local_mr_desc(const void *addr) {
    rofi_mr_info el; // ROFI-L1, as in rofi_put_internal

    if (addr == NULL) {
        return NULL;
    }

    if (mr_lookup(&rofi, addr, rofi.desc.nid, &el)) {
        return NULL;
    }

    return el.mr_desc;
}

ssize_t rofi_atomic_op_internal(void *addr, const void *value, size_t count, rofi_datatype_t datatype, rofi_atomic_op_t op,
                                unsigned int id) {
    enum fi_datatype fi_datatype;
    enum fi_op fi_op;
    struct fi_rma_iov rma_iov;
    void *value_desc;
    ssize_t ret;

    if (addr == NULL || value == NULL || count < 1 || id >= rofi.desc.nodes) {
        ERR_MSG("Invalid atomic_op arguments. addr=%p value=%p count=%lu id=%u", addr, value, count, id);
        return -1;
    }

    if (rofi_to_fi_datatype(datatype, &fi_datatype) != 0 || rofi_to_fi_atomic_op(op, &fi_op) != 0) {
        ERR_MSG("Invalid atomic_op datatype (%d) or op (%d)", (int)datatype, (int)op); // ROFI-H1: format matches the argument type
        return -1;
    }

    if (rofi_query_atomic_internal(datatype, op) != 0) {
        ERR_MSG("Atomic op is not supported by the provider for datatype (%d) and op (%d)", (int)datatype, (int)op); // ROFI-H1: format matches the argument type
        return -1;
    }

    if (rofi_prepare_atomic_iov(addr, count * rofi_transport_datatype_size(fi_datatype), id, &rma_iov) != 0) { // ROFI-L2: pass the size
        return -1;
    }

    value_desc = rofi_get_local_mr_desc(value);

    ret = rofi_transport_atomic(&rofi, &rma_iov, id, value, count, fi_datatype, fi_op, value_desc, NULL);
    return ret;
}

ssize_t rofi_atomic_fetch_internal(void *addr, const void *value, void *result, size_t count, rofi_datatype_t datatype,
                                   rofi_atomic_op_t op, unsigned int id) {
    enum fi_datatype fi_datatype;
    enum fi_op fi_op;
    struct fi_rma_iov rma_iov;
    void *value_desc;
    void *result_desc;
    ssize_t ret;

    if (addr == NULL || result == NULL || count < 1 || id >= rofi.desc.nodes) {
        ERR_MSG("Invalid atomic_fetch arguments. addr=%p result=%p count=%lu id=%u", addr, result, count, id);
        return -1;
    }

    if (rofi_to_fi_datatype(datatype, &fi_datatype) != 0 || rofi_to_fi_atomic_op(op, &fi_op) != 0) {
        ERR_MSG("Invalid atomic_fetch datatype (%d) or op (%d)", (int)datatype, (int)op); // ROFI-H1: format matches the argument type
        return -1;
    }

    if (rofi_query_fetch_atomic_internal(datatype, op) != 0) {
        ERR_MSG("Atomic fetch is not supported by the provider for datatype (%d) and op (%d)", (int)datatype, (int)op); // ROFI-H1: format matches the argument type
        return -1;
    }

    if (rofi_prepare_atomic_iov(addr, count * rofi_transport_datatype_size(fi_datatype), id, &rma_iov) != 0) { // ROFI-L2: pass the size
        return -1;
    }

    value_desc = rofi_get_local_mr_desc(value);
    result_desc = rofi_get_local_mr_desc(result);

    ret = rofi_transport_atomic_fetch(&rofi, &rma_iov, id, value, result, count, fi_datatype, fi_op, value_desc,
                                      result_desc, NULL);
    return ret;
}

ssize_t rofi_compare_atomic_internal(void *addr, const void *value, const void *compare, void *result, size_t count,
                                     rofi_datatype_t datatype, rofi_atomic_op_t op, unsigned int id) {
    enum fi_datatype fi_datatype;
    enum fi_op fi_op;
    struct fi_rma_iov rma_iov;
    void *value_desc;
    void *compare_desc;
    void *result_desc;
    ssize_t ret;

    if (addr == NULL || value == NULL || compare == NULL || result == NULL || count < 1 || id >= rofi.desc.nodes) {
        ERR_MSG("Invalid compare_atomic arguments. addr=%p value=%p compare=%p result=%p count=%lu id=%u", addr,
                value, compare, result, count, id);
        return -1;
    }

    if (rofi_to_fi_datatype(datatype, &fi_datatype) != 0 || rofi_to_fi_atomic_op(op, &fi_op) != 0) {
        ERR_MSG("Invalid compare_atomic datatype (%d) or op (%d)", (int)datatype, (int)op); // ROFI-H1: format matches the argument type
        return -1;
    }

    if (rofi_query_compare_atomic_internal(datatype, op) != 0) {
        ERR_MSG("Compare atomic is not supported by the provider for datatype (%d) and op (%d)", (int)datatype, (int)op); // ROFI-H1: format matches the argument type
        return -1;
    }

    if (rofi_prepare_atomic_iov(addr, count * rofi_transport_datatype_size(fi_datatype), id, &rma_iov) != 0) { // ROFI-L2: pass the size
        return -1;
    }

    value_desc = rofi_get_local_mr_desc(value);
    compare_desc = rofi_get_local_mr_desc(compare);
    result_desc = rofi_get_local_mr_desc(result);

    ret = rofi_transport_compare_atomic(&rofi, &rma_iov, id, value, compare, result, count, fi_datatype, fi_op,
                                        value_desc, compare_desc, result_desc, NULL);
    return ret;
}

/* ROFI-H9: allocation results are checked (NULL is returned and everything is freed); ROFI-H5: size_t indices */
rofi_names_t *rofi_parse_names_internal(char *names_list) {
    char token = ';';
    size_t len = strlen(names_list);
    size_t name_cnt = 0;
    for (size_t i = 0; i < len; i++) {
        if (names_list[i] == token) {
            name_cnt++;
        }
    }
    name_cnt += 1;
    char **name_strs = (char **)calloc(name_cnt, sizeof(char *));
    rofi_names_t *names = (rofi_names_t *)calloc(1, sizeof(rofi_names_t));
    size_t p = 0;
    size_t i = 0;
    if (name_strs == NULL || names == NULL) {
        goto fail;
    }

    for (size_t k = 0; k < len; k++) {
        if (names_list[k] == token) {
            name_strs[p] = strndup(&names_list[i], k - i);
            if (name_strs[p] == NULL) {
                goto fail;
            }
            p++;
            i = k + 1;
        }
    }
    name_strs[p] = strndup(&names_list[i], len - i);
    if (name_strs[p] == NULL) {
        goto fail;
    }
    names->num = (int)name_cnt;
    names->names = name_strs;
    return names;

fail:
    if (name_strs != NULL) {
        for (size_t n = 0; n < name_cnt; n++) {
            free(name_strs[n]);
        }
    }
    free(name_strs);
    free(names);
    return NULL;
}



/* ROFI-R8: frees a list from rofi_parse_names_internal (NULL is fine) */
static void rofi_free_names(rofi_names_t *names) {
    if (names) {
        for (int i = 0; i < names->num; i++) {
            free(names->names[i]);
        }
        free(names->names);
        free(names);
    }
}

int rofi_init_internal(char *provs, char *domains) {
    pthread_rwlock_init(&rofi.mr_lock, NULL);
    pthread_mutex_init(&rofi.lock, NULL);
    pthread_mutex_init(&rofi.sub_alloc_lock, NULL);
    pthread_mutex_init(&rofi.coll_join_lock, NULL);
    pthread_mutex_init(&rofi.barrier_lock, NULL); // ROFI-L6
    int ret = 0;
    /* ROFI-R8: declared up front so that every failure can go through the error path below, which frees them and sets
     * ROFI_STATUS_ERR; the early returns used to leak them and leave the status as it was. */
    struct fi_info *hints = NULL;
    rofi_names_t *prov_names = NULL;
    rofi_names_t *domain_names = NULL;
    uint64_t global_barrier_size, sub_alloc_barrier_size, sub_alloc_size; // ROFI-R8: hoisted above the error gotos
    size_t rofi_mr_size; // ROFI-H5: was int
    rofi.desc.PageSize = (unsigned long)sysconf(_SC_PAGESIZE); // ROFI-H5
    rofi_atomic_valid_reset(); // ROFI-B1: the cached answers belonged to the previous endpoint, if any
    // ROFI-B2: the wait deadline, opt-in (0, the default, waits forever); a new init starts unfailed
    rofi.wait_timeout_ns = rofi_transport_parse_wait_timeout();
    atomic_store_explicit(&rofi.wait_failed, 0, memory_order_relaxed);

    ret = rt_init();
    if (ret) {
        ERR_MSG("Error initializing ROFI RT. Aborting.");
        ret = -1;
        goto err;
    }

    rofi.desc.nodes = (unsigned int)rt_get_size(); // ROFI-H5: rt_init succeeded, so both are non-negative
    rofi.desc.nid = (unsigned int)rt_get_rank();

    rofi.info = NULL;

    DEBUG_MSG("Initializing process %u/%u...", rofi.desc.nid, rofi.desc.nodes); // ROFI-H1: format matches the argument type

    hints = fi_allocinfo();
    if (!hints) {
        ret = -ENOMEM; // ROFI-R8: was `return EXIT_FAILURE` with the status left unset
        goto err;
    }

#if defined (__OFI_PROV_VERBS__)

    hints->caps = FI_RMA | FI_ATOMIC | FI_COLLECTIVE | FI_MSG;
    hints->addr_format = FI_FORMAT_UNSPEC;
    hints->domain_attr->resource_mgmt = FI_RM_ENABLED;
    hints->domain_attr->threading = FI_THREAD_DOMAIN;
    hints->domain_attr->data_progress = FI_PROGRESS_MANUAL;
    hints->domain_attr->mr_mode = FI_MR_BASIC; // FI_MR_ALLOCATED | FI_MR_PROV_KEY | FI_MR_VIRT_ADDR; //we do FI_MR_BASIC because tcp will clear the individual flags thus would require us to make our mr offsets 0-based
    hints->mode = FI_CONTEXT;
    hints->ep_attr->type = FI_EP_RDM;
    hints->tx_attr->op_flags = FI_DELIVERY_COMPLETE; // maybe need to change this to FI_INJECT_COMPLETE or FI_TRANSMIT_COMPLETE

#elif defined (__OFI_PROV_CXI__)

    DEBUG_MSG("Process %u requesting CXI provider", rofi.desc.nid); // ROFI-H1: format matches the argument type

    // NOTES: 
    // (1) The following hints are based on working through the code path 
    // for the simple_write rma test included with the CXI provider in 
    // libfabric v2.1
    // (2) The verbs provider specifies FI_DELIVERY_COMPLETE; CXI supports this, but defaults to 
    // FI_TRANSMIT_COMPLETE, as it has lower latency. TRANSMIT vs DELIVERY does not make 
    // a difference for passing the ROFI tests. 
    // TODO: Will TRANSMIT break lamelar?
    // (3) hints->tx_attr->size defaults to 1024, and is a hard cap (i.e., will abort 
    // if exceeded). A large fan-out could cause issues. TODO: What is a safe value?
    // (4) CXI has 'optimized' memory regions for applications that will use a small 
    // number of large regions involving many small operations. Enabling these requires 
    // manually selecting memory keys in the range 0-99 inclusive. This 
    // in turn requires not configuring with FI_MR_PROV_KEY. Making this change may 
    // cause ripple effects across the ROFI code. TODO: Consider whether to take this on.
    // (6) TODO: Explore message ordering constraints. Currently we leave them at the defaults.
    // (7) TODO: The CXI provider is returned with all of its capabilites active (including 
    // FI_RMA_EVENT), which is a superset of the caps requested for the verbs provider. Test 
    // In other work we have not seen a performance impact of doing this. 

    hints->fabric_attr->prov_name = strdup("cxi"); // limits returned providers to cxi only
    hints->domain_attr->mr_mode = FI_MR_ENDPOINT | FI_MR_ALLOCATED | FI_MR_PROV_KEY; 
    hints->domain_attr->data_progress = FI_PROGRESS_MANUAL;
    hints->domain_attr->control_progress = FI_PROGRESS_MANUAL; 
    hints->tx_attr->size = 4096;  
    //hints->tx_attr->op_flags = FI_DELIVERY_COMPLETE;  // default for CXI is FI_TRANSMIT_COMPLETE

    // TBD: message ordering requirements (tx_attr and rx_attr)
    // Through trial and error, we determined This will make most of them NO;
    // hints->tx_attr->msg_order = 0;

    DEBUG_MSG("ROFI Compiled for CXI support");

#else
    ERR_MSG("Invalid or no OFI provider selected during ROFI configuration!");
#endif

    if (provs) {
        prov_names = rofi_parse_names_internal(provs);
        if (prov_names == NULL) { // ROFI-H9
            ret = -ENOMEM;
            goto err;
        }
    }

    if (domains) {
        domain_names = rofi_parse_names_internal(domains);
        if (domain_names == NULL) { // ROFI-H9
            ret = -ENOMEM;
            goto err;
        }
    }

    // I think the endpoints we support are all connected so I'm not sure these are even used?
    rofi.remote_addrs = (fi_addr_t *)malloc(rofi.desc.nodes * sizeof(fi_addr_t));
    if (!rofi.remote_addrs) {
        ERR_MSG("Error allocating memory for remote addresses. Aborting!");
        ret = -ENOMEM;
        goto err;
    }

    for (unsigned int i = 0; i < rofi.desc.nodes; i++) { // ROFI-H5
        rofi.remote_addrs[i] = i;
    }

    // ROFI-R7: per-peer token counts of the MR-exchange barrier
    rofi.sub_alloc_seq_sent = (uint64_t *)calloc(rofi.desc.nodes, sizeof(uint64_t));
    rofi.sub_alloc_seq_recvd = (uint64_t *)calloc(rofi.desc.nodes, sizeof(uint64_t));
    if (!rofi.sub_alloc_seq_sent || !rofi.sub_alloc_seq_recvd) {
        ERR_MSG("Error allocating memory for the MR-exchange barrier. Aborting!");
        ret = -ENOMEM;
        goto err;
    }

    /* ROFI-R8: the result was ignored, so a failed transport init (fabric, domain, endpoint, AV, ...) carried on into
     * mr_add with a NULL or half-built domain and endpoint. */
    ret = rofi_transport_init(hints, &rofi, prov_names, domain_names);
    rofi_free_names(prov_names);
    rofi_free_names(domain_names);
    prov_names = NULL;
    domain_names = NULL;
    if (ret) {
        ERR_MSG("Error initializing the ROFI transport (%d). Aborting.", ret);
        goto err_transport;
    }

    mr_init();
    global_barrier_size = rofi.desc.nodes * sizeof(uint64_t);
    sub_alloc_barrier_size = rofi.desc.nodes * sizeof(uint64_t);
    sub_alloc_size = rofi.desc.nodes * sizeof(struct fi_rma_iov);
    rofi_mr_size = global_barrier_size + sub_alloc_barrier_size + sub_alloc_size;

    rofi.mr = mr_add(&rofi, rofi_mr_size, 0);
    if (!rofi.mr) {
        ERR_MSG("Error allocating memory for memory region alloc buffer. Aborting!");
        ret = -ENOMEM;
        goto err_transport; // ROFI-R8
    }
    
    if (rofi.desc.nodes > 1) {
        rt_barrier();
    }

    ret = rofi_transport_exchange_init_mr_info(&rofi, rofi.mr);
    // ORIGINAL: ret = rofi_transport_exchange_mr_info(&rofi, rofi.mr);

    if (ret) {
        goto err_transport; // ROFI-R8
    }

    rofi.global_barrier_id = 0;
    rofi.sub_alloc_barrier_id = 0;
    rofi.global_barrier_buf = (uint64_t *)rofi.mr->start;
    rofi.sub_alloc_barrier_buf = (uint64_t *)(rofi.mr->start + global_barrier_size);
    rofi.sub_alloc_buf = (struct fi_rma_iov *)(rofi.mr->start + global_barrier_size + sub_alloc_barrier_size);

    for (unsigned int i = 0; i < rofi.desc.nodes; i++) { // ROFI-H5
        rofi.global_barrier_buf[i] = 0;
        rofi.sub_alloc_barrier_buf[i] = 0;
        rofi.sub_alloc_buf[i].key = 0;
        rofi.sub_alloc_buf[i].addr = 0;
    }
    fi_freeinfo(hints);
    hints = NULL;

    //if (rofi.desc.nodes > 1) {
    //    rt_barrier();
    //}
    // ROFI-R8 / ROFI-R13: a failed init barrier fails init (its result was ignored)
#ifdef __OFI_PROV_CXI__
    ret = rofi_transport_barrier_msg(&rofi);
#else
    ret = rofi_transport_barrier(&rofi);
#endif
    if (ret) {
        ERR_MSG("Error in the initialization barrier (%d). Aborting.", ret);
        goto err_transport;
    }
    return 0;

err_transport:
    // ROFI-R8: release what the transport set up; rofi_transport_fini copes with a partial init (ROFI-R16)
    mr_free(&rofi);
    rofi.mr = NULL;
    /* ROFI-TSA: fini requires rofi.lock (rofi_finit holds it so that rofi_wait/rofi_flush see the transport close
     * atomically). Nothing else can hold it during rofi_init; taking it keeps the two callers alike. */
    rofi_mutex_lock(&rofi.lock);
    rofi_transport_fini(&rofi);
    rofi_mutex_unlock(&rofi.lock);
err:
    rofi_free_names(prov_names);
    rofi_free_names(domain_names);
    fi_freeinfo(hints);
    free(rofi.remote_addrs);
    rofi.remote_addrs = NULL;
    free(rofi.sub_alloc_seq_sent);
    free(rofi.sub_alloc_seq_recvd);
    rofi.sub_alloc_seq_sent = NULL;
    rofi.sub_alloc_seq_recvd = NULL;
    rofi.desc.status = ROFI_STATUS_ERR;
    return ret < 0 ? ret : -1;
}

int rofi_finit_internal(void) {
    DEBUG_MSG("rofi_finit_internal");
    rofi.desc.status = ROFI_STATUS_TERM;
    rofi_wait_internal();
    rofi_mutex_lock(&rofi.lock);
    rofi_transport_progress(&rofi);
    rofi_mutex_unlock(&rofi.lock);

    /* ROFI-B2: after a wait deadline ran out the peers may be dead, so the collective steps (the two PMI barriers) are
     * skipped and only this PE's resources are released. Closing the endpoint also ends the lost operations: the NIC
     * writes into none of their buffers afterwards. rofi_finit then returns -1. */
    int failed = rofi_transport_has_failed(&rofi);
    if (rofi.desc.nodes > 1 && !failed) {
        rt_barrier();
    }
    mr_free(&rofi);

    rofi_mutex_lock(&rofi.lock);
    rofi_transport_fini(&rofi);
    // ROFI-R10: the transport is gone; rofi_wait and rofi_flush test for this state (and for a NULL cq under the lock)
    rofi.desc.status = ROFI_STATUS_END;
    rofi_mutex_unlock(&rofi.lock);
    if (rofi.desc.nodes > 1 && !failed) { // ROFI-B2
        rt_barrier();
    }
    rt_finit();
    free(rofi.sub_alloc_seq_sent); // ROFI-R7
    free(rofi.sub_alloc_seq_recvd);
    rofi.sub_alloc_seq_sent = NULL;
    rofi.sub_alloc_seq_recvd = NULL;

    return failed ? -1 : 0; // ROFI-B2
}
