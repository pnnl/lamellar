/*
 * LD_PRELOAD fault injector for the libfabric calls ROFI makes.
 *
 * Almost every libfabric data-path call (fi_read, fi_write, fi_inject_write, the atomics, fi_send/fi_recv,
 * fi_cq_read/readerr, fi_cntr_read/readerr/wait, fi_av_insert, fi_endpoint, fi_cq_open, ...) is a static inline in
 * the libfabric headers that calls through a function-pointer table hanging off the object (ep->rma->read,
 * cq->ops->readerr, ...). Those are compiled into ROFI and cannot be preloaded, and `ld --wrap` cannot reach them either.
 * Only a few entry points are real exported symbols: fi_getinfo and fi_fabric among them. So this library
 * interposes those two, and from fi_fabric on replaces the ops-table pointer of every object ROFI opens (fabric,
 * domain, endpoint, counters, completion queue, address vector) with a private copy whose entries count the calls,
 * inject the configured failures and otherwise forward to the provider. The provider's objects and tables are
 * untouched, and objects a provider opens for itself (rxm's verbs core objects) are not wrapped or counted, so the
 * provider's internal calls are not affected. ROFI must link libfabric as a shared library.
 *
 * Configuration (environment):
 *   ROFI_FI_FAIL   comma-separated rules  <function>:<selector>:<action>; the first rule whose function and selector
 *                  match a call decides it.
 *       function   fi_getinfo fi_fabric fi_domain fi_endpoint fi_cq_open fi_cntr_open fi_av_open fi_av_insert
 *                  fi_read fi_write fi_inject_write fi_atomic fi_fetch_atomic fi_compare_atomic fi_send fi_recv
 *                  fi_cq_read fi_cq_readerr fi_cntr_read fi_cntr_readerr fi_cntr_wait fi_query_collective
 *       selector   N (the Nth call, from 1), N-M, N+ (the Nth and every later call), * (every call),
 *                  pX (each call with probability X, 0 < X <= 1; seed ROFI_FI_SEED)
 *       action     a negative libfabric error code, as a number or a name (-FI_EAGAIN, -FI_EIO, -FI_ENODATA, ...):
 *                  the call returns it without reaching the provider.
 *                  For operations (read/write/inject/atomics/send/recv) also:
 *                    fake   pretend the operation was posted and completed (the bound counter's success count grows)
 *                    drop   pretend it was posted and completed in error (the counter's error count grows); with
 *                           selective completion that is all the provider reports for a failed operation
 *                    cqerr  as drop, plus an error entry on the completion queue (err EIO; cqerr=EACCES etc.)
 *                    lose   pretend it was posted, and never complete it (no counter moves, no CQ entry): what a get
 *                           or fetch-atomic in flight to a dead peer does on verbs (ROFI-B2, the wait deadline)
 *                    late=MS  pretend it was posted, and complete it successfully MS milliseconds after the previous
 *                           late operation completes (or after its own post, if none is pending): a slow but live
 *                           peer whose operations complete one by one (ROFI-B2)
 *                  For fi_cq_read: cqerr queues an error entry and returns -FI_EAVAIL.
 *                  For fi_av_insert: short (insert one address fewer than asked).
 *   ROFI_FI_RANKS  comma-separated ranks the rules apply to (PMI_RANK, PMIX_RANK, SLURM_PROCID, ...); default all
 *   ROFI_FI_LOG    1: print every injection and a summary at exit to stderr
 *   ROFI_FI_DEFER  1: the rules stay off until the program calls rofi_fi_inject_arm() (found with dlsym), which also
 *                  restarts the call counts; so a test can skip the calls rofi_init makes
 *
 * rofi_fi_inject_stat("calls:fi_read"), ("inj:fi_read"), ("cqerr_queued"), ("cqerr_consumed") return the counts to a
 * test that looks the function up with dlsym.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <rdma/fabric.h>
#include <rdma/fi_atomic.h>
#include <rdma/fi_cm.h>
#include <rdma/fi_collective.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_endpoint.h>
#include <rdma/fi_eq.h>
#include <rdma/fi_errno.h>
#include <rdma/fi_rma.h>

#ifndef container_of
#define container_of(ptr, type, field) ((type *)((char *)(ptr) - offsetof(type, field)))
#endif

enum fn {
    F_GETINFO, F_FABRIC, F_DOMAIN, F_ENDPOINT, F_CQ_OPEN, F_CNTR_OPEN, F_AV_OPEN, F_AV_INSERT,
    F_READ, F_WRITE, F_INJECT_WRITE, F_ATOMIC, F_FETCH_ATOMIC, F_COMPARE_ATOMIC, F_SEND, F_RECV,
    F_CQ_READ, F_CQ_READERR, F_CNTR_READ, F_CNTR_READERR, F_CNTR_WAIT, F_QUERY_COLLECTIVE, F_N
};
static const char *fn_name[F_N] = {
    "fi_getinfo", "fi_fabric", "fi_domain", "fi_endpoint", "fi_cq_open", "fi_cntr_open", "fi_av_open", "fi_av_insert",
    "fi_read", "fi_write", "fi_inject_write", "fi_atomic", "fi_fetch_atomic", "fi_compare_atomic", "fi_send", "fi_recv",
    "fi_cq_read", "fi_cq_readerr", "fi_cntr_read", "fi_cntr_readerr", "fi_cntr_wait", "fi_query_collective"};

enum act_kind { A_NONE, A_ERR, A_FAKE, A_DROP, A_CQERR, A_SHORT, A_LOSE, A_LATE };
enum sel_kind { S_RANGE, S_PROB };
struct rule {
    enum fn fn;
    enum sel_kind sel;
    uint64_t lo, hi; // S_RANGE: calls lo..hi (1-based), hi == UINT64_MAX for N+ and *
    double p;
    enum act_kind act;
    int code; // A_ERR: the (negative) return value; A_CQERR: the positive err of the entry
};
#define MAX_RULES 32
static struct rule rules[MAX_RULES];
static int nrules;
static int active = 1; // 0 when ROFI_FI_RANKS excludes this rank
static _Atomic int armed = 1; // 0 until rofi_fi_inject_arm() when ROFI_FI_DEFER is set
static int logging;
static _Atomic uint64_t calls[F_N], injected[F_N];
static _Atomic uint64_t cqerr_queued, cqerr_consumed;
static unsigned int seed = 12345;
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
// > 0 while the shim itself calls into the provider: nested calls through the wrapped tables pass straight through
static __thread int depth;

/* ---------- configuration ---------- */

static const struct { const char *name; int code; } errnames[] = {
    {"FI_EAGAIN", FI_EAGAIN}, {"FI_EIO", FI_EIO}, {"FI_ENODATA", FI_ENODATA}, {"FI_EINVAL", FI_EINVAL},
    {"FI_EAVAIL", FI_EAVAIL}, {"FI_ENOMEM", FI_ENOMEM}, {"FI_ETIMEDOUT", FI_ETIMEDOUT}, {"FI_ENOSYS", FI_ENOSYS},
    {"FI_ECONNREFUSED", FI_ECONNREFUSED}, {"FI_EACCES", FI_EACCES}, {"FI_ENOENT", FI_ENOENT}, {"FI_EOTHER", FI_EOTHER},
    {"FI_ECANCELED", FI_ECANCELED}, {"FI_EBUSY", FI_EBUSY}, {"FI_ENOSPC", FI_ENOSPC}, {"FI_EREMOTEIO", FI_EREMOTEIO},
    {"EIO", EIO}, {"EACCES", EACCES}, {"EINVAL", EINVAL}, {"ECONNRESET", ECONNRESET}, {"ETIMEDOUT", ETIMEDOUT},
};

static int parse_code(const char *s, int *out) {
    int neg = 0;
    if (*s == '-') { neg = 1; s++; }
    char *end;
    long v = strtol(s, &end, 0);
    if (end != s && *end == '\0') { *out = neg ? -(int)v : (int)v; return 0; }
    for (size_t i = 0; i < sizeof(errnames) / sizeof(errnames[0]); i++) {
        if (strcmp(s, errnames[i].name) == 0) { *out = neg ? -errnames[i].code : errnames[i].code; return 0; }
    }
    return -1;
}

static void die_cfg(const char *what, const char *tok) {
    fprintf(stderr, "[fi-inject] bad ROFI_FI_FAIL %s: '%s'\n", what, tok);
    exit(98);
}

static int my_rank(void) {
    const char *vars[] = {"PMI_RANK", "PMIX_RANK", "SLURM_PROCID", "OMPI_COMM_WORLD_RANK", "PMI_ID"};
    for (size_t i = 0; i < sizeof(vars) / sizeof(vars[0]); i++) {
        const char *v = getenv(vars[i]);
        if (v && *v) return atoi(v);
    }
    return 0;
}

__attribute__((constructor)) static void fi_inject_init(void) {
    const char *l = getenv("ROFI_FI_LOG");
    logging = l && *l && strcmp(l, "0") != 0;
    const char *df = getenv("ROFI_FI_DEFER");
    if (df && *df && strcmp(df, "0") != 0) armed = 0;
    const char *sd = getenv("ROFI_FI_SEED");
    if (sd) seed = (unsigned int)strtoul(sd, NULL, 0);
    const char *ranks = getenv("ROFI_FI_RANKS");
    if (ranks && *ranks) {
        int me = my_rank();
        active = 0;
        char *copy = strdup(ranks), *save = NULL;
        for (char *t = strtok_r(copy, ",", &save); t; t = strtok_r(NULL, ",", &save)) {
            if (atoi(t) == me) active = 1;
        }
        free(copy);
    }
    const char *cfg = getenv("ROFI_FI_FAIL");
    if (!cfg || !*cfg) return;
    char *copy = strdup(cfg), *save = NULL;
    for (char *tok = strtok_r(copy, ",", &save); tok; tok = strtok_r(NULL, ",", &save)) {
        if (nrules == MAX_RULES) die_cfg("rule count", tok);
        struct rule *r = &rules[nrules];
        char *c1 = strchr(tok, ':');
        char *c2 = c1 ? strchr(c1 + 1, ':') : NULL;
        if (!c1 || !c2) die_cfg("rule", tok);
        *c1 = *c2 = '\0';
        const char *fname = tok, *sel = c1 + 1, *act = c2 + 1;
        int found = 0;
        for (int i = 0; i < F_N; i++) {
            if (strcmp(fname, fn_name[i]) == 0) { r->fn = (enum fn)i; found = 1; }
        }
        if (!found) die_cfg("function", fname);
        if (strcmp(sel, "*") == 0) { r->sel = S_RANGE; r->lo = 1; r->hi = UINT64_MAX; }
        else if (sel[0] == 'p') { r->sel = S_PROB; r->p = atof(sel + 1); if (r->p <= 0 || r->p > 1) die_cfg("probability", sel); }
        else {
            char *end;
            r->sel = S_RANGE;
            r->lo = strtoull(sel, &end, 10);
            if (end == sel || r->lo == 0) die_cfg("selector", sel);
            if (*end == '\0') r->hi = r->lo;
            else if (*end == '+' && end[1] == '\0') r->hi = UINT64_MAX;
            else if (*end == '-') { r->hi = strtoull(end + 1, NULL, 10); if (r->hi < r->lo) die_cfg("selector", sel); }
            else die_cfg("selector", sel);
        }
        if (strcmp(act, "fake") == 0) r->act = A_FAKE;
        else if (strcmp(act, "drop") == 0) r->act = A_DROP;
        else if (strcmp(act, "lose") == 0) r->act = A_LOSE;
        else if (strncmp(act, "late=", 5) == 0) {
            r->act = A_LATE;
            r->code = atoi(act + 5);
            if (r->code <= 0) die_cfg("late milliseconds", act);
        }
        else if (strncmp(act, "cqerr", 5) == 0) {
            r->act = A_CQERR;
            r->code = EIO;
            if (act[5] == '=' && parse_code(act + 6, &r->code)) die_cfg("cqerr code", act);
            if (r->code < 0) r->code = -r->code;
        }
        else if (strcmp(act, "short") == 0) r->act = A_SHORT;
        else { r->act = A_ERR; if (parse_code(act, &r->code)) die_cfg("action", act); }
        nrules++;
    }
    free(copy);
    if (logging) fprintf(stderr, "[fi-inject] %d rule(s), %s on rank %d\n", nrules, active ? "active" : "inactive", my_rank());
}

__attribute__((destructor)) static void fi_inject_fini(void) {
    if (!logging) return;
    fprintf(stderr, "[fi-inject] summary:");
    for (int i = 0; i < F_N; i++) {
        if (calls[i]) fprintf(stderr, " %s=%llu/%llu", fn_name[i], (unsigned long long)injected[i], (unsigned long long)calls[i]);
    }
    fprintf(stderr, " cqerr_queued=%llu cqerr_consumed=%llu\n", (unsigned long long)cqerr_queued,
            (unsigned long long)cqerr_consumed);
}

void rofi_fi_inject_arm(void) {
    for (int i = 0; i < F_N; i++) {
        calls[i] = 0;
        injected[i] = 0;
    }
    armed = 1;
    if (logging) fprintf(stderr, "[fi-inject] armed\n");
}

int rofi_fi_inject_stat(const char *what) {
    if (strcmp(what, "cqerr_queued") == 0) return (int)cqerr_queued;
    if (strcmp(what, "cqerr_consumed") == 0) return (int)cqerr_consumed;
    for (int i = 0; i < F_N; i++) {
        if (strncmp(what, "calls:", 6) == 0 && strcmp(what + 6, fn_name[i]) == 0) return (int)calls[i];
        if (strncmp(what, "inj:", 4) == 0 && strcmp(what + 4, fn_name[i]) == 0) return (int)injected[i];
    }
    return -1;
}

/* Counts the call and returns the rule that applies to it, or NULL. */
static const struct rule *decide(enum fn f) {
    uint64_t n = atomic_fetch_add(&calls[f], 1) + 1;
    if (!active || !armed) return NULL;
    for (int i = 0; i < nrules; i++) {
        const struct rule *r = &rules[i];
        if (r->fn != f) continue;
        int hit;
        if (r->sel == S_PROB) {
            pthread_mutex_lock(&mu);
            hit = (double)rand_r(&seed) / RAND_MAX < r->p;
            pthread_mutex_unlock(&mu);
        }
        else {
            hit = n >= r->lo && n <= r->hi;
        }
        if (hit) {
            atomic_fetch_add(&injected[f], 1);
            if (logging) fprintf(stderr, "[fi-inject] %s call %llu: injected (action %d code %d)\n", fn_name[f], (unsigned long long)n, r->act, r->code);
            return r;
        }
    }
    return NULL;
}

/* ---------- per-object state ---------- */

#define MAX_CNTRS 16
struct cntr_state {
    struct fid_cntr *cntr;
    struct fi_ops_cntr *real;
    struct fi_ops_cntr mine;
    uint64_t bind_flags; // FI_WRITE / FI_READ / FI_SEND / FI_RECV it is bound for
    _Atomic uint64_t fake_succ, fake_err;
    uint64_t late_last_due; // A_LATE: when the last late operation on this counter completes (ns, CLOCK_MONOTONIC)
    uint64_t late_due[64];  // A_LATE: completion times of the late operations not yet counted, in order
    int late_n;
};
static struct cntr_state cntrs[MAX_CNTRS];
static int ncntrs;

#define MAX_CQS 4
#define CQERR_MAX 1024
struct cq_state {
    struct fid_cq *cq;
    struct fi_ops_cq *real;
    struct fi_ops_cq mine;
};
static struct cq_state cqs[MAX_CQS];
static int ncqs;
static struct fi_cq_err_entry cqerr_q[CQERR_MAX]; // one queue: ROFI opens a single CQ
static int cqerr_head, cqerr_len;

struct ep_state {
    struct fid_ep *ep;
    struct fi_ops *real_fid;
    struct fi_ops mine_fid;
    struct fi_ops_rma *real_rma;
    struct fi_ops_rma mine_rma;
    struct fi_ops_atomic *real_atomic;
    struct fi_ops_atomic mine_atomic;
    struct fi_ops_msg *real_msg;
    struct fi_ops_msg mine_msg;
};
#define MAX_EPS 4
static struct ep_state eps[MAX_EPS];
static int neps;

struct dom_state {
    struct fid_domain *dom;
    struct fi_ops_domain *real;
    struct fi_ops_domain mine;
};
#define MAX_DOMS 4
static struct dom_state doms[MAX_DOMS];
static int ndoms;

struct av_state {
    struct fid_av *av;
    struct fi_ops_av *real;
    struct fi_ops_av mine;
};
#define MAX_AVS 4
static struct av_state avs[MAX_AVS];
static int navs;

struct fab_state {
    struct fid_fabric *fab;
    struct fi_ops_fabric *real;
    struct fi_ops_fabric mine;
};
#define MAX_FABS 4
static struct fab_state fabs[MAX_FABS];
static int nfabs;

static struct cntr_state *cntr_of(struct fid_cntr *c) {
    for (int i = 0; i < ncntrs; i++) if (cntrs[i].cntr == c) return &cntrs[i];
    return NULL;
}
static struct cntr_state *cntr_bound(uint64_t flag) {
    for (int i = 0; i < ncntrs; i++) if (cntrs[i].bind_flags & flag) return &cntrs[i];
    return NULL;
}
static struct cq_state *cq_of(struct fid_cq *c) {
    for (int i = 0; i < ncqs; i++) if (cqs[i].cq == c) return &cqs[i];
    return NULL;
}
static struct ep_state *ep_of(struct fid_ep *e) {
    for (int i = 0; i < neps; i++) if (eps[i].ep == e) return &eps[i];
    return NULL;
}
static struct dom_state *dom_of(struct fid_domain *d) {
    for (int i = 0; i < ndoms; i++) if (doms[i].dom == d) return &doms[i];
    return NULL;
}
static struct av_state *av_of(struct fid_av *a) {
    for (int i = 0; i < navs; i++) if (avs[i].av == a) return &avs[i];
    return NULL;
}
static struct fab_state *fab_of(struct fid_fabric *f) {
    for (int i = 0; i < nfabs; i++) if (fabs[i].fab == f) return &fabs[i];
    return NULL;
}
/* Copies at most what both the provider's table (its `size`) and ours hold. */
#define COPY_OPS(dst, src) memcpy(&(dst), (src), (src)->size < sizeof(dst) ? (src)->size : sizeof(dst))

/* The outcome of an operation that a rule turned into fake/drop/cqerr: the counter it is bound to moves, and for cqerr
 * an error entry is queued. Returns the value the post returns (0). */
static ssize_t complete_fake(const struct rule *r, uint64_t cntr_flag, uint64_t cq_flags, void *context, size_t len) {
    struct cntr_state *cs = cntr_bound(cntr_flag);
    if (r->act == A_FAKE) {
        if (cs) atomic_fetch_add(&cs->fake_succ, 1);
        return 0;
    }
    if (cs) atomic_fetch_add(&cs->fake_err, 1);
    if (r->act == A_CQERR) {
        pthread_mutex_lock(&mu);
        if (cqerr_len < CQERR_MAX) {
            struct fi_cq_err_entry *e = &cqerr_q[(cqerr_head + cqerr_len) % CQERR_MAX];
            memset(e, 0, sizeof(*e));
            e->op_context = context;
            e->flags = cq_flags;
            e->len = len;
            e->err = r->code;
            cqerr_len++;
            atomic_fetch_add(&cqerr_queued, 1);
        }
        pthread_mutex_unlock(&mu);
    }
    return 0;
}

/* A post through the wrapped table: decide, then either inject or forward. */
#define OP_WRAP(F, CNTR_FLAG, CQ_FLAGS, LEN, CTX, CALL)                       \
    do {                                                                       \
        if (depth) return CALL;                                                \
        const struct rule *r = decide(F);                                      \
        if (r) {                                                               \
            if (r->act == A_ERR) return r->code;                               \
            if (r->act == A_LOSE) return 0;                                    \
            if (r->act == A_LATE) return complete_late(r, CNTR_FLAG);         \
            if (r->act == A_FAKE || r->act == A_DROP || r->act == A_CQERR)     \
                return complete_fake(r, CNTR_FLAG, CQ_FLAGS, CTX, LEN);        \
        }                                                                      \
        depth++;                                                               \
        ssize_t rv_ = CALL;                                                    \
        depth--;                                                               \
        return rv_;                                                            \
    } while (0)

/* ---------- counters ---------- */

static uint64_t mono_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}
/* A_LATE: moves the late operations that are due into the counter's fake success count. */
static void late_settle(struct cntr_state *cs) {
    pthread_mutex_lock(&mu);
    uint64_t now = mono_ns();
    int k = 0;
    while (k < cs->late_n && cs->late_due[k] <= now) k++;
    if (k) {
        memmove(cs->late_due, cs->late_due + k, (size_t)(cs->late_n - k) * sizeof(uint64_t));
        cs->late_n -= k;
        atomic_fetch_add(&cs->fake_succ, (uint64_t)k);
    }
    pthread_mutex_unlock(&mu);
}
static ssize_t complete_late(const struct rule *r, uint64_t cntr_flag) {
    struct cntr_state *cs = cntr_bound(cntr_flag);
    if (!cs) return 0;
    pthread_mutex_lock(&mu);
    uint64_t now = mono_ns(), base = cs->late_n ? cs->late_last_due : now;
    if (cs->late_n < 64) {
        cs->late_last_due = base + (uint64_t)r->code * 1000000ULL;
        cs->late_due[cs->late_n++] = cs->late_last_due;
    }
    pthread_mutex_unlock(&mu);
    return 0;
}

static uint64_t w_cntr_read(struct fid_cntr *c) {
    struct cntr_state *cs = cntr_of(c);
    if (depth || !cs) return cs ? cs->real->read(c) : 0;
    late_settle(cs);
    (void)decide(F_CNTR_READ);
    depth++;
    uint64_t v = cs->real->read(c);
    depth--;
    return v + cs->fake_succ;
}
static uint64_t w_cntr_readerr(struct fid_cntr *c) {
    struct cntr_state *cs = cntr_of(c);
    if (depth || !cs) return cs ? cs->real->readerr(c) : 0;
    (void)decide(F_CNTR_READERR);
    depth++;
    uint64_t v = cs->real->readerr(c);
    depth--;
    return v + cs->fake_err;
}
static int w_cntr_wait(struct fid_cntr *c, uint64_t threshold, int timeout) {
    struct cntr_state *cs = cntr_of(c);
    if (depth || !cs) return cs->real->wait(c, threshold, timeout);
    const struct rule *r = decide(F_CNTR_WAIT);
    if (r && r->act == A_ERR) return r->code;
    uint64_t fs = cs->fake_succ;
    depth++;
    uint64_t real_now = cs->real->read(c);
    int rv;
    if (real_now + fs >= threshold) rv = 0;
    else rv = cs->real->wait(c, threshold - fs, timeout); // faked completions never reach the provider
    depth--;
    return rv;
}

/* ---------- completion queue ---------- */

static ssize_t w_cq_read(struct fid_cq *c, void *buf, size_t count) {
    struct cq_state *qs = cq_of(c);
    if (depth || !qs) return qs->real->read(c, buf, count);
    const struct rule *r = decide(F_CQ_READ);
    if (r && r->act == A_ERR) return r->code;
    if (r && r->act == A_CQERR) {
        struct rule tmp = *r;
        complete_fake(&tmp, 0, FI_RMA, NULL, 0);
    }
    pthread_mutex_lock(&mu);
    int pending = cqerr_len;
    pthread_mutex_unlock(&mu);
    if (pending) return -FI_EAVAIL; // libfabric: an error entry is waiting for fi_cq_readerr
    depth++;
    ssize_t rv = qs->real->read(c, buf, count);
    depth--;
    return rv;
}
static ssize_t w_cq_readerr(struct fid_cq *c, struct fi_cq_err_entry *buf, uint64_t flags) {
    struct cq_state *qs = cq_of(c);
    if (depth || !qs) return qs->real->readerr(c, buf, flags);
    const struct rule *r = decide(F_CQ_READERR);
    if (r && r->act == A_ERR) return r->code;
    pthread_mutex_lock(&mu);
    if (cqerr_len) {
        *buf = cqerr_q[cqerr_head];
        cqerr_head = (cqerr_head + 1) % CQERR_MAX;
        cqerr_len--;
        atomic_fetch_add(&cqerr_consumed, 1);
        pthread_mutex_unlock(&mu);
        return 1;
    }
    pthread_mutex_unlock(&mu);
    depth++;
    ssize_t rv = qs->real->readerr(c, buf, flags);
    depth--;
    return rv;
}

/* ---------- endpoint ---------- */

static int w_ep_bind(struct fid *fid, struct fid *bfid, uint64_t flags) {
    struct ep_state *es = ep_of(container_of(fid, struct fid_ep, fid));
    if (bfid->fclass == FI_CLASS_CNTR) {
        struct cntr_state *cs = cntr_of(container_of(bfid, struct fid_cntr, fid));
        if (cs) cs->bind_flags |= flags;
    }
    return es->real_fid->bind(fid, bfid, flags);
}

static ssize_t w_read(struct fid_ep *ep, void *buf, size_t len, void *desc, fi_addr_t src, uint64_t addr, uint64_t key, void *ctx) {
    struct ep_state *es = ep_of(ep);
    OP_WRAP(F_READ, FI_READ, FI_RMA | FI_READ, len, ctx, es->real_rma->read(ep, buf, len, desc, src, addr, key, ctx));
}
static ssize_t w_write(struct fid_ep *ep, const void *buf, size_t len, void *desc, fi_addr_t dest, uint64_t addr, uint64_t key, void *ctx) {
    struct ep_state *es = ep_of(ep);
    OP_WRAP(F_WRITE, FI_WRITE, FI_RMA | FI_WRITE, len, ctx, es->real_rma->write(ep, buf, len, desc, dest, addr, key, ctx));
}
static ssize_t w_inject(struct fid_ep *ep, const void *buf, size_t len, fi_addr_t dest, uint64_t addr, uint64_t key) {
    struct ep_state *es = ep_of(ep);
    OP_WRAP(F_INJECT_WRITE, FI_WRITE, FI_RMA | FI_WRITE, len, NULL, es->real_rma->inject(ep, buf, len, dest, addr, key));
}
static ssize_t w_atomic(struct fid_ep *ep, const void *buf, size_t count, void *desc, fi_addr_t dest, uint64_t addr, uint64_t key,
                        enum fi_datatype dt, enum fi_op op, void *ctx) {
    struct ep_state *es = ep_of(ep);
    OP_WRAP(F_ATOMIC, FI_WRITE, FI_ATOMIC | FI_WRITE, count, ctx, es->real_atomic->write(ep, buf, count, desc, dest, addr, key, dt, op, ctx));
}
static ssize_t w_fetch_atomic(struct fid_ep *ep, const void *buf, size_t count, void *desc, void *result, void *result_desc,
                              fi_addr_t dest, uint64_t addr, uint64_t key, enum fi_datatype dt, enum fi_op op, void *ctx) {
    struct ep_state *es = ep_of(ep);
    OP_WRAP(F_FETCH_ATOMIC, FI_READ, FI_ATOMIC | FI_READ, count, ctx,
            es->real_atomic->readwrite(ep, buf, count, desc, result, result_desc, dest, addr, key, dt, op, ctx));
}
static ssize_t w_compare_atomic(struct fid_ep *ep, const void *buf, size_t count, void *desc, const void *compare, void *compare_desc,
                                void *result, void *result_desc, fi_addr_t dest, uint64_t addr, uint64_t key, enum fi_datatype dt,
                                enum fi_op op, void *ctx) {
    struct ep_state *es = ep_of(ep);
    OP_WRAP(F_COMPARE_ATOMIC, FI_READ, FI_ATOMIC | FI_READ, count, ctx,
            es->real_atomic->compwrite(ep, buf, count, desc, compare, compare_desc, result, result_desc, dest, addr, key, dt, op, ctx));
}
static ssize_t w_send(struct fid_ep *ep, const void *buf, size_t len, void *desc, fi_addr_t dest, void *ctx) {
    struct ep_state *es = ep_of(ep);
    OP_WRAP(F_SEND, FI_SEND, FI_MSG | FI_SEND, len, ctx, es->real_msg->send(ep, buf, len, desc, dest, ctx));
}
static ssize_t w_recv(struct fid_ep *ep, void *buf, size_t len, void *desc, fi_addr_t src, void *ctx) {
    struct ep_state *es = ep_of(ep);
    OP_WRAP(F_RECV, FI_RECV, FI_MSG | FI_RECV, len, ctx, es->real_msg->recv(ep, buf, len, desc, src, ctx));
}

/* ---------- address vector ---------- */

static int w_av_insert(struct fid_av *av, const void *addr, size_t count, fi_addr_t *fi_addr, uint64_t flags, void *ctx) {
    struct av_state *as = av_of(av);
    if (depth) return as->real->insert(av, addr, count, fi_addr, flags, ctx);
    const struct rule *r = decide(F_AV_INSERT);
    if (r && r->act == A_ERR) return r->code;
    if (r && r->act == A_SHORT && count > 0) count--;
    depth++;
    int rv = as->real->insert(av, addr, count, fi_addr, flags, ctx);
    depth--;
    return rv;
}

/* ---------- domain ---------- */

#define OPEN_PRE(F)                                   \
    const struct rule *r = depth ? NULL : decide(F);  \
    if (r && r->act == A_ERR) return r->code;

static int w_cntr_open(struct fid_domain *d, struct fi_cntr_attr *attr, struct fid_cntr **cntr, void *ctx) {
    struct dom_state *ds = dom_of(d);
    OPEN_PRE(F_CNTR_OPEN);
    int nested = depth > 0;
    depth++;
    int rv = ds->real->cntr_open(d, attr, cntr, ctx);
    depth--;
    if (rv == 0 && !nested && ncntrs < MAX_CNTRS) {
        struct cntr_state *cs = &cntrs[ncntrs++];
        cs->cntr = *cntr;
        cs->real = (*cntr)->ops;
        COPY_OPS(cs->mine, cs->real);
        cs->mine.read = w_cntr_read;
        cs->mine.readerr = w_cntr_readerr;
        cs->mine.wait = w_cntr_wait;
        (*cntr)->ops = &cs->mine;
    }
    return rv;
}
static int w_cq_open(struct fid_domain *d, struct fi_cq_attr *attr, struct fid_cq **cq, void *ctx) {
    struct dom_state *ds = dom_of(d);
    OPEN_PRE(F_CQ_OPEN);
    int nested = depth > 0;
    depth++;
    int rv = ds->real->cq_open(d, attr, cq, ctx);
    depth--;
    if (rv == 0 && !nested && ncqs < MAX_CQS) {
        struct cq_state *qs = &cqs[ncqs++];
        qs->cq = *cq;
        qs->real = (*cq)->ops;
        COPY_OPS(qs->mine, qs->real);
        qs->mine.read = w_cq_read;
        qs->mine.readerr = w_cq_readerr;
        (*cq)->ops = &qs->mine;
    }
    return rv;
}
static int w_av_open(struct fid_domain *d, struct fi_av_attr *attr, struct fid_av **av, void *ctx) {
    struct dom_state *ds = dom_of(d);
    OPEN_PRE(F_AV_OPEN);
    int nested = depth > 0;
    depth++;
    int rv = ds->real->av_open(d, attr, av, ctx);
    depth--;
    if (rv == 0 && !nested && navs < MAX_AVS) {
        struct av_state *as = &avs[navs++];
        as->av = *av;
        as->real = (*av)->ops;
        COPY_OPS(as->mine, as->real);
        as->mine.insert = w_av_insert;
        (*av)->ops = &as->mine;
    }
    return rv;
}
static int w_endpoint(struct fid_domain *d, struct fi_info *info, struct fid_ep **ep, void *ctx) {
    struct dom_state *ds = dom_of(d);
    OPEN_PRE(F_ENDPOINT);
    int nested = depth > 0;
    depth++;
    int rv = ds->real->endpoint(d, info, ep, ctx);
    depth--;
    if (rv == 0 && !nested && neps < MAX_EPS) {
        struct ep_state *es = &eps[neps++];
        struct fid_ep *e = *ep;
        es->ep = e;
        es->real_fid = e->fid.ops;
        COPY_OPS(es->mine_fid, es->real_fid);
        es->mine_fid.bind = w_ep_bind;
        e->fid.ops = &es->mine_fid;
        if (e->rma) {
            es->real_rma = e->rma;
            COPY_OPS(es->mine_rma, es->real_rma);
            es->mine_rma.read = w_read;
            es->mine_rma.write = w_write;
            es->mine_rma.inject = w_inject;
            e->rma = &es->mine_rma;
        }
        if (e->atomic) {
            es->real_atomic = e->atomic;
            COPY_OPS(es->mine_atomic, es->real_atomic);
            es->mine_atomic.write = w_atomic;
            es->mine_atomic.readwrite = w_fetch_atomic;
            es->mine_atomic.compwrite = w_compare_atomic;
            e->atomic = &es->mine_atomic;
        }
        if (e->msg) {
            es->real_msg = e->msg;
            COPY_OPS(es->mine_msg, es->real_msg);
            es->mine_msg.send = w_send;
            es->mine_msg.recv = w_recv;
            e->msg = &es->mine_msg;
        }
    }
    return rv;
}
static int w_query_collective(struct fid_domain *d, enum fi_collective_op coll, struct fi_collective_attr *attr, uint64_t flags) {
    struct dom_state *ds = dom_of(d);
    OPEN_PRE(F_QUERY_COLLECTIVE);
    return ds->real->query_collective(d, coll, attr, flags);
}

static void wrap_domain(struct fid_domain *d) {
    if (ndoms == MAX_DOMS) return;
    struct dom_state *ds = &doms[ndoms++];
    ds->dom = d;
    ds->real = d->ops;
    COPY_OPS(ds->mine, ds->real);
    ds->mine.cntr_open = w_cntr_open;
    ds->mine.cq_open = w_cq_open;
    ds->mine.av_open = w_av_open;
    ds->mine.endpoint = w_endpoint;
    if (ds->real->size >= offsetof(struct fi_ops_domain, query_collective) + sizeof(void *) && ds->real->query_collective)
        ds->mine.query_collective = w_query_collective;
    d->ops = &ds->mine;
}

/* ---------- fabric ---------- */

static int w_domain(struct fid_fabric *f, struct fi_info *info, struct fid_domain **dom, void *ctx) {
    struct fab_state *fs = fab_of(f);
    OPEN_PRE(F_DOMAIN);
    int nested = depth > 0;
    depth++;
    int rv = fs->real->domain(f, info, dom, ctx);
    depth--;
    if (rv == 0 && !nested) wrap_domain(*dom);
    return rv;
}
static int w_domain2(struct fid_fabric *f, struct fi_info *info, struct fid_domain **dom, uint64_t flags, void *ctx) {
    struct fab_state *fs = fab_of(f);
    OPEN_PRE(F_DOMAIN);
    int nested = depth > 0;
    depth++;
    int rv = fs->real->domain2(f, info, dom, flags, ctx);
    depth--;
    if (rv == 0 && !nested) wrap_domain(*dom);
    return rv;
}

/* libfabric versions its symbols, and a plain dlsym(RTLD_NEXT) can return an old-ABI compatibility version (which
 * calls fi_getinfo again, i.e. this wrapper, forever). Ask for the current default versions first. */
static void *real_sym(const char *name, const char *const *versions) {
    for (; *versions; versions++) {
        void *p = dlvsym(RTLD_NEXT, name, *versions);
        if (p) return p;
    }
    return dlsym(RTLD_NEXT, name);
}

typedef int (*fabric_fn)(struct fi_fabric_attr *, struct fid_fabric **, void *);
typedef int (*getinfo_fn)(uint32_t, const char *, const char *, uint64_t, const struct fi_info *, struct fi_info **);

int fi_fabric(struct fi_fabric_attr *attr, struct fid_fabric **fabric, void *context) {
    static fabric_fn real;
    static const char *const v[] = {"FABRIC_1.1", NULL};
    if (!real) real = (fabric_fn)real_sym("fi_fabric", v);
    OPEN_PRE(F_FABRIC);
    int nested = depth > 0;
    depth++;
    int rv = real(attr, fabric, context);
    depth--;
    if (rv == 0 && !nested && nfabs < MAX_FABS) {
        struct fab_state *fs = &fabs[nfabs++];
        fs->fab = *fabric;
        fs->real = (*fabric)->ops;
        COPY_OPS(fs->mine, fs->real);
        fs->mine.domain = w_domain;
        if (fs->real->size >= offsetof(struct fi_ops_fabric, domain2) + sizeof(void *) && fs->real->domain2)
            fs->mine.domain2 = w_domain2;
        (*fabric)->ops = &fs->mine;
    }
    return rv;
}

int fi_getinfo(uint32_t version, const char *node, const char *service, uint64_t flags, const struct fi_info *hints,
               struct fi_info **info) {
    static getinfo_fn real;
    static const char *const v[] = {"FABRIC_1.10", "FABRIC_1.9", "FABRIC_1.8", "FABRIC_1.7", "FABRIC_1.3", NULL};
    if (!real) real = (getinfo_fn)real_sym("fi_getinfo", v);
    if (depth) return real(version, node, service, flags, hints, info); // a provider looking up its core provider
    const struct rule *r = decide(F_GETINFO);
    if (r && r->act == A_ERR) {
        if (info) *info = NULL;
        return r->code;
    }
    depth++;
    int rv = real(version, node, service, flags, hints, info);
    depth--;
    return rv;
}
