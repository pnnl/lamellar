/*
 * Goblint driver for ROFI (see run-goblint.sh and rofi/ROFI.md, "Further static analysis").
 *
 * rofi_init once, then worker threads that loop over the data path (put/get/iput/iget, flush/wait, atomics, send/recv,
 * remote-address queries, collectives) on one shared allocation, and one control thread that loops over the calls
 * that change ROFI's tables (alloc/sub_alloc/release, barrier, collective join), then rofi_finit after joining them.
 * Two workers run the same function from two pthread_create sites, so worker/worker races are in scope; the threads are
 * not created in a loop because Goblint cannot then tell that the loop of joins joined them all, and every access in
 * rofi_finit would be reported as racing with the workers.
 *
 * Whether a call happens, its arguments and the number of iterations are nondeterministic, so every interleaving of
 * the API is in scope. Collective calls (alloc, release, barrier) from several threads at once are outside ROFI's
 * contract, so only the control thread makes them.
 *
 * For triage, -DGOB_CASE=<n> fixes the worker's choice to case n and -DGOB_CTRL=<n> the control thread's (-1: the
 * control thread makes no calls), so a warning can be traced to one API call.
 */
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>

#include <rofi.h>

extern int __VERIFIER_nondet_int(void);

#define LEN 64

static void *shared_buf;       /* the allocation the workers use; set before the threads start */
static uint64_t pes[2] = {0, 1};

#ifdef GOB_CASE
#define WORKER_CASE() (GOB_CASE)
#else
#define WORKER_CASE() __VERIFIER_nondet_int()
#endif
#ifdef GOB_CTRL
#define CONTROL_CASE() (GOB_CTRL)
#else
#define CONTROL_CASE() __VERIFIER_nondet_int()
#endif

static unsigned pe(void) { return __VERIFIER_nondet_int() ? 1u : 0u; }

static void *worker(void *arg) {
    (void)arg;
    char local[LEN];
    uint64_t v = 1, r = 0, cmp = 0;
    while (__VERIFIER_nondet_int()) {
        char *rbuf = (char *)shared_buf + (__VERIFIER_nondet_int() ? 0 : LEN);
        switch (WORKER_CASE()) {
            case 0: rofi_put(rbuf, local, LEN, pe(), 0); break;
            case 1: rofi_get(local, rbuf, LEN, pe(), 0); break;
            case 2: rofi_iput(rbuf, local, LEN, pe(), 0); break;
            case 3: rofi_iget(local, rbuf, LEN, pe(), 0); break;
            case 4: rofi_flush(); break;
            case 5: rofi_wait(); break;
            case 6: rofi_atomic_op(rbuf, &v, 1, ROFI_DATATYPE_UINT64, ROFI_ATOMIC_OP_SUM, pe()); break;
            case 7: rofi_atomic_fetch(rbuf, &v, &r, 1, ROFI_DATATYPE_UINT64, ROFI_ATOMIC_OP_SUM, pe()); break;
            case 8: rofi_compare_atomic(rbuf, &v, &cmp, &r, 1, ROFI_DATATYPE_UINT64, ROFI_ATOMIC_OP_CSWAP, pe()); break;
            case 9: rofi_send(pe(), local, LEN, 0); break;
            case 10: rofi_recv(local, LEN, 0); break;
            case 11: (void)rofi_get_remote_addr(rbuf, pe()); break;
            case 12: (void)rofi_get_local_addr_from_remote_addr(rbuf, pe()); break;
            case 13: (void)rofi_query_atomic(ROFI_DATATYPE_UINT64, ROFI_ATOMIC_OP_SUM); break;
            case 14: (void)rofi_query_collective(ROFI_COLLECTIVE_ALLREDUCE, ROFI_DATATYPE_UINT64, ROFI_ATOMIC_OP_SUM); break;
            case 15: {
                void *req = NULL;
                if (rofi_collective_post(ROFI_COLLECTIVE_ALLREDUCE, pes, 2, 0, &v, &r, sizeof(v), ROFI_DATATYPE_UINT64,
                                         ROFI_ATOMIC_OP_SUM, &req) == 0 && req != NULL) {
                    while (rofi_collective_progress(req) == 1 && __VERIFIER_nondet_int()) {}
                }
                break;
            }
            default: (void)rofi_get_size(); (void)rofi_get_id(); (void)rofi_get_inject_size(); break;
        }
    }
    return NULL;
}

static void *control(void *arg) {
    (void)arg;
    while (__VERIFIER_nondet_int()) {
        void *p = NULL;
        switch (CONTROL_CASE()) {
            case -1: break;
            case 0:
                if (rofi_alloc(LEN, 0, &p) == 0) rofi_release(p);
                break;
            case 1:
                if (rofi_sub_alloc(LEN, 0, &p, pes, 2) == 0) rofi_sub_release(p, pes, 2);
                break;
            case 2: rofi_barrier(); break;
            case 3: rofi_collective_join(pes, 2); break;
            default: {
                static char ext[LEN];
                rofi_register_external(ext, LEN, 0);
                break;
            }
        }
    }
    return NULL;
}

int main(void) {
    pthread_t w0, w1, c;
    if (rofi_init(NULL, NULL) != 0) return 1;
    if (rofi_alloc(2 * LEN, 0, &shared_buf) != 0) {
        rofi_finit();
        return 1;
    }
    pthread_create(&w0, NULL, worker, NULL);
    pthread_create(&w1, NULL, worker, NULL);
    pthread_create(&c, NULL, control, NULL);
    pthread_join(w0, NULL);
    pthread_join(w1, NULL);
    pthread_join(c, NULL);
    rofi_release(shared_buf);
    return rofi_finit();
}
