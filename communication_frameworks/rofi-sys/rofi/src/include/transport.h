/*
 * Copyright (c) 2013-2017 Intel Corporation.  All rights reserved.
 * Copyright (c) 2014-2017, Cisco Systems, Inc. All rights reserved.
 *
 * This software is available to you under the BSD license below:
 *
 *     Redistribution and use in source and binary forms, with or
 *     without modification, are permitted provided that the following
 *     conditions are met:
 *
 *      - Redistributions of source code must retain the above
 *        copyright notice, this list of conditions and the following
 *        disclaimer.
 *
 *      - Redistributions in binary form must reproduce the above
 *        copyright notice, this list of conditions and the following
 *        disclaimer in the documentation and/or other materials
 *        provided with the distribution.
 *
 * THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
 * EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
 * MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
 * NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS
 * BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN
 * ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
 * CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
 * SOFTWARE.
 */

#ifndef _TRANSPORT_H_
#define _TRANSPORT_H_

#if HAVE_CONFIG_H
#include <config.h>
#endif /* HAVE_CONFIG_H */

#include <inttypes.h>
#include <netinet/tcp.h>
#include <stdbool.h>
#include <stdlib.h>
#include <sys/uio.h>

#include <rdma/fabric.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_rma.h>

/* ROFI-H1 / ROFI-H3: thread id cast to int for %d, fprintf result discarded on purpose (see rofi_debug.h) */
#define ROFI_TRANSPORT_ERR_MSG(call, retv)                                               \
    do {                                                                                 \
        (void)fprintf(stderr, "[ROFI TRANSPORT ERR][PE: %d][TID: %d][%s:%d] " call " failed: %s (%d)\n", \
                      rt_get_rank(), (int)syscall(__NR_gettid), __FILE__, __LINE__, fi_strerror((int)(retv)), (int)(retv)); \
    } while (0)

#define MIN(a, b) \
    ({ __typeof__ (a) _a = (a); \
       __typeof__ (b) _b = (b); \
     _a < _b ? _a : _b; })

#define MAX(a, b) \
    ({ __typeof__ (a) _a = (a); \
       __typeof__ (b) _b = (b); \
     _a > _b ? _a : _b; })

/* ROFI-R5 / ROFI-R6: the target address of an RMA or atomic operation on local address `addr` of a region that starts at
 * `local_start` here and at `remote_start` on the target PE. CXI registers memory without FI_MR_VIRT_ADDR (none of the
 * cxi provider's mr_modes has it), so the target is the offset into the region, which is the same on every PE. The old CXI
 * formula, `addr - local_start + remote_start - local_start`, is that offset only when the region has the same virtual
 * address on both PEs (not so for rofi_register_external, or when mmap ignores the address hint), and the atomics did
 * not convert to an offset at all. verbs (FI_MR_BASIC, which implies FI_MR_VIRT_ADDR) takes the remote virtual address. */
static inline uint64_t rofi_transport_rma_addr(const void *addr, const void *local_start, uint64_t remote_start) {
#ifdef __OFI_PROV_CXI__
    (void)remote_start;
    return (uint64_t)((uintptr_t)addr - (uintptr_t)local_start);
#else
    return (uint64_t)((uintptr_t)addr - (uintptr_t)local_start) + remote_start;
#endif
}

/* ROFI-B2: the progress deadline of one blocking wait (see rofi_transport_deadline_expired). Zero-initialise it before the
 * wait: `rofi_deadline_t dl = {0};`. */
typedef struct {
    uint64_t expires_ns; /* CLOCK_MONOTONIC time after which the wait has made no progress for too long */
    uint64_t seen;       /* the progress count when the deadline was last (re)started */
    int armed;
} rofi_deadline_t;

int rofi_transport_deadline_expired(rofi_transport_t *rofi, rofi_deadline_t *dl, uint64_t progress);
int rofi_transport_timed_out(rofi_transport_t *rofi, const char *what);
uint64_t rofi_transport_parse_wait_timeout(void);

int rofi_transport_fini(rofi_transport_t *rofi) ROFI_REQUIRES(rofi->lock);
int rofi_transport_init(struct fi_info *hints, rofi_transport_t *rofi, rofi_names_t *prov_names, rofi_names_t *domain_names);
int rofi_transport_init_fabric_resources(rofi_transport_t *rofi);
int rofi_transport_init_endpoint_resources(rofi_transport_t *rofi);
int rofi_transport_init_av(rofi_transport_t *rofi);

int rofi_transport_progress(rofi_transport_t *rofi) ROFI_REQUIRES(rofi->lock);
int rofi_transport_ctx_check_err(rofi_transport_t *rofi, int err) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_check_rma_err(rofi_transport_t *rofi, int ret, rofi_deadline_t *dl) ROFI_REQUIRES(rofi->lock);
int rofi_transport_wait_on_cntr(rofi_transport_t *rofi, _Atomic uint64_t *pending_cntr, struct fid_cntr *cntr) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_wait_on_context_comp(rofi_transport_t *rofi, void *context) ROFI_REQUIRES(rofi->lock);
int rofi_transport_wait_on_event(rofi_transport_t *rofi, uint32_t event, void *context) ROFI_REQUIRES(rofi->lock);

int rofi_transport_put_inject(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, const void *src_addr, size_t len) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_put_large(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, const void *src_addr, size_t len, void *desc, void *context) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_put(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, const void *src_addr, size_t len, void *desc, void *context) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_put_wait_all(rofi_transport_t *rofi) ROFI_EXCLUDES(rofi->lock);

int rofi_transport_get_small(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, void *dst_addr, size_t len, void *desc, void *context) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_get_large(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, void *dst_addr, size_t len, void *desc, void *context) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_get(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, void *dst_addr, size_t len, void *desc, void *context) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_get_wait_all(rofi_transport_t *rofi) ROFI_EXCLUDES(rofi->lock);

int rofi_transport_atomic(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, const void *value, size_t count, enum fi_datatype datatype, enum fi_op op, void *value_desc, void *context) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_atomic_fetch(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, const void *value, void *result, size_t count, enum fi_datatype datatype, enum fi_op op, void *value_desc, void *result_desc, void *context) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_compare_atomic(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, const void *value, const void *compare, void *result, size_t count, enum fi_datatype datatype, enum fi_op op, void *value_desc, void *compare_desc, void *result_desc, void *context) ROFI_EXCLUDES(rofi->lock);

int rofi_transport_send(rofi_transport_t *rofi, void *buf, size_t len, uint64_t pe) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_recv(rofi_transport_t *rofi, void *buf, size_t len) ROFI_EXCLUDES(rofi->lock);

int rofi_transport_exchange_init_mr_info(rofi_transport_t *rofi, rofi_mr_desc *mr) ROFI_EXCLUDES(rofi->lock, rofi->mr_lock);
int rofi_transport_exchange_mr_info(rofi_transport_t *rofi, rofi_mr_desc *mr) ROFI_EXCLUDES(rofi->lock, rofi->mr_lock);
int rofi_transport_sub_exchange_mr_info(rofi_transport_t *rofi, rofi_mr_desc *mr, uint64_t *pes, uint64_t num_pes) ROFI_EXCLUDES(rofi->lock, rofi->mr_lock);
size_t rofi_transport_datatype_size(enum fi_datatype datatype); // ROFI-L2
int rofi_transport_query_collective(rofi_transport_t *rofi, rofi_collective_op_t op, enum fi_datatype datatype, enum fi_op reduce_op) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_collective_post(rofi_transport_t *rofi, rofi_collective_op_t op, const uint64_t *pes, uint64_t num_pes, uint64_t root, const void *src, void *dst, size_t count, enum fi_datatype datatype, enum fi_op reduce_op, void **req_out) ROFI_EXCLUDES(rofi->lock, rofi->coll_join_lock);
int rofi_transport_collective_join(rofi_transport_t *rofi, const uint64_t *pes, uint64_t num_pes) ROFI_EXCLUDES(rofi->lock, rofi->coll_join_lock);
int rofi_transport_collective_progress(rofi_transport_t *rofi, void *req) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_sub_exchange_mr_info_manual(rofi_transport_t *rofi, rofi_mr_desc *mr, uint64_t *pes, uint64_t num_pes) ROFI_EXCLUDES(rofi->lock, rofi->sub_alloc_lock, rofi->mr_lock);
int rofi_transport_inner_barrier(rofi_transport_t *rofi, uint64_t *barrier_id, uint64_t *barrier_buf, uint64_t *pes, uint64_t me, uint64_t num_pes) ROFI_EXCLUDES(rofi->lock);
int rofi_transport_barrier(rofi_transport_t *rofi) ROFI_EXCLUDES(rofi->lock, rofi->barrier_lock);


// CXI uses a message-based barrier at the end of rofi_init_internal
// This requires using at least the Rx completion queue
// So here we have the barrier and the completion counter wait (blocking on 
// number of entries)
#ifdef __OFI_PROV_CXI__
int rofi_transport_wait_on_cq(struct fid_cq *cq, struct fi_cq_entry *cqe, const int expected_num_entries); // blocking!
int rofi_transport_barrier_msg(rofi_transport_t *rofi);
#endif

#endif /* _TRANSPORT_H_ */

