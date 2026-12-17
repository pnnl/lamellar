/*
 * Error-path tests for ROFI, driven by the fault-injection shim (libfi_inject.so, see fi_inject.c) or, for the multi-PE
 * cases, by real failures. Only the public rofi.h API is used, plus mr_get to complete the self-exchange on one PE
 * (see self_key), so the same source builds against the ROFI trees before and after the fixes.
 *
 *   fi_tests <test>        run one test; run-local.sh / the Slurm scripts set the injection rules for it
 *
 * The runtime tests arm the shim after rofi_init and the allocation (ROFI_FI_DEFER=1), so selectors count from there.
 *
 * Every test prints one "RESULT: <word> ..." line. Exit status: 0 when the library reported the injected error as an
 * error (or, for the control tests, carried on correctly), 1 when the error was lost or the result was wrong, 2 for a
 * setup failure. A hang shows up as the harness's timeout (124) and a crash as a signal.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <inttypes.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdarg.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <rdma/fabric.h>
#include <rdma/fi_rma.h>

#include <rofi.h>

#ifndef ROFI_SYNC
#define ROFI_SYNC 0x2 /* rofi_internal.h: wait for the transfer before returning */
#endif

/* The head of ROFI's rofi_mr_desc (src/include/mr.h), the same in every tree tested. */
struct mr_head {
    void *start;
    size_t size;
    unsigned int mode;
    struct fid_mr *fid;
    struct fi_context2 ctx;
    uint64_t mr_key;
    void *mr_desc;
    struct fi_rma_iov *iov;
};
extern void *mr_get(void *transport, const void *addr);
extern char rofi; /* ROFI's transport global; only its address is used */

#define REGION 4096
static int (*stat_fn)(const char *);

static int fi_stat(const char *what) {
    if (!stat_fn) stat_fn = (int (*)(const char *))dlsym(RTLD_DEFAULT, "rofi_fi_inject_stat");
    return stat_fn ? stat_fn(what) : -1;
}

static void result(const char *fmt, ...) __attribute__((format(printf, 1, 2)));
static void result(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    printf("RESULT: ");
    vprintf(fmt, ap);
    printf("\n");
    fflush(stdout);
    va_end(ap);
}

/* On one PE rofi_alloc does not exchange anything, so the region has no key for PE 0 and every put/get is refused
 * before it reaches libfabric. Fill in what the exchange would have produced for this PE. */
static int self_key(void *buf) {
    struct mr_head *el = (struct mr_head *)mr_get(&rofi, buf);
    if (el == NULL) return -1;
    if (el->iov[0].key == 0) {
        el->iov[0].key = el->mr_key ? el->mr_key : 1;
        el->iov[0].addr = (uint64_t)(uintptr_t)el->start;
    }
    return 0;
}

static void *setup(void) {
    if (rofi_init(NULL, NULL) != 0) {
        result("SETUP rofi_init failed");
        exit(2);
    }
    void *buf = NULL;
    if (rofi_alloc(REGION, 0, &buf) != 0 || buf == NULL) {
        result("SETUP rofi_alloc failed");
        exit(2);
    }
    if (rofi_get_size() == 1 && self_key(buf) != 0) {
        result("SETUP mr_get failed");
        exit(2);
    }
    /* the injection rules count calls from here (ROFI_FI_DEFER=1), so the calls rofi_init made do not count */
    void (*arm)(void) = (void (*)(void))dlsym(RTLD_DEFAULT, "rofi_fi_inject_arm");
    if (arm) arm();
    return buf;
}

static double now_s(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec + (double)ts.tv_nsec * 1e-9;
}

#define ETIMEDOUT_RET (-110) /* -FI_ETIMEDOUT: ROFI-B2, what ROFI returns once a wait deadline ran out */

/* ---------- single PE ---------- */

/* B2: a put that never completes (shim `lose`, as an operation to a dead peer) and a wait deadline
 * (ROFI_WAIT_TIMEOUT_MS, set by the harness). rofi_wait must return -FI_ETIMEDOUT after about the deadline, and ROFI must
 * then refuse every call that communicates with the same code, and rofi_finit must return -1 without hanging. Without
 * the variable the wait hangs, as before (the harness's timeout). */
static int t_lost_wait(void) {
    char *buf = setup();
    uint64_t v = 42;
    double t0 = now_s();
    int p = rofi_put(buf, &v, sizeof(v), 0, 0);
    int w = rofi_wait();
    double dt = now_s() - t0;
    int p2 = rofi_put(buf, &v, sizeof(v), 0, 0);
    int f = rofi_flush();
    int w2 = rofi_wait();
    int fin = rofi_finit();
    int ok = p == 0 && w == ETIMEDOUT_RET && p2 == ETIMEDOUT_RET && f == ETIMEDOUT_RET && w2 == ETIMEDOUT_RET && fin == -1;
    result("%s put=%d wait=%d after=%.1fs then: put=%d flush=%d wait=%d finit=%d", w == ETIMEDOUT_RET ? "TIMED-OUT" : "NO-TIMEOUT",
           p, w, dt, p2, f, w2, fin);
    return ok ? 0 : 1;
}

/* B2: a blocking get that never completes returns -FI_ETIMEDOUT itself. */
static int t_lost_get_sync(void) {
    char *buf = setup();
    char local[64];
    double t0 = now_s();
    int g = rofi_get(local, buf, sizeof(local), 0, ROFI_SYNC);
    result("%s get=%d after=%.1fs", g == ETIMEDOUT_RET ? "TIMED-OUT" : "NO-TIMEOUT", g, now_s() - t0);
    _exit(g == ETIMEDOUT_RET ? 0 : 1);
}

/* B2, the other side: a slow but live peer. 8 puts complete one by one, 500 ms apart (shim `late=500`), so the wait
 * takes about 4 s, twice the deadline the harness sets (2000 ms); since an operation completes well within every
 * deadline interval, the wait must succeed. */
static int t_slow_peer(void) {
    char *buf = setup();
    uint64_t v = 3;
    int bad = 0;
    double t0 = now_s();
    for (int i = 0; i < 8; i++) bad += rofi_put(buf + 8 * i, &v, sizeof(v), 0, 0) != 0;
    int w = rofi_wait();
    double dt = now_s() - t0;
    result("%s wait=%d after=%.1fs failed-posts=%d", w == 0 && !bad ? "COMPLETED" : "FAILED", w, dt, bad);
    rofi_finit();
    return w == 0 && !bad ? 0 : 1;
}

/* R8 / R16: a failing init step (rule set by the harness) must make rofi_init return an error, and ROFI must then
 * refuse calls (R10) instead of crashing. */
static int t_init_fail(void) {
    int ret = rofi_init(NULL, NULL);
    if (ret == 0) {
        result("INIT-SUCCEEDED rofi_init returned 0 although an init step failed");
        return 1;
    }
    char x = 0;
    int pret = rofi_put(&x, &x, 1, 0, ROFI_SYNC);
    result("INIT-ERROR rofi_init=%d, rofi_put after it=%d", ret, pret);
    return 0;
}

/* R1: a get whose post fails (not with EAGAIN) must return an error and leave the lock free for the next call. */
static int t_get_error_then_call(void) {
    char *buf = setup();
    char local[64];
    int ret = rofi_get(local, buf, sizeof(local), 0, ROFI_SYNC);
    fprintf(stderr, "rofi_get returned %d; next: rofi_flush and rofi_put\n", ret);
    int fret = rofi_flush();
    int pret = rofi_put(buf, local, 8, 0, ROFI_SYNC);
    result("%s get=%d flush=%d put=%d", ret != 0 ? "ERROR-RETURNED" : "ERROR-LOST", ret, fret, pret);
    rofi_finit();
    return ret != 0 && pret == 0 ? 0 : 1;
}

/* R3 / R9: an operation that completes in error (counter error count grows, success count does not) must make the
 * wait return an error instead of waiting for a success that never comes. */
static int t_put_drop_wait(void) {
    char *buf = setup();
    uint64_t v = 42;
    int ret = rofi_put(buf, &v, sizeof(v), 0, 0);
    fprintf(stderr, "rofi_put returned %d; now rofi_wait\n", ret);
    int wret = rofi_wait();
    result("%s put=%d wait=%d", wret != 0 ? "ERROR-RETURNED" : "ERROR-LOST", ret, wret);
    _exit(wret != 0 ? 0 : 1); /* rofi_finit waits again */
}

static int t_get_drop_sync(void) {
    char *buf = setup();
    char local[64];
    int ret = rofi_get(local, buf, sizeof(local), 0, ROFI_SYNC);
    result("%s get=%d", ret != 0 ? "ERROR-RETURNED" : "ERROR-LOST", ret);
    _exit(ret != 0 ? 0 : 1);
}

static int t_send_drop(void) {
    (void)setup();
    char msg[16] = "x";
    int ret = rofi_send(0, msg, sizeof(msg), 0);
    result("%s send=%d", ret != 0 ? "ERROR-RETURNED" : "ERROR-LOST", ret);
    _exit(ret != 0 ? 0 : 1);
}

/* R4: an error entry on the CQ, read while a later post is retried after EAGAIN, must be reported, not dropped. */
static int t_cqerr_lost(void) {
    char *buf = setup();
    uint64_t v = 1;
    int r1 = rofi_put(buf, &v, sizeof(v), 0, 0); /* "posted"; completes in error with a CQ entry */
    int r2 = rofi_put(buf + 8, &v, sizeof(v), 0, 0); /* EAGAIN once: the retry path reads the CQ */
    int consumed = fi_stat("cqerr_consumed");
    const char *w = r2 != 0 ? "ERROR-RETURNED" : (consumed > 0 ? "ERROR-LOST" : "NOT-READ");
    result("%s put1=%d put2=%d cq-error-entries-read=%d", w, r1, r2, consumed);
    _exit(r2 != 0 ? 0 : 1);
}

/* R12: one progress call must drain every pending CQ error entry. */
static int t_cq_drain(void) {
    char *buf = setup();
    uint64_t v = 1;
    for (int i = 0; i < 3; i++) (void)rofi_put(buf + 8 * i, &v, sizeof(v), 0, 0);
    int fret = rofi_flush();
    int consumed = fi_stat("cqerr_consumed");
    result("%s queued=%d drained-by-one-flush=%d flush=%d", consumed == 3 ? "DRAINED" : "PARTIAL", fi_stat("cqerr_queued"),
           consumed, fret);
    _exit(consumed == 3 && fret != 0 ? 0 : 1);
}

/* L2: a put that runs past the end of its region must be refused locally (the rules fake every post, so nothing reaches
 * the NIC either way; the shim counts the posts). */
static int t_put_out_of_window(void) {
    char *buf = setup();
    char src[64] = {0};
    int ret = rofi_put(buf + REGION - 8, src, sizeof(src), 0, ROFI_SYNC);
    int posts = fi_stat("calls:fi_inject_write") + fi_stat("calls:fi_write");
    result("%s put=%d posts=%d", ret != 0 && posts == 0 ? "REJECTED" : "POSTED", ret, posts);
    _exit(ret != 0 && posts == 0 ? 0 : 1);
}

/* L2: a PE id beyond the job must be refused. rofi_put checks it at the API in every tree; the address translation
 * (rofi_get_remote_addr, used by Lamellar for every remote address) indexed the per-PE key table with it unchecked. */
static int t_put_bad_pe(void) {
    char *buf = setup();
    char src[8] = {0};
    int ret = rofi_put(buf, src, sizeof(src), 1000, ROFI_SYNC);
    void *ra = rofi_get_remote_addr(buf, 1000);
    int posts = fi_stat("calls:fi_inject_write") + fi_stat("calls:fi_write");
    int ok = ret != 0 && posts == 0 && ra == NULL;
    result("%s put=%d posts=%d remote_addr=%p", ok ? "REJECTED" : "TRANSLATED", ret, posts, ra);
    _exit(ok ? 0 : 1);
}

/* L3: a collective join over a PE id beyond the job must be refused. */
static int t_coll_join_bad_pe(void) {
    (void)setup();
    uint64_t pes[1] = {1000};
    int ret = rofi_collective_join(pes, 1);
    result("%s join=%d", ret != 0 ? "REJECTED" : "ACCEPTED", ret);
    _exit(ret != 0 ? 0 : 1);
}

/* Control: long EAGAIN storms on puts and gets must be retried until the post goes through. */
static int t_eagain_storm(void) {
    char *buf = setup();
    uint64_t v = 7;
    char local[64];
    int bad = 0;
    for (int i = 0; i < 50; i++) bad += rofi_put(buf, &v, sizeof(v), 0, 0) != 0;
    bad += rofi_wait() != 0;
    for (int i = 0; i < 50; i++) bad += rofi_get(local, buf, sizeof(local), 0, ROFI_SYNC) != 0;
    result("%s failed-calls=%d injected-posts=%d", bad ? "FAILED" : "RETRIED", bad,
           fi_stat("inj:fi_inject_write") + fi_stat("inj:fi_read"));
    rofi_finit();
    return bad ? 1 : 0;
}

/* Control: an atomic whose post fails returns the error and does not leave the lock held. */
static int t_atomic_error(void) {
    char *buf = setup();
    uint64_t v = 1;
    ssize_t ret = rofi_atomic_op(buf, &v, 1, ROFI_DATATYPE_UINT64, ROFI_ATOMIC_OP_SUM, 0);
    int fret = rofi_flush();
    result("%s atomic=%zd flush=%d", ret != 0 ? "ERROR-RETURNED" : "ERROR-LOST", ret, fret);
    rofi_finit();
    return ret != 0 ? 0 : 1;
}

/* Control, and the workload for the TSan build: threads issuing every kind of call at once. On one PE the rules fake
 * every post, so only ROFI's own concurrency is exercised (nothing is written by the NIC). On several PEs each PE targets
 * the next one for real, and allocations (collective, so the order must match on every PE) are left out. */
#define MT_THREADS 4
#define MT_ITERS 200
static char *mt_buf;
static _Atomic int mt_bad;
static void *mt_worker(void *arg) {
    int id = (int)(intptr_t)arg;
    char local[64];
    uint64_t v = (uint64_t)id, old = 0;
    unsigned pe = (rofi_get_id() + 1) % rofi_get_size();
    for (int i = 0; i < MT_ITERS; i++) {
        char *slot = mt_buf + 64 * id;
        mt_bad += rofi_put(slot, &v, sizeof(v), pe, 0) != 0;
        mt_bad += rofi_get(local, slot, sizeof(local), pe, ROFI_SYNC) != 0;
        mt_bad += rofi_atomic_op(slot + 8, &v, 1, ROFI_DATATYPE_UINT64, ROFI_ATOMIC_OP_SUM, pe) != 0;
        mt_bad += rofi_atomic_fetch(slot + 16, &v, &old, 1, ROFI_DATATYPE_UINT64, ROFI_ATOMIC_OP_SUM, pe) != 0;
        mt_bad += rofi_wait() != 0;
        (void)rofi_flush();
        if (i % 20 == 0) {
            if (rofi_get_size() == 1) {
                void *r = NULL;
                mt_bad += rofi_alloc(REGION, 0, &r) != 0;
                if (r) mt_bad += rofi_release(r) != 0;
            }
            rofi_barrier();
        }
    }
    return NULL;
}
static int t_mt_stress(void) {
    mt_buf = setup();
    pthread_t th[MT_THREADS];
    for (int i = 0; i < MT_THREADS; i++) pthread_create(&th[i], NULL, mt_worker, (void *)(intptr_t)i);
    for (int i = 0; i < MT_THREADS; i++) pthread_join(th[i], NULL);
    rofi_barrier();
    result("PE %u %s threads=%d iterations=%d failed-calls=%d", rofi_get_id(), mt_bad ? "FAILED" : "COMPLETED", MT_THREADS, MT_ITERS,
           (int)mt_bad);
    rofi_finit();
    return mt_bad ? 1 : 0;
}

/* ---------- multi-PE (Slurm) ---------- */

/* R2: PE 1 gets a CQ error while it waits in the barrier (rule set for rank 1 only). The barrier must return, and the
 * next call on PE 1 must not deadlock on the transport lock. */
static int t_mp_barrier_cqerr(void) {
    (void)setup();
    unsigned me = rofi_get_id();
    if (me == 0) sleep(2); /* so that PE 1 is in the barrier's wait loop (not its first progress call) when it fails */
    rofi_barrier();
    fprintf(stderr, "PE %u: barrier returned; now rofi_flush\n", me);
    int fret = rofi_flush();
    result("PE %u BARRIER-RETURNED flush=%d", me, fret);
    _exit(0);
}

/* R3 / R4 / R12 / B2: PE 1 is killed after the allocation; the others keep putting and getting. An operation that
 * libfabric completes in error must come back as an error (ERROR-RETURNED; R3/R4/R12). Gets and fetch-atomics in flight
 * to the dead peer may never complete or report an error, and a get-counter wait then never ends: ROFI-B2. Without a
 * wait deadline a HANG here is B2, not a regression of R3. With ROFI_WAIT_TIMEOUT_MS set (mp_killed_peer_deadline),
 * every survivor must return -FI_ETIMEDOUT within about the deadline (ERROR-RETURNED with -110), and rofi_finit must
 * then return -1 without hanging on the dead peer. */
static int t_mp_killed_peer(void) {
    char *buf = setup();
    unsigned me = rofi_get_id();
    rofi_barrier();
    if (me == 1) {
        sleep(1);
        result("PE 1 EXITING");
        kill(getpid(), SIGKILL);
    }
    sleep(3);
    uint64_t v = 5;
    char local[64];
    double t0 = now_s();
    for (int i = 0; i < 1000; i++) {
        int p = rofi_put(buf, &v, sizeof(v), 1, 0);
        int w = rofi_wait();
        int g = rofi_get(local, buf, sizeof(local), 1, ROFI_SYNC);
        if (p || w || g) {
            double dt = now_s() - t0;
            int fin = (p == ETIMEDOUT_RET || w == ETIMEDOUT_RET || g == ETIMEDOUT_RET) ? rofi_finit() : 0;
            result("PE %u ERROR-RETURNED iteration=%d put=%d wait=%d get=%d after=%.1fs finit=%d", me, i, p, w, g, dt, fin);
            _exit(0);
        }
    }
    result("PE %u NO-ERROR after 1000 iterations", me);
    _exit(1);
}

/* B2: PE 1 is killed; the others enter rofi_barrier. With ROFI_WAIT_TIMEOUT_MS set the barrier cannot complete and
 * cannot return an error (void), so ROFI aborts the process within about the deadline (SIGABRT, rc 134 from srun's
 * point of view). A return from the barrier is a failure. */
static int t_mp_killed_peer_barrier(void) {
    (void)setup();
    unsigned me = rofi_get_id();
    rofi_barrier();
    if (me == 1) {
        sleep(1);
        result("PE 1 EXITING");
        kill(getpid(), SIGKILL);
    }
    sleep(3);
    double t0 = now_s();
    fprintf(stderr, "PE %u: entering the barrier with PE 1 dead\n", me);
    rofi_barrier();
    result("PE %u BARRIER-RETURNED after=%.1fs", me, now_s() - t0);
    _exit(1);
}

/* L2 for real: an out-of-window put must fail locally on PE 0, and PE 1 must not see a remote access error. */
static int t_mp_out_of_window(void) {
    char *buf = setup();
    unsigned me = rofi_get_id();
    int ret = 0;
    if (me == 0) {
        char src[64] = {0};
        ret = rofi_put(buf + REGION - 8, src, sizeof(src), 1, ROFI_SYNC);
        int gret = rofi_get(src, buf + REGION - 8, sizeof(src), 1, ROFI_SYNC); /* and a get past the end */
        uint64_t v = 9;
        int ok = rofi_put(buf, &v, sizeof(v), 1, ROFI_SYNC); /* the connection must still work */
        int ok2 = rofi_get(src, buf, sizeof(v), 1, ROFI_SYNC);
        result("PE 0 %s bad-put=%d bad-get=%d next-put=%d next-get=%d", ret != 0 && gret != 0 ? "REJECTED" : "POSTED", ret,
               gret, ok, ok2);
        if (gret == 0) ret = 0;
    }
    rofi_barrier();
    rofi_finit();
    return me == 0 && ret == 0 ? 1 : 0;
}

/* L3: sub-allocations over a PE set that does not contain this PE, or that names a PE beyond the job, must fail. */
static int t_mp_sub_alloc_bad(void) {
    (void)setup();
    unsigned me = rofi_get_id();
    void *a = NULL, *b = NULL;
    uint64_t bad_range[2] = {0, 1000};
    uint64_t not_me[1] = {me == 0 ? 1 : 0};
    int r1 = rofi_sub_alloc(REGION, 0, &a, bad_range, 2);
    int r2 = rofi_sub_alloc(REGION, 0, &b, not_me, 1);
    result("PE %u %s out-of-range=%d not-a-member=%d", me, r1 != 0 && r2 != 0 ? "REJECTED" : "ACCEPTED", r1, r2);
    rofi_barrier();
    rofi_finit();
    return r1 != 0 && r2 != 0 ? 0 : 1;
}

/* R7: overlapping sub-team allocations, {0,1} then {1,2}, then the world, several rounds, on 3 or more PEs. On the manual
 * MR exchange (used when the provider has no FI_COLLECTIVE) one process-wide barrier counter used to be shared by every
 * team, so after a {0,1} exchange PE 1's count differed from PE 2's and the {1,2} exchange hung or read a stale key.
 * Each member then puts its id into every other member's copy of the region and checks what it received. */
static int t_mp_sub_alloc_overlap(void) {
    (void)setup();
    unsigned me = rofi_get_id(), n = rofi_get_size();
    if (n < 3) {
        result("PE %u SKIPPED needs 3 PEs (%u)", me, n);
        rofi_finit();
        return 0;
    }
    int bad = 0;
    uint64_t t01[2] = {0, 1}, t12[2] = {1, 2};
    for (int round = 0; round < 4; round++) {
        struct { uint64_t *pes; uint64_t num; } teams[3] = {{t01, 2}, {t12, 2}, {NULL, n}};
        for (int t = 0; t < 3; t++) {
            uint64_t world[64];
            uint64_t *pes = teams[t].pes;
            uint64_t num = teams[t].num;
            if (pes == NULL) {
                for (unsigned i = 0; i < n && i < 64; i++) world[i] = i;
                pes = world;
            }
            int member = 0;
            for (uint64_t i = 0; i < num; i++) member |= pes[i] == me;
            if (!member) continue;
            uint64_t *r = NULL;
            int a = t == 2 ? rofi_alloc(REGION, 0, (void **)&r) : rofi_sub_alloc(REGION, 0, (void **)&r, pes, num);
            if (a != 0 || r == NULL) {
                result("PE %u FAILED alloc team=%d round=%d ret=%d", me, t, round, a);
                _exit(1);
            }
            memset(r, 0, REGION);
            /* each member writes (round, team, own id) into slot [own id] of every other member's region */
            uint64_t v = ((uint64_t)round << 32) | ((uint64_t)t << 16) | me;
            void *tmp = NULL;
            /* order the memsets before any put: one more allocation over the same team is a team-wide barrier */
            if (t == 2) rofi_barrier();
            else if (rofi_sub_alloc(64, 0, &tmp, pes, num) == 0) rofi_sub_release(tmp, pes, num);
            for (uint64_t i = 0; i < num; i++) {
                if (pes[i] == me) continue;
                bad += rofi_put(&r[me], &v, sizeof(v), (unsigned)pes[i], ROFI_SYNC) != 0;
            }
            if (t == 2) rofi_barrier();
            else if (rofi_sub_alloc(64, 0, &tmp, pes, num) == 0) rofi_sub_release(tmp, pes, num);
            for (uint64_t i = 0; i < num; i++) {
                uint64_t p = pes[i];
                if (p == me) continue;
                uint64_t want = ((uint64_t)round << 32) | ((uint64_t)t << 16) | p;
                if (r[p] != want) {
                    fprintf(stderr, "PE %u team %d round %d: slot %" PRIu64 " = 0x%" PRIx64 ", want 0x%" PRIx64 "\n", me, t, round, p,
                            r[p], want);
                    bad++;
                }
            }
            if (t == 2) {
                rofi_barrier();
                bad += rofi_release(r) != 0;
            }
            else {
                if (rofi_sub_alloc(64, 0, &tmp, pes, num) == 0) rofi_sub_release(tmp, pes, num);
                bad += rofi_sub_release(r, pes, num) != 0;
            }
        }
    }
    rofi_barrier();
    result("PE %u %s rounds=4 teams={0,1},{1,2},world errors=%d", me, bad ? "FAILED" : "COMPLETED", bad);
    rofi_finit();
    return bad ? 1 : 0;
}

static const struct {
    const char *name;
    int (*fn)(void);
} tests[] = {
    {"init_fail", t_init_fail},
    {"get_error_then_call", t_get_error_then_call},
    {"put_drop_wait", t_put_drop_wait},
    {"get_drop_sync", t_get_drop_sync},
    {"send_drop", t_send_drop},
    {"cqerr_lost", t_cqerr_lost},
    {"cq_drain", t_cq_drain},
    {"put_out_of_window", t_put_out_of_window},
    {"put_bad_pe", t_put_bad_pe},
    {"coll_join_bad_pe", t_coll_join_bad_pe},
    {"eagain_storm", t_eagain_storm},
    {"atomic_error", t_atomic_error},
    {"mt_stress", t_mt_stress},
    {"mp_barrier_cqerr", t_mp_barrier_cqerr},
    {"mp_killed_peer", t_mp_killed_peer},
    {"mp_killed_peer_barrier", t_mp_killed_peer_barrier},
    {"mp_sub_alloc_overlap", t_mp_sub_alloc_overlap},
    {"lost_wait", t_lost_wait},
    {"lost_get_sync", t_lost_get_sync},
    {"slow_peer", t_slow_peer},
    {"mp_out_of_window", t_mp_out_of_window},
    {"mp_sub_alloc_bad", t_mp_sub_alloc_bad},
};

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IOLBF, 0);
    if (argc != 2) {
        fprintf(stderr, "usage: %s <test>\n", argv[0]);
        return 2;
    }
    for (size_t i = 0; i < sizeof(tests) / sizeof(tests[0]); i++) {
        if (strcmp(argv[1], tests[i].name) == 0) return tests[i].fn();
    }
    fprintf(stderr, "unknown test %s\n", argv[1]);
    return 2;
}
