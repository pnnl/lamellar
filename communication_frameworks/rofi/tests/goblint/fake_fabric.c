/*
 * A model of the libfabric provider for Goblint (see run-goblint.sh): the exported entry points ROFI calls
 * (fi_getinfo, fi_dupinfo, fi_freeinfo, fi_fabric, fi_strerror) and one object of each kind, whose ops tables hold
 * small functions. With these the static inlines of the libfabric headers (fi_read is ep->rma->read, ...) resolve to
 * known code, so Goblint sees ROFI's own threads, locks and shared state instead of calls through unknown pointers.
 *
 * Results are nondeterministic (__VERIFIER_nondet_int) wherever ROFI branches on them, so both the success and the
 * error paths are analysed. The queues report one completion, nothing, or a nondeterministic error.
 *
 * FI_THREAD_DOMAIN (what ROFI asks for on verbs) leaves serialising every call on a domain's objects to the
 * application. The model states that contract: each such call updates `m_domain_calls` (DOMAIN_CALL()), so any two
 * calls that ROFI can make concurrently without a common lock show up as a Goblint race on that variable.
 */
#include <stdlib.h>
#include <string.h>

#include <rdma/fabric.h>
#include <rdma/fi_atomic.h>
#include <rdma/fi_cm.h>
#include <rdma/fi_collective.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_endpoint.h>
#include <rdma/fi_eq.h>
#include <rdma/fi_errno.h>
#include <rdma/fi_rma.h>

extern int __VERIFIER_nondet_int(void);

static unsigned long m_domain_calls; /* see FI_THREAD_DOMAIN above */
#define DOMAIN_CALL() (m_domain_calls++)

/* 0, or one of the errors ROFI handles (EAGAIN, EAVAIL, a hard error) */
static int nd_ret(void) {
    switch (__VERIFIER_nondet_int()) {
        case 0: return 0;
        case 1: return -FI_EAGAIN;
        case 2: return -FI_EAVAIL;
        default: return -FI_EIO;
    }
}

/* ---------- fi_info ---------- */

void fi_freeinfo(struct fi_info *info);

struct fi_info *fi_dupinfo(const struct fi_info *info) {
    struct fi_info *n = calloc(1, sizeof(*n));
    if (!n) return NULL;
    n->tx_attr = calloc(1, sizeof(*n->tx_attr));
    n->rx_attr = calloc(1, sizeof(*n->rx_attr));
    n->ep_attr = calloc(1, sizeof(*n->ep_attr));
    n->domain_attr = calloc(1, sizeof(*n->domain_attr));
    n->fabric_attr = calloc(1, sizeof(*n->fabric_attr));
    n->nic = NULL;
    /* like libfabric: all of it or NULL */
    if (!n->tx_attr || !n->rx_attr || !n->ep_attr || !n->domain_attr || !n->fabric_attr) {
        fi_freeinfo(n);
        return NULL;
    }
    if (info) {
        n->caps = info->caps;
        n->mode = info->mode;
    }
    return n;
}

void fi_freeinfo(struct fi_info *info) {
    while (info) {
        struct fi_info *next = info->next;
        if (info->fabric_attr) {
            free(info->fabric_attr->prov_name);
            free(info->fabric_attr->name);
        }
        if (info->domain_attr) free(info->domain_attr->name);
        free(info->tx_attr);
        free(info->rx_attr);
        free(info->ep_attr);
        free(info->domain_attr);
        free(info->fabric_attr);
        free(info);
        info = next;
    }
}

int fi_getinfo(uint32_t version, const char *node, const char *service, uint64_t flags, const struct fi_info *hints,
               struct fi_info **info) {
    (void)version; (void)node; (void)service; (void)flags;
    if (__VERIFIER_nondet_int()) {
        *info = NULL;
        return -FI_ENODATA;
    }
    struct fi_info *n = fi_dupinfo(hints);
    if (!n) return -FI_ENOMEM;
    n->caps = FI_RMA | FI_ATOMIC | FI_MSG | (__VERIFIER_nondet_int() ? FI_COLLECTIVE : 0);
    n->fabric_attr->prov_name = strdup("verbs;ofi_rxm");
    n->fabric_attr->name = strdup("IB-0x0");
    n->domain_attr->name = strdup("mlx5_0");
    n->ep_attr->max_msg_size = 1UL << 30;
    n->tx_attr->inject_size = 64;
    n->domain_attr->av_type = FI_AV_TABLE;
    *info = n;
    return 0;
}

const char *fi_strerror(int errnum) {
    (void)errnum;
    return "model error";
}

/* ---------- generic fid ops ---------- */

static int m_close(struct fid *fid) { DOMAIN_CALL(); (void)fid; return nd_ret() == -FI_EIO ? -FI_EIO : 0; }
static int m_bind(struct fid *fid, struct fid *bfid, uint64_t flags) { DOMAIN_CALL(); (void)fid; (void)bfid; (void)flags; return nd_ret() == -FI_EIO ? -FI_EIO : 0; }
static int m_control(struct fid *fid, int command, void *arg) { DOMAIN_CALL(); (void)fid; (void)command; (void)arg; return nd_ret() == -FI_EIO ? -FI_EIO : 0; }
static struct fi_ops m_fid_ops = {.size = sizeof(struct fi_ops), .close = m_close, .bind = m_bind, .control = m_control};

/* ---------- counters ---------- */

static uint64_t m_cntr_value; /* successes, as a number only */
static uint64_t m_cntr_read(struct fid_cntr *c) { DOMAIN_CALL(); (void)c; return m_cntr_value + (uint64_t)__VERIFIER_nondet_int(); }
static uint64_t m_cntr_readerr(struct fid_cntr *c) { DOMAIN_CALL(); (void)c; return (uint64_t)__VERIFIER_nondet_int(); }
static int m_cntr_wait(struct fid_cntr *c, uint64_t threshold, int timeout) { DOMAIN_CALL();
    (void)c; (void)threshold; (void)timeout;
    return __VERIFIER_nondet_int() ? -FI_ETIMEDOUT : 0;
}
static struct fi_ops_cntr m_cntr_ops = {.size = sizeof(struct fi_ops_cntr), .read = m_cntr_read, .readerr = m_cntr_readerr, .wait = m_cntr_wait};
static struct fid_cntr m_cntr[4];
static int m_ncntr;

/* ---------- completion queue ---------- */

static ssize_t m_cq_read(struct fid_cq *cq, void *buf, size_t count) { DOMAIN_CALL();
    (void)cq; (void)count;
    int r = nd_ret();
    if (r == 0) {
        ((struct fi_cq_entry *)buf)->op_context = NULL;
        return 1;
    }
    return r;
}
static ssize_t m_cq_readerr(struct fid_cq *cq, struct fi_cq_err_entry *buf, uint64_t flags) { DOMAIN_CALL();
    (void)cq; (void)flags;
    if (__VERIFIER_nondet_int()) {
        memset(buf, 0, sizeof(*buf));
        buf->err = FI_EIO;
        return 1;
    }
    return -FI_EAGAIN;
}
static const char *m_cq_strerror(struct fid_cq *cq, int prov_errno, const void *err_data, char *buf, size_t len) {
    (void)cq; (void)prov_errno; (void)err_data; (void)buf; (void)len;
    return "model cq error";
}
static struct fi_ops_cq m_cq_ops = {.size = sizeof(struct fi_ops_cq), .read = m_cq_read, .readerr = m_cq_readerr, .strerror = m_cq_strerror};
static struct fid_cq m_cq;

/* ---------- event queue ---------- */

static ssize_t m_eq_read(struct fid_eq *eq, uint32_t *event, void *buf, size_t len, uint64_t flags) { DOMAIN_CALL();
    (void)eq; (void)len; (void)flags;
    if (__VERIFIER_nondet_int()) return -FI_EAGAIN;
    *event = FI_JOIN_COMPLETE;
    ((struct fi_eq_entry *)buf)->context = NULL;
    return sizeof(struct fi_eq_entry);
}
static struct fi_ops_eq m_eq_ops = {.size = sizeof(struct fi_ops_eq), .read = m_eq_read};
static struct fid_eq m_eq;

/* ---------- address vector and sets ---------- */

static int m_avset_insert(struct fid_av_set *set, fi_addr_t addr) { DOMAIN_CALL(); (void)set; (void)addr; return nd_ret() == -FI_EIO ? -FI_EIO : 0; }
static int m_avset_addr(struct fid_av_set *set, fi_addr_t *coll_addr) { DOMAIN_CALL(); (void)set; *coll_addr = 0; return 0; }
static struct fi_ops_av_set m_avset_ops = {.size = sizeof(struct fi_ops_av_set), .insert = m_avset_insert, .addr = m_avset_addr};

static int m_av_insert(struct fid_av *av, const void *addr, size_t count, fi_addr_t *fi_addr, uint64_t flags, void *context) { DOMAIN_CALL();
    (void)av; (void)addr; (void)flags; (void)context;
    for (size_t i = 0; i < count; i++) fi_addr[i] = i;
    return __VERIFIER_nondet_int() ? -FI_EINVAL : (int)count;
}
static const char *m_av_straddr(struct fid_av *av, const void *addr, char *buf, size_t *len) {
    (void)av; (void)addr; (void)len;
    return buf;
}
static int m_av_set(struct fid_av *av, struct fi_av_set_attr *attr, struct fid_av_set **set, void *context) { DOMAIN_CALL();
    (void)av; (void)attr; (void)context;
    struct fid_av_set *s = calloc(1, sizeof(*s));
    if (!s) return -FI_ENOMEM;
    s->fid.ops = &m_fid_ops;
    s->ops = &m_avset_ops;
    *set = s;
    return 0;
}
static struct fi_ops_av m_av_ops = {.size = sizeof(struct fi_ops_av), .insert = m_av_insert, .straddr = m_av_straddr, .av_set = m_av_set};
static struct fid_av m_av;

/* ---------- endpoint ---------- */

static ssize_t post(void) { DOMAIN_CALL();
    int r = nd_ret();
    if (r == 0) m_cntr_value++; /* the post completes */
    return r == -FI_EAVAIL ? -FI_EAGAIN : r;
}
static ssize_t m_read(struct fid_ep *ep, void *buf, size_t len, void *desc, fi_addr_t src, uint64_t addr, uint64_t key, void *ctx) {
    (void)ep; (void)buf; (void)len; (void)desc; (void)src; (void)addr; (void)key; (void)ctx;
    return post();
}
static ssize_t m_write(struct fid_ep *ep, const void *buf, size_t len, void *desc, fi_addr_t dest, uint64_t addr, uint64_t key, void *ctx) {
    (void)ep; (void)buf; (void)len; (void)desc; (void)dest; (void)addr; (void)key; (void)ctx;
    return post();
}
static ssize_t m_inject(struct fid_ep *ep, const void *buf, size_t len, fi_addr_t dest, uint64_t addr, uint64_t key) {
    (void)ep; (void)buf; (void)len; (void)dest; (void)addr; (void)key;
    return post();
}
static struct fi_ops_rma m_rma_ops = {.size = sizeof(struct fi_ops_rma), .read = m_read, .write = m_write, .inject = m_inject};

static ssize_t m_atomic(struct fid_ep *ep, const void *buf, size_t count, void *desc, fi_addr_t dest, uint64_t addr, uint64_t key,
                        enum fi_datatype dt, enum fi_op op, void *ctx) {
    (void)ep; (void)buf; (void)count; (void)desc; (void)dest; (void)addr; (void)key; (void)dt; (void)op; (void)ctx;
    return post();
}
static ssize_t m_fetch_atomic(struct fid_ep *ep, const void *buf, size_t count, void *desc, void *result, void *result_desc,
                              fi_addr_t dest, uint64_t addr, uint64_t key, enum fi_datatype dt, enum fi_op op, void *ctx) {
    (void)ep; (void)buf; (void)count; (void)desc; (void)result; (void)result_desc; (void)dest; (void)addr; (void)key; (void)dt;
    (void)op; (void)ctx;
    return post();
}
static ssize_t m_compare_atomic(struct fid_ep *ep, const void *buf, size_t count, void *desc, const void *compare, void *compare_desc,
                                void *result, void *result_desc, fi_addr_t dest, uint64_t addr, uint64_t key, enum fi_datatype dt,
                                enum fi_op op, void *ctx) {
    (void)ep; (void)buf; (void)count; (void)desc; (void)compare; (void)compare_desc; (void)result; (void)result_desc; (void)dest;
    (void)addr; (void)key; (void)dt; (void)op; (void)ctx;
    return post();
}
static int m_atomic_valid(struct fid_ep *ep, enum fi_datatype dt, enum fi_op op, size_t *count) { DOMAIN_CALL();
    (void)ep; (void)dt; (void)op;
    *count = 1;
    return __VERIFIER_nondet_int() ? -FI_EOPNOTSUPP : 0;
}
static struct fi_ops_atomic m_atomic_ops = {.size = sizeof(struct fi_ops_atomic), .write = m_atomic, .readwrite = m_fetch_atomic,
                                            .compwrite = m_compare_atomic, .writevalid = m_atomic_valid,
                                            .readwritevalid = m_atomic_valid, .compwritevalid = m_atomic_valid};

static ssize_t m_send(struct fid_ep *ep, const void *buf, size_t len, void *desc, fi_addr_t dest, void *ctx) {
    (void)ep; (void)buf; (void)len; (void)desc; (void)dest; (void)ctx;
    return post();
}
static ssize_t m_recv(struct fid_ep *ep, void *buf, size_t len, void *desc, fi_addr_t src, void *ctx) {
    (void)ep; (void)buf; (void)len; (void)desc; (void)src; (void)ctx;
    return post();
}
static ssize_t m_sendmsg(struct fid_ep *ep, const struct fi_msg *msg, uint64_t flags) { (void)ep; (void)msg; (void)flags; return post(); }
static ssize_t m_recvmsg(struct fid_ep *ep, const struct fi_msg *msg, uint64_t flags) { (void)ep; (void)msg; (void)flags; return post(); }
static struct fi_ops_msg m_msg_ops = {.size = sizeof(struct fi_ops_msg), .send = m_send, .recv = m_recv, .sendmsg = m_sendmsg, .recvmsg = m_recvmsg};

static int m_getname(fid_t fid, void *addr, size_t *addrlen) { DOMAIN_CALL();
    (void)fid;
    memset(addr, 0, 16);
    *addrlen = 16;
    return 0;
}
static int m_join(struct fid_ep *ep, const void *addr, uint64_t flags, struct fid_mc **mc, void *context) { DOMAIN_CALL();
    (void)ep; (void)addr; (void)flags; (void)context;
    struct fid_mc *m = calloc(1, sizeof(*m));
    if (!m) return -FI_ENOMEM;
    m->fid.ops = &m_fid_ops;
    *mc = m;
    return nd_ret() == -FI_EIO ? -FI_EIO : 0;
}
static struct fi_ops_cm m_cm_ops = {.size = sizeof(struct fi_ops_cm), .getname = m_getname, .join = m_join};

static ssize_t m_barrier(struct fid_ep *ep, fi_addr_t coll_addr, void *context) { (void)ep; (void)coll_addr; (void)context; return post(); }
static ssize_t m_broadcast(struct fid_ep *ep, void *buf, size_t count, void *desc, fi_addr_t coll_addr, fi_addr_t root_addr,
                           enum fi_datatype datatype, uint64_t flags, void *context) {
    (void)ep; (void)buf; (void)count; (void)desc; (void)coll_addr; (void)root_addr; (void)datatype; (void)flags; (void)context;
    return post();
}
static ssize_t m_xfer(struct fid_ep *ep, const void *buf, size_t count, void *desc, void *result, void *result_desc, fi_addr_t coll_addr,
                      enum fi_datatype datatype, uint64_t flags, void *context) {
    (void)ep; (void)buf; (void)count; (void)desc; (void)result; (void)result_desc; (void)coll_addr; (void)datatype; (void)flags;
    (void)context;
    return post();
}
static ssize_t m_reducing(struct fid_ep *ep, const void *buf, size_t count, void *desc, void *result, void *result_desc,
                          fi_addr_t coll_addr, enum fi_datatype datatype, enum fi_op op, uint64_t flags, void *context) {
    (void)ep; (void)buf; (void)count; (void)desc; (void)result; (void)result_desc; (void)coll_addr; (void)datatype; (void)op;
    (void)flags; (void)context;
    return post();
}
static ssize_t m_reduce(struct fid_ep *ep, const void *buf, size_t count, void *desc, void *result, void *result_desc, fi_addr_t coll_addr,
                        fi_addr_t root_addr, enum fi_datatype datatype, enum fi_op op, uint64_t flags, void *context) {
    (void)ep; (void)buf; (void)count; (void)desc; (void)result; (void)result_desc; (void)coll_addr; (void)root_addr; (void)datatype;
    (void)op; (void)flags; (void)context;
    return post();
}
static ssize_t m_rooted(struct fid_ep *ep, const void *buf, size_t count, void *desc, void *result, void *result_desc, fi_addr_t coll_addr,
                        fi_addr_t root_addr, enum fi_datatype datatype, uint64_t flags, void *context) {
    (void)ep; (void)buf; (void)count; (void)desc; (void)result; (void)result_desc; (void)coll_addr; (void)root_addr; (void)datatype;
    (void)flags; (void)context;
    return post();
}
static struct fi_ops_collective m_coll_ops = {.size = sizeof(struct fi_ops_collective), .barrier = m_barrier, .broadcast = m_broadcast,
                                              .alltoall = m_xfer, .allreduce = m_reducing, .allgather = m_xfer,
                                              .reduce_scatter = m_reducing, .reduce = m_reduce, .scatter = m_rooted, .gather = m_rooted};
static struct fid_ep m_ep;

/* ---------- memory registration ---------- */

static int m_mr_reg(struct fid *fid, const void *buf, size_t len, uint64_t access, uint64_t offset, uint64_t requested_key,
                    uint64_t flags, struct fid_mr **mr, void *context) { DOMAIN_CALL();
    (void)fid; (void)buf; (void)len; (void)access; (void)offset; (void)flags; (void)context;
    if (__VERIFIER_nondet_int()) return -FI_ENOMEM;
    struct fid_mr *m = calloc(1, sizeof(*m));
    if (!m) return -FI_ENOMEM;
    m->fid.ops = &m_fid_ops;
    m->key = requested_key + 1;
    *mr = m;
    return 0;
}
static struct fi_ops_mr m_mr_ops = {.size = sizeof(struct fi_ops_mr), .reg = m_mr_reg};

/* ---------- domain and fabric ---------- */

static int m_cntr_open(struct fid_domain *d, struct fi_cntr_attr *attr, struct fid_cntr **cntr, void *ctx) { DOMAIN_CALL();
    (void)d; (void)attr; (void)ctx;
    if (m_ncntr == 4 || __VERIFIER_nondet_int()) return -FI_ENOMEM;
    struct fid_cntr *c = &m_cntr[m_ncntr++];
    c->fid.ops = &m_fid_ops;
    c->ops = &m_cntr_ops;
    *cntr = c;
    return 0;
}
static int m_cq_open(struct fid_domain *d, struct fi_cq_attr *attr, struct fid_cq **cq, void *ctx) { DOMAIN_CALL();
    (void)d; (void)attr; (void)ctx;
    if (__VERIFIER_nondet_int()) return -FI_ENOMEM;
    m_cq.fid.ops = &m_fid_ops;
    m_cq.ops = &m_cq_ops;
    *cq = &m_cq;
    return 0;
}
static int m_av_open(struct fid_domain *d, struct fi_av_attr *attr, struct fid_av **av, void *ctx) { DOMAIN_CALL();
    (void)d; (void)attr; (void)ctx;
    if (__VERIFIER_nondet_int()) return -FI_ENOMEM;
    m_av.fid.ops = &m_fid_ops;
    m_av.ops = &m_av_ops;
    *av = &m_av;
    return 0;
}
static int m_endpoint(struct fid_domain *d, struct fi_info *info, struct fid_ep **ep, void *ctx) { DOMAIN_CALL();
    (void)d; (void)info; (void)ctx;
    if (__VERIFIER_nondet_int()) return -FI_ENOMEM;
    m_ep.fid.ops = &m_fid_ops;
    m_ep.cm = &m_cm_ops;
    m_ep.msg = &m_msg_ops;
    m_ep.rma = &m_rma_ops;
    m_ep.atomic = &m_atomic_ops;
    m_ep.collective = &m_coll_ops;
    *ep = &m_ep;
    return 0;
}
static int m_query_collective(struct fid_domain *d, enum fi_collective_op coll, struct fi_collective_attr *attr, uint64_t flags) { DOMAIN_CALL();
    (void)d; (void)coll; (void)attr; (void)flags;
    return __VERIFIER_nondet_int() ? -FI_ENOSYS : 0;
}
static struct fi_ops_domain m_domain_ops = {.size = sizeof(struct fi_ops_domain), .av_open = m_av_open, .cq_open = m_cq_open,
                                            .endpoint = m_endpoint, .cntr_open = m_cntr_open, .query_collective = m_query_collective};
static struct fid_domain m_domain;

static int m_domain_open(struct fid_fabric *f, struct fi_info *info, struct fid_domain **dom, void *ctx) {
    (void)f; (void)info; (void)ctx;
    if (__VERIFIER_nondet_int()) return -FI_ENODEV;
    m_domain.fid.ops = &m_fid_ops;
    m_domain.ops = &m_domain_ops;
    m_domain.mr = &m_mr_ops;
    *dom = &m_domain;
    return 0;
}
static int m_eq_open(struct fid_fabric *f, struct fi_eq_attr *attr, struct fid_eq **eq, void *ctx) {
    (void)f; (void)attr; (void)ctx;
    if (__VERIFIER_nondet_int()) return -FI_ENOMEM;
    m_eq.fid.ops = &m_fid_ops;
    m_eq.ops = &m_eq_ops;
    *eq = &m_eq;
    return 0;
}
static struct fi_ops_fabric m_fabric_ops = {.size = sizeof(struct fi_ops_fabric), .domain = m_domain_open, .eq_open = m_eq_open};
static struct fid_fabric m_fabric;

int fi_fabric(struct fi_fabric_attr *attr, struct fid_fabric **fabric, void *context) {
    (void)attr; (void)context;
    if (__VERIFIER_nondet_int()) return -FI_ENODATA;
    m_fabric.fid.ops = &m_fid_ops;
    m_fabric.ops = &m_fabric_ops;
    *fabric = &m_fabric;
    return 0;
}
