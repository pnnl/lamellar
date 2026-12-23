/**
 * @file src/api.c
 * @brief ROFI APIs
 *
 * This file implements all the ROFI APIs, including initialization and
 * finalization of the runtime library.
 *
 */

#include <assert.h>
#include <stdio.h>
#include <stdlib.h> // ROFI-B2: abort
#include <string.h>

#include <rofi_debug.h>
#include <rofi_internal.h>
#include <rdma/fi_errno.h> // ROFI-B2: FI_ETIMEDOUT

/* ROFI-R10: the entry points asserted `rofi.desc.status == ROFI_STATUS_ACTIVE`. NDEBUG is never defined, so the asserts
 * are live in every build, and any call made while rofi_finit runs (or after it, or after a failed rofi_init, or a second
 * rofi_finit) aborted the process. They now return an error instead. */
#define ROFI_REQUIRE_ACTIVE(retval)                                                                            \
    do {                                                                                                       \
        unsigned long rofi_status = rofi.desc.status;                                                          \
        if (rofi_status != ROFI_STATUS_ACTIVE) {                                                               \
            ERR_MSG("ROFI is not active (status %lu): call refused", rofi_status);                             \
            return retval;                                                                                     \
        }                                                                                                      \
    } while (0)

/* ROFI-B2: once a wait has run out of its deadline (ROFI_WAIT_TIMEOUT_MS), ROFI is failed on this PE for good: the
 * operations that wait was for are lost, so a later wait could only time out again, and the job is to be treated as
 * failed. Every entry point that communicates returns `retval` (-FI_ETIMEDOUT) at once, without a message (the timeout
 * printed one). Local calls (sizes, address translation, queries, rofi_release) still work. */
#define ROFI_REQUIRE_LIVE(retval)                                                                              \
    do {                                                                                                       \
        if (rofi_transport_has_failed(&rofi)) {                                                                \
            return retval;                                                                                     \
        }                                                                                                      \
    } while (0)

/* ROFI-R10: the transport exists from a successful rofi_init until rofi_finit closes it (ACTIVE, or TERM while
 * rofi_finit is still waiting on it). */
static int rofi_transport_alive(void) {
    unsigned long rofi_status = rofi.desc.status;
    return rofi_status == ROFI_STATUS_ACTIVE || rofi_status == ROFI_STATUS_TERM;
}

/**
 * @brief ROFI Initialization function.
 *
 * Calling this function is necessary to initialize ROFI internal
 * state and to start the underlying OFI and runtime layer. Using any other APIs
 * without prior call to rofi_init() may result in failure and unexpected behavior.
 *
 * @param provs A priority list of providers to try and be used.
 * @param domains A priority list of domains to try and be used.
 *
 *
 * @return 0 on success, -1 in case of errors
 *
 * \b blocking: yes
 * \b thread-safe: no
 *
 */
int rofi_init(char *provs, char *domains) {
    int ret = 0;

    rofi.desc.status = ROFI_STATUS_NONE;

    DEBUG_MSG("Initilizing ROFI runtime...");

    ret = rofi_init_internal(provs, domains);

    if (ret) {
        ERR_MSG("Error initializing ROFI library");
        return ret;
    }

    rt_barrier();

    DEBUG_MSG("Initialization succesfully completed!");
    rofi.desc.status = ROFI_STATUS_ACTIVE;

    return ret;
}

/**
 * @brief ROFI Get workgroup size
 *
 * This function return the number of processes (locales) that are part of the
 * job. This fucntion behaves similarly to `MPI_Comm_size()`.`
 *
 * @return The number of processes in the job
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
unsigned int rofi_get_size(void) {
    // ROFI-R10: no assert; the value is set by rofi_init and stays valid after rofi_finit (0 before rofi_init)
    DEBUG_MSG("Getting number of processes (%u)...", rofi.desc.nodes);
    return rofi_get_size_internal();
}

/**
 * @brief Size, in bytes, from which a PUT is no longer copied while it is posted.
 *
 * `rofi_put()` is asynchronous. A payload smaller than this size is injected: the provider copies it while the call runs and the source
 * buffer may be reused or freed on return. A payload of this size or larger is read from the source buffer after the call has returned
 * (until `rofi_wait()` / `rofi_flush()` completes it), so the buffer must stay valid, or `rofi_iput()` must be used.
 *
 * @return the inject size of the transport's transmit endpoint
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
size_t rofi_get_inject_size(void) {
    // ROFI-R10: no assert; the value is set by rofi_init and stays valid after rofi_finit (0 before rofi_init)
    return (size_t)rofi.desc.inject_size;
}

/**
 * @brief ROFI Get process ID
 *
 * This function return the ID of the calling process within the job.
 * This fucntion behaves similarly to `MPI_Comm_rank()`.`
 *
 * @return The process ID within the job
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
unsigned int rofi_get_id(void) {
    // ROFI-R10: no assert; the value is set by rofi_init and stays valid after rofi_finit (0 before rofi_init)
    DEBUG_MSG("Getting process ID (%u)...", rofi.desc.nid);
    return rofi_get_id_internal();
}

/**
 * @brief ROFI Finalization
 *
 * This function should be called at the end of a program. This function
 * releases all computing and memory resources acquired by the process and
 * make sure that communcation is properly re-routed. Users should not call
 * additional ROFI calls after this function.
 *
 * @return 0 on success
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_finit(void) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10: a second rofi_finit, or one after a failed rofi_init, returns an error
    DEBUG_MSG("Finalizing ROFI runtime...");
    int ret = rofi_finit_internal(); // ROFI-B2: -1 after a wait deadline ran out (local teardown only)
    DEBUG_MSG("ROFI runtime shutdown completed.");
    return ret;
}

/**
 * @brief ROFI Flush
 *
 * This function flushes any completion queue events (from previous communcation calls), ensuring progress can continue.
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_flush() {
    if (!rofi_transport_alive()) { // ROFI-R10: nothing to flush before rofi_init or once rofi_finit has closed the transport
        return 0;
    }
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2
    return rofi_flush_internal(); // ROFI-R9: the function had no return statement, so its value was garbage
}

/**
 * @brief ROFI Asynchronous PUT
 *
 * This fucntion transfer \p size bytes starting at address \p src in the current
 * process virtual address space to process \p id at address \p dst at destination
 * asynchronously. Users are supposed to either check that the transfer has been
 * completed or issue a `rofi_wait()`. It is expected that an heap has been
 * establisehd. Buffers should not be re-used before the
 * transfer is completed.
 *
 * @param[out] dst address at destiantion (output at destination, not used at source)
 * @param[in]  src address at source (input at source, not used at destination)
 * @param[in]  size size of the entire buffer in bytes (no padding)
 * @param[in]  id the ID of the remote node
 * @param[in]  flags (not used at this time)
 * @return 0 on success
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_put(void *dst, void *src, size_t size, unsigned int id, unsigned long flags) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2

    if (dst == NULL || src == NULL || size == 0 || id >= rofi.desc.nodes) {
        ERR_MSG("Invalide argument. dst %p src %p size %lu id %u", dst, src, size, id);
        return -1;
    }

    DEBUG_MSG("PUT ASYNC src %p dst %p size %lu flags 0x%lx",
              src, dst, size, flags);

    return rofi_put_internal(dst, src, size, id, flags | ROFI_ASYNC);
}

/**
 * @brief ROFI Synchronous PUT
 *
 * Similar to `rofi_put()` but blocks until the transfer has completed. Users are
 * free to re-used buffers after returning from this call.
 *
 * @param[out] dst address at destiantion (output at destination, not used at source)
 * @param[in]  src address at source (input at source, not used at destination)
 * @param[in] size size of the entire buffer in bytes (no padding)
 * @param[in] id the ID of the remote node
 * @param[in] flags (dot used at this time.
 * @return 0 on success
 *
 * \b blocking: yes
 * \b thread-safe: yes
 *
 */
int rofi_iput(void *dst, void *src, size_t size, unsigned int id, unsigned long flags) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2

    if (dst == NULL || src == NULL || size == 0 || id >= rofi.desc.nodes) {
        ERR_MSG("Invalide argument.");
        return -1;
    }

    DEBUG_MSG("PUT SYNC src %p dst %p size %lu node %u flags 0x%lx",
              src, dst, size, id, flags);

    return rofi_put_internal(dst, src, size, id, flags | ROFI_SYNC);
}

/**
 * @brief ROFI Asynchronous GET
 *
 * This fucntion transfer \p size bytes starting at address \p src in the remote
 * process virtual address space \p id to the current process at address \p dst
 * asynchronously. Users are supposed to either check that the transfer has been
 * completed or issue a `rofi_wait()`. It is expected that an heap has been
 * establisehd. Buffers should not be re-used before the
 * transfer is completed.
 *
 * @param[out] dst address at destiantion (output at destination, not used at source)
 * @param[in]  src address at source (input at source, not used at destination)
 * @param[in] size size of the entire buffer in bytes (no padding)
 * @param[in] id the ID of the remote node
 * @param[in] flags (not used at this time)
 * @return 0 on success
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_get(void *dst, void *src, size_t size, unsigned int id, unsigned long flags) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2

    if (dst == NULL || src == NULL || size == 0 || id >= rofi.desc.nodes) {
        ERR_MSG("Invalide argument.");
        return -1;
    }

    DEBUG_MSG("GET src %p dst %p size %lu flags 0x%lx",
              src, dst, size, flags);

    return rofi_get_internal(dst, src, size, id, flags | ROFI_ASYNC);
}

/**
 * @brief ROFI Synchronous PUT
 *
 * Similar to `rofi_put()` but blocks until the transfer has completed. Users are
 * free to re-used buffers after returning from this call.
 *
 * @param[out] dst address at destiantion (output at destination, not used at source)
 * @param[in]  src address at source (input at source, not used at destination)
 * @param[in] size size of the entire buffer in bytes (no padding)
 * @param[in] id the ID of the remote node
 * @param[in] flags (not used at this time)
 * @return 0 on success
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_iget(void *dst, void *src, size_t size, unsigned int id, unsigned long flags) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2

    if (dst == NULL || src == NULL || size == 0 || id >= rofi.desc.nodes) {
        ERR_MSG("Invalide argument.");
        return -1;
    }

    DEBUG_MSG("GET src %p dst %p size %lu flags 0x%lx",
              src, dst, size, flags);

    return rofi_get_internal(dst, src, size, id, flags | ROFI_SYNC);
}

/**
 * @brief ROFI Synchronous SEND
 *
 * Similar to `rofi_send()` blocks until a message has been transmitted to the specified PE
 * (users should embed this information in their messages if the recieving node needs to know where a message came from).
 * Users are free to re-use buffers after returning from this call.
 *
 * @param[in] pe the ID of the remote node
 * @param[in] buf address of buffer to receive the message
 * @param[in] size size of the entire buffer in bytes (no padding)
 * @param[in] flags (not used at this time)
 * @return 0 on success
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_send(unsigned int pe, void *buf, size_t size, unsigned long flags) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2

    if (buf == NULL || size == 0 || pe >= rofi.desc.nodes) {
        ERR_MSG("Invalid argument.");
        return -1;
    }

    DEBUG_MSG("SEND pe %u buf %p size %lu flags 0x%lx",
              pe, buf, size, flags); // ROFI-H1: format matches the argument type

    return rofi_send_internal(pe, buf, size, flags);
}

/**
 * @brief ROFI Synchronous RECV
 *
 * Similar to `rofi_recv()` blocks until a message has been received from any PE (users should embed this information in their messages). Users are
 * free to re-used buffers after returning from this call.
 *
 * @param[in] buf address of buffer to receive the message
 * @param[in] size size of the entire buffer in bytes (no padding)
 * @param[in] flags (not used at this time)
 * @return 0 on success
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_recv(void *buf, size_t size, unsigned long flags) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2

    if (buf == NULL || size == 0) {
        ERR_MSG("Invalid argument.");
        return -1;
    }

    DEBUG_MSG("RECV  buf %p size %lu flags 0x%lx",
              buf, size, flags);

    return rofi_recv_internal(buf, size, flags);
}

/**
 * @brief ROFI Global Barrier
 *
 * This function blocks until all processes in the job have called `rofi_barrier()`. All
 * processes involved in the barrier will be released when the last process enters the
 * barrier.
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
void rofi_barrier(void) {
    ROFI_REQUIRE_ACTIVE(); // ROFI-R10
    /* ROFI-B2: a barrier that cannot be completed must not return as if it had: rofi_barrier has no way to report an
     * error (its void signature is part of rofi.h), and a caller that goes on past it would read data its partners never
     * wrote. So after a wait deadline ran out (here or earlier), the process is aborted with a message. Only reachable
     * with ROFI_WAIT_TIMEOUT_MS set. */
    if (rofi_transport_has_failed(&rofi)) {
        ERR_MSG("rofi_barrier called after ROFI failed on this PE (wait deadline); the barrier cannot complete. Aborting.");
        abort();
    }
    DEBUG_MSG("Process %u/%u entering barrier...", rofi.desc.nid, rofi.desc.nodes);
    /* ROFI-R17: a failed barrier was silent. rofi_barrier keeps its void signature (the Rust bindings are generated from
     * rofi.h, and a published rofisys build must keep working with lamellar), so the failure is printed here. */
    int ret = rofi_barrier_internal();
    if (ret == -FI_ETIMEDOUT) { // ROFI-B2: see above
        ERR_MSG("barrier timed out (ROFI_WAIT_TIMEOUT_MS); a partner PE has probably failed. Aborting.");
        abort();
    }
    if (ret != 0) {
        ERR_MSG("barrier failed: %d; this PE may have left it before its partners", ret);
    }
    DEBUG_MSG("Process %u/%u leaving barrier...", rofi.desc.nid, rofi.desc.nodes);
}

/**
 * @brief ROFI Memory Region allocation
 *
 * This function allocates a memory region of \p size bytes and registers it to be accessible
 * remotely from other compute nodes (RDMA). This function will block until all processes in
 * the job have also called it.
 * Multiple Memory Regions can be allocated at any given time.
 *
 * @param[in] size size of the memory region
 * @param[in] flags (not used at this time)
 * @param[out] addr initial address of the allocated memory region
 * @return 0 on success, -1 on failure
 *
 * \b blocking: yes (collective accross all PEs)
 * \b thread-safe: yes
 *
 */
int rofi_alloc(size_t size, unsigned long flags, void **addr) {
    DEBUG_MSG("ALLOC size %lu flags 0x%lx",
              size, flags);
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10: the transport may be gone (it used to be used regardless)
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2

    if (!size) {
        ERR_MSG("Invalid size (%lu)", size); // REG-ERR1: still collective, rofi_alloc_internal fails it on every PE
    }

    *addr = rofi_alloc_internal(size, flags);
    if (*addr == NULL)
        goto err;

    DEBUG_MSG("\tAllocated symmetric heap of size %lu at %p", size, *addr);
    return 0;

err:
    return -1;
}

/**
 * @brief ROFI registration of memory the caller owns
 *
 * This function registers \p size bytes at \p addr (memory the caller allocated or that is part of the program image,
 * for example its data and bss segments) so that other compute nodes can reach it with RDMA. This function will block
 * until all processes in the job have also called it, in the same order. The address may differ between processes: each
 * process passes its own, and remote addresses are translated with `rofi_get_remote_addr()`. ROFI never allocates, moves
 * or frees the memory; `rofi_release()` on \p addr only deregisters it.
 *
 * @param[in] addr start of the memory to register
 * @param[in] size size of the memory in bytes (not rounded up)
 * @param[in] flags (not used at this time)
 * @return 0 on success, -1 on failure
 *
 * \b blocking: yes (collective accross all PEs)
 * \b thread-safe: yes
 *
 */
int rofi_register_external(void *addr, size_t size, unsigned long flags) {
    DEBUG_MSG("REGISTER EXTERNAL addr %p size %lu flags 0x%lx", addr, size, flags);
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2

    // REG-ERR1: a NULL addr or 0 size is not rejected here but in rofi_register_external_internal, which still takes part
    // in the collective exchange so that every PE fails
    return rofi_register_external_internal(addr, size, flags);
}

/**
 * @brief ROFI Memory Region subset allocation
 *
 * This function allocates a memory region of \p size bytes and registers it to be accessible
 * remotely from a subset of compute nodes (RDMA). The calling PE must be in the subset, and
 * all processes in the subset call this function collectively to proceed.
 * Multiple Memory Regions can be allocated at any given time.
 *
 * @param[in] size size of the memory region
 * @param[in] flags (not used at this time)
 * @param[out] addr initial address of the allocated memory region
 * @param[in] pes the sub set of pes it was allocated on
 * @param[in] num_pes the number of pes in the sub set
 * @return 0 on success, -1 on failure
 *
 * \b blocking: yes (collective accross the subset of PEs)
 * \b thread-safe: yes
 *
 */
int rofi_sub_alloc(size_t size, unsigned long flags, void **addr, uint64_t *pes, uint64_t num_pes) {
    DEBUG_MSG("ALLOC size %lu flags 0x%lx",
              size, flags);
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2

    if (!size) {
        ERR_MSG("Invalid size (%lu)", size); // REG-ERR1: still collective, as in rofi_alloc
    }

    *addr = rofi_sub_alloc_internal(size, flags, pes, num_pes);
    if (*addr == NULL)
        goto err;

    DEBUG_MSG("\tAllocated symmetric heap of size %lu at %p", size, *addr);
    return 0;

err:
    return -1;
}

/**
 * @brief ROFI Memory Region release
 *
 * This function releases a remote-accessible memory region previously allocated through `rofi_alloc()`.
 * The function will fail if no memory region has been allocated yet.
 *
 * @param[in] addr the memory region to release
 * @return 0 on success, -1 on failure
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_release(void *addr) {
    return rofi_release_internal(addr);
}

/**
 * @brief ROFI Memory Region subset release
 *
 * This function releases a remote-accessible memory region previously allocated on a subset of pes through `rofi_sub_alloc()`.
 * The function will fail if no memory region has been allocated yet. The calling pe must exist in the subset
 *
 * @param[in] addr the memory region to release
 * @param[in] pes the sub set of pes it was allocated on
 * @param[in] num_pes the number of pes in the sub set
 * @return 0 on success, -1 on failure
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_sub_release(void *addr, uint64_t *pes, uint64_t num_pes) {
    return rofi_sub_release_internal(addr, pes, num_pes);
}

/**
 * @brief ROFI Wait
 *
 * This function blocks until outstanding remote memory operations have completed. The function is
 * meant to be used in conjuction with `rofi_put()` and `rofi_get()` API families to guarantee that
 * all transfers are completed. Note that users can employ different application-specific methods to
 * understand that a particular transfer is completed.
 *
 * Which transfers are covered (ROFI-R19): those issued by the calling thread before the call, and those issued by other
 * threads whose issue happens-before the call (the other thread synchronised with this one through a mutex or an
 * atomic). A transfer another thread issues at about the same time, with no such synchronisation, may not be covered.
 * When nothing is outstanding the call returns at once without touching the network, so it does not make progress:
 * use `rofi_flush()` to make progress without waiting for anything.
 *
 * \b blocking: yes
 * \b thread-safe: yes
 *
 */
int rofi_wait(void) {
    DEBUG_MSG("Waiting for asynchronous messages...");
    /* ROFI-R10: before rofi_init, or once rofi_finit has waited for everything and closed the transport, there is nothing
     * to wait for (the counters are gone, so waiting would dereference them) */
    if (!rofi_transport_alive()) {
        return 0;
    }
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2: checked before the R19 skip, so a failed PE never reports a clean wait
    return rofi_wait_internal();
}

/**
 * @brief Compute the virtual address corresponding to /p addr on node /p id.
 *
 * When allocating a symmetric memory region, ROFI does not require that the virutal
 * addresses be aligned. In a sense, the virtual addresses are not symmetric, only the
 * offsets are. This function maps a certain address /p addr on the current node to the
 * corresponding virtual address on the remote node /p  id.
 *
 * @return A valide virtual address on success, NULL on failure
 *
 * \b blocking: yes
 * \b thread-safe: no
 *
 */
void *rofi_get_remote_addr(void *addr, unsigned int id) {
    DEBUG_MSG("Translating address %p on node %u...", addr, id);
    return rofi_get_remote_addr_internal(addr, id);
}

/**
 * @brief Compute the local virtual address corresponding to /p addr on node /p id.
 *
 * When allocating a symmetric memory region, ROFI does not require that the virutal
 * addresses be aligned. In a sense, the virtual addresses are not symmetric, only the
 * offsets are. This function maps a certain address /p addr on the remote node /p id to the
 * corresponding virtual address on the local node .
 *
 * @return A valid virtual address on success, NULL on failure
 *
 * \b blocking: yes
 * \b thread-safe: no
 *
 */
void *rofi_get_local_addr_from_remote_addr(void *addr, unsigned int id) {
    DEBUG_MSG("Translating address %p on node %u...", addr, id); // ROFI-H1: format matches the argument type
    return rofi_get_local_addr_from_remote_addr_internal(addr, id);
}

/**
 * @brief Query support for a ROFI atomic datatype and operation
 *
 * This function queries whether the selected provider for the current ROFI
 * instantiation supports a given ROFI datatype and atomic operation pair.
 *
 * @param datatype The ROFI datatype to query
 * @param op The ROFI atomic operation to query
 * @return 0 on success, non-zero when unsupported or invalid
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_query_atomic(rofi_datatype_t datatype, rofi_atomic_op_t op) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    return rofi_query_atomic_internal(datatype, op);
}

/**
 * @brief Query support for a ROFI fetch-atomic datatype and operation
 *
 * This function queries whether the selected provider for the current ROFI
 * instantiation supports a given ROFI datatype and fetch-atomic operation pair.
 *
 * @param datatype The ROFI datatype to query
 * @param op The ROFI atomic operation to query
 * @return 0 on success, non-zero when unsupported or invalid
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_query_fetch_atomic(rofi_datatype_t datatype, rofi_atomic_op_t op) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    return rofi_query_fetch_atomic_internal(datatype, op);
}

/**
 * @brief Query support for a ROFI compare-atomic datatype and operation
 *
 * This function queries whether the selected provider for the current ROFI
 * instantiation supports a given ROFI datatype and compare-atomic operation pair.
 *
 * @param datatype The ROFI datatype to query
 * @param op The ROFI atomic operation to query
 * @return 0 on success, non-zero when unsupported or invalid
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_query_compare_atomic(rofi_datatype_t datatype, rofi_atomic_op_t op) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    return rofi_query_compare_atomic_internal(datatype, op);
}

/**
 * @brief Query support for a ROFI collective operation
 *
 * This function queries whether the selected provider for the current ROFI
 * instantiation implements a collective for the given datatype (and, for
 * allreduce, reduce and reduce_scatter, the given reduction operation).
 *
 * @param op The collective to query
 * @param datatype The ROFI datatype to query
 * @param reduce_op The reduction (a ROFI atomic op), only used by the reducing collectives
 * @return 0 when supported, non-zero when unsupported or invalid
 *
 * \b blocking: no
 * \b thread-safe: yes
 *
 */
int rofi_query_collective(rofi_collective_op_t op, rofi_datatype_t datatype, rofi_atomic_op_t reduce_op) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    return rofi_query_collective_internal(op, datatype, reduce_op);
}

/**
 * @brief Start a collective operation over a group of PEs
 *
 * Starts the collective and returns without waiting for it; poll the returned
 * request with rofi_collective_progress. Every PE of the group must start the same
 * collectives in the same order. The buffers must stay valid until the request
 * has completed.
 *
 * @param[in] op The collective
 * @param[in] pes The PEs of the group in rank order (all PEs when NULL); the caller must be one of them
 * @param[in] num_pes The number of PEs in \p pes (ignored when \p pes is NULL)
 * @param[in] root The root's rank in the group (index into \p pes), for the rooted collectives
 * @param[in] src Source buffer (unused by broadcast and barrier)
 * @param[out] dst Result buffer (for broadcast, the data in/out buffer)
 * @param[in] count Element count, as libfabric takes it: per PE for allgather, alltoall and scatter
 * @param[in] datatype The ROFI datatype of the elements
 * @param[in] reduce_op The reduction, only used by the reducing collectives
 * @param[out] req Request to pass to rofi_collective_progress
 * @return 0 on success, otherwise an error code
 *
 * \b blocking: no
 * \b thread-safe: yes
 */
int rofi_collective_post(rofi_collective_op_t op, const uint64_t *pes, uint64_t num_pes, uint64_t root, const void *src, void *dst,
                         size_t count, rofi_datatype_t datatype, rofi_atomic_op_t reduce_op, void **req) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2
    return rofi_collective_post_internal(op, pes, num_pes, root, src, dst, count, datatype, reduce_op, req);
}

/**
 * @brief Make progress on, and check, a collective started with rofi_collective_post
 *
 * @param[in] req The request from rofi_collective_post
 * @return 1 when the collective has completed (the request is then released and must not be used again), 0 while it is
 * still running, a negative error code if it failed
 *
 * \b blocking: no
 * \b thread-safe: yes
 */
int rofi_collective_progress(void *req) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    return rofi_collective_progress_internal(req);
}

/**
 * @brief Join the collective group over a set of PEs ahead of the first collective that uses it
 *
 * The first rofi_collective_post over a set of PEs joins its libfabric collective group, and the join finishes only once
 * every PE of the group has joined: that first post blocks the calling thread until then. A caller that must keep answering
 * messages on that thread (a PE with a single thread) calls this instead, at a point where every PE of the group is known
 * to be arriving (the PE's startup, or the creation of a team), so that later posts never wait for a join. Joining a group
 * that is already joined returns at once.
 *
 * @param[in] pes The PEs of the group in rank order (all PEs when NULL); the caller must be one of them
 * @param[in] num_pes The number of PEs in \p pes (ignored when \p pes is NULL)
 * @return 0 on success (including when already joined), -1 if the provider has no collectives, otherwise an error code
 *
 * \b blocking: yes (collective: every PE of the group must call it)
 * \b thread-safe: yes
 */
int rofi_collective_join(const uint64_t *pes, uint64_t num_pes) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2
    return rofi_collective_join_internal(pes, num_pes);
}

/**
 * @brief The libfabric provider this ROFI was compiled for.
 *
 * The provider is fixed at configure time (`--with-ofi-provider`), which selects the fi_info hints and the provider
 * specific code paths. Build scripts that are handed a prebuilt ROFI read it from the library without running anything:
 * exactly one of `rofi_built_for_provider_verbs` / `rofi_built_for_provider_cxi` is defined (`nm -g` shows which).
 *
 * @return "verbs" or "cxi"
 *
 * \b blocking: no
 * \b thread-safe: yes
 */
#if defined(__OFI_PROV_CXI__)
int rofi_built_for_provider_cxi(void) { return 1; }
const char *rofi_compiled_provider(void) { return "cxi"; }
#elif defined(__OFI_PROV_VERBS__)
int rofi_built_for_provider_verbs(void) { return 1; }
const char *rofi_compiled_provider(void) { return "verbs"; }
#endif

/**
 * @brief Query whether atomics are supported by the active provider.
 *
 * @return 1 when atomic operations are supported, 0 otherwise
 *
 * \b blocking: no
 * \b thread-safe: yes
 */
int rofi_has_atomics(void) {
    ROFI_REQUIRE_ACTIVE(0); // ROFI-R10
    return rofi_has_atomics_internal();
}

/**
 * @brief ROFI Atomic Operation
 *
 * Initiates an atomic operation against remote memory using the selected
 * datatype and operation.
 *
 * @param addr The remote symmetric address to update
 * @param value Pointer to the input operand buffer
 * @param count Number of datatype elements in the operand buffer
 * @param datatype The ROFI datatype for the operation
 * @param op The ROFI atomic operation to perform
 * @param id The ID of the remote node
 * @return 0 on success, otherwise a libfabric error code
 *
 * \b blocking: no
 * \b thread-safe: yes
 */
ssize_t rofi_atomic_op(void *addr, const void *value, size_t count, rofi_datatype_t datatype, rofi_atomic_op_t op,
                       unsigned int id) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2
    return rofi_atomic_op_internal(addr, value, count, datatype, op, id);
}

/**
 * @brief ROFI Atomic Fetch Operation
 *
 * Initiates an atomic fetch operation against remote memory and stores the old
 * value in \p result.
 *
 * @param addr The remote symmetric address to update
 * @param value Pointer to the input operand buffer. For read operations this may be NULL.
 * @param result Pointer to the result buffer that receives the old value
 * @param count Number of datatype elements in the operand and result buffers
 * @param datatype The ROFI datatype for the operation
 * @param op The ROFI atomic operation to perform
 * @param id The ID of the remote node
 * @return 0 on success, otherwise a libfabric error code
 *
 * \b blocking: no
 * \b thread-safe: yes
 */
ssize_t rofi_atomic_fetch(void *addr, const void *value, void *result, size_t count, rofi_datatype_t datatype,
                          rofi_atomic_op_t op, unsigned int id) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2
    return rofi_atomic_fetch_internal(addr, value, result, count, datatype, op, id);
}

/**
 * @brief ROFI Compare Atomic Operation
 *
 * Initiates a compare-and-update atomic operation against remote memory and
 * stores the old value in \p result.
 *
 * @param addr The remote symmetric address to update
 * @param value Pointer to the input operand buffer
 * @param compare Pointer to the compare buffer
 * @param result Pointer to the result buffer that receives the old value
 * @param count Number of datatype elements in the operand, compare, and result buffers
 * @param datatype The ROFI datatype for the operation
 * @param op The ROFI atomic operation to perform
 * @param id The ID of the remote node
 * @return 0 on success, otherwise a libfabric error code
 *
 * \b blocking: no
 * \b thread-safe: yes
 */
ssize_t rofi_compare_atomic(void *addr, const void *value, const void *compare, void *result, size_t count,
                            rofi_datatype_t datatype, rofi_atomic_op_t op, unsigned int id) {
    ROFI_REQUIRE_ACTIVE(-1); // ROFI-R10
    ROFI_REQUIRE_LIVE(-FI_ETIMEDOUT); // ROFI-B2
    return rofi_compare_atomic_internal(addr, value, compare, result, count, datatype, op, id);
}