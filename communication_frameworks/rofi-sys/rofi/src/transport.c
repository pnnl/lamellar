/*
 * Copyright (c) 2013-2018 Intel Corporation.  All rights reserved.
 * Copyright (c) 2016 Cray Inc.  All rights reserved.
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

#include <assert.h>
#include <errno.h>
#include <sched.h>
#include <math.h>
#include <netdb.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#include <rdma/fabric.h>
#include <rdma/fi_cm.h>
#include <rdma/fi_collective.h>
#include <rdma/fi_domain.h>
#include <rdma/fi_endpoint.h>
#include <rdma/fi_errno.h>
#include <rdma/fi_rma.h>

#define ROFI_TRANSPORT_NO_GLOBAL // ROFI-H4: see rofi_internal.h
#include "rofi_debug.h"
#include "rofi_internal.h"
#include "transport.h"

static inline void atomic_max_u64(_Atomic uint64_t *p, uint64_t v) {
    uint64_t old = atomic_load_explicit(p, memory_order_relaxed);
    while (old < v) {
        if (atomic_compare_exchange_weak_explicit(p, &old, v, memory_order_relaxed, memory_order_relaxed)) {
            break;
        }
        // old updated by compare_exchange
    }
}


static int rofi_transport_dissemination_barrier(rofi_transport_t *rofi, uint64_t *barrier_id, uint64_t *barrier_buf, uint64_t *pes,
                                                uint64_t me, uint64_t num_pes, uint64_t *seq_sent, uint64_t *seq_recvd) ROFI_EXCLUDES(rofi->lock);

static void rofi_transport_close_coll_groups(rofi_transport_t *rofi) ROFI_REQUIRES(rofi->lock) {
    struct rofi_coll_group *grp = rofi->coll_groups;
    rofi->coll_groups = NULL;
    while (grp != NULL) {
        struct rofi_coll_group *next = grp->next;
        int ret = fi_close(&grp->mc->fid);
        if (ret) {
            ROFI_TRANSPORT_ERR_MSG("fi_close", ret); // ROFI-R16: report the real error, not -1
        }
        ret = fi_close(&grp->av_set->fid);
        if (ret) {
            ROFI_TRANSPORT_ERR_MSG("fi_close", ret); // ROFI-R16
        }
        free(grp->pes);
        free(grp);
        grp = next;
    }
}

/* ROFI-R16: closes `*fidp` if it is set and clears it. fini used to close every fid unconditionally (fi_close on a NULL
 * fid after a partial init), and on a close failure cleared the wrong field (send_cntr cleared put_cntr, recv_cntr
 * cleared get_cntr) while leaving every successfully closed one dangling. */
#define ROFI_TRANSPORT_CLOSE(fidp, name)                   \
    do {                                                   \
        if ((fidp) != NULL) {                              \
            int close_ret = fi_close(&(fidp)->fid);        \
            if (close_ret) {                               \
                ROFI_TRANSPORT_ERR_MSG("fi_close " name, close_ret); \
            }                                              \
            (fidp) = NULL;                                 \
        }                                                  \
        DEBUG_MSG(name " closed");                         \
    } while (0)

int rofi_transport_fini(rofi_transport_t *rofi) {
    DEBUG_MSG("Fini");

    // the groups hold the endpoint's collective state, so they go first
    rofi_transport_close_coll_groups(rofi);

    ROFI_TRANSPORT_CLOSE(rofi->ep, "ep");
    ROFI_TRANSPORT_CLOSE(rofi->cq, "cq");
    ROFI_TRANSPORT_CLOSE(rofi->put_cntr, "put_cntr");
    ROFI_TRANSPORT_CLOSE(rofi->get_cntr, "get_cntr");
    ROFI_TRANSPORT_CLOSE(rofi->send_cntr, "send_cntr");
    ROFI_TRANSPORT_CLOSE(rofi->recv_cntr, "recv_cntr");
    ROFI_TRANSPORT_CLOSE(rofi->av, "av");
    ROFI_TRANSPORT_CLOSE(rofi->eq, "eq");
    ROFI_TRANSPORT_CLOSE(rofi->domain, "domain");
    ROFI_TRANSPORT_CLOSE(rofi->fabric, "fabric");
    fi_freeinfo(rofi->info); // fi_freeinfo(NULL) is a no-op
    rofi->info = NULL;       // ROFI-R16: do not leave it dangling (rofi_has_atomics_internal tests it)
    DEBUG_MSG("info freed");
    return 0;
}

void rofi_transport_select_provider(struct fi_info *prov, rofi_transport_t *rofi, rofi_names_t *prov_names, rofi_names_t *domain_names) {
    DEBUG_MSG("Selecting Provider: %p %p", prov_names, domain_names);
    struct fi_info *prov_cur = prov;
    struct fi_info *prov_found = NULL;
    if (prov == NULL) { // ROFI-R8: fi_getinfo failed; fi_dupinfo(NULL) and prov_cur->fabric_attr below would crash
        return;
    }
    if (prov_names == NULL && domain_names == NULL) {
        rofi->info = fi_dupinfo(prov_cur);
        WARN_MSG("No matches for the specified provider and/or domain: NULL NULL");
        WARN_MSG("Using first available provider: %s %s", prov_cur->fabric_attr->prov_name, prov_cur->domain_attr->name);
        
        return;
    }
    else {
        while (prov_cur != NULL) {
            if (prov_names != NULL) {
                for (int i = 0; i < prov_names->num; i++) {
                    DEBUG_MSG("checking Provider (%s): %s %s", prov_names->names[i], prov_cur->fabric_attr->prov_name, prov_cur->domain_attr->name);
                    if (strncmp(prov_cur->fabric_attr->prov_name, prov_names->names[i], strlen(prov_names->names[i])) == 0) {
                        DEBUG_MSG("Matched Provider (%s): %s %s", prov_names->names[i], prov_cur->fabric_attr->prov_name, prov_cur->domain_attr->name);
                        prov_found = prov_cur;
                        if (domain_names == NULL) {
                            rofi->info = fi_dupinfo(prov_cur);
                            return;
                        }
                        else {
                            for (int j = 0; j < domain_names->num; j++) {
                                DEBUG_MSG("checking Domain (%s): %s %s", domain_names->names[j], prov_cur->fabric_attr->prov_name, prov_cur->domain_attr->name);
                                if (strncmp(prov_cur->domain_attr->name, domain_names->names[j], strlen(domain_names->names[j])) == 0) {
                                    DEBUG_MSG("Matched Domain (%s): %s %s", domain_names->names[j], prov_cur->fabric_attr->prov_name, prov_cur->domain_attr->name);
                                    rofi->info = fi_dupinfo(prov_cur);
                                    return;
                                }
                            }
                            DEBUG_MSG("No matching domain found for provider (%s): %s %s looking at next provider", prov_names->names[i], prov_cur->fabric_attr->prov_name, prov_cur->domain_attr->name);
                        }
                    }
                }
                if (prov_found) {
                    WARN_MSG("Found provider without matching domain, using default domain for provider : %s %s", prov_found->fabric_attr->prov_name, prov_found->domain_attr->name);
                    rofi->info = fi_dupinfo(prov_found);
                    return;
                }
            }
            else {
                if (domain_names) {
                    for (int j = 0; j < domain_names->num; j++) {
                        DEBUG_MSG("checking Domain (%s): %s %s", domain_names->names[j], prov_cur->fabric_attr->prov_name, prov_cur->domain_attr->name);
                        if (strncmp(prov_cur->domain_attr->name, domain_names->names[j], strlen(domain_names->names[j])) == 0) {
                            DEBUG_MSG("Matched Domain (%s): %s %s", domain_names->names[j], prov_cur->fabric_attr->prov_name, prov_cur->domain_attr->name);
                            rofi->info = fi_dupinfo(prov_cur);
                            return;
                        }
                    }
                }
            }
            prov_cur = prov_cur->next;
        }
    }
}

int rofi_transport_init(struct fi_info *hints, rofi_transport_t *rofi, rofi_names_t *prov_names, rofi_names_t *domain_names) {
    unsigned int ofi_version_major = 0; // ROFI-H5: FI_VERSION takes unsigned parts
    unsigned int ofi_version_minor = 0;

    // The libfabric version should be set during configure time and exported to 
    // the compiler via __OFI_VERSION__. To allow for preprocessor boolean 
    // checks, major and minor versions are combined according to 
    // (major * 100 + minor). Here we extract the major and minor versions for 
    // later use by fi_getinfo.
#ifndef __OFI_VERSION__
    ERR_MSG("__OFI_VERSION__ was not defined at compile time!");
    abort();
#else
    ofi_version_major = __OFI_VERSION__ / 100;
    ofi_version_minor = __OFI_VERSION__ - (ofi_version_major * 100);
    DEBUG_MSG("ROFI compiled for use with libfabric %u.%u\n", ofi_version_major, ofi_version_minor);
    
#endif

    DEBUG_MSG("fi_getinfo");
    // ROFI-R8: no fi_allocinfo() here; fi_getinfo overwrote (leaked) it, and sets it to NULL on failure
    struct fi_info *prov = NULL;
    //int ret = fi_getinfo(ROFI_FI_VERSION, NULL, NULL, 0, hints, &prov);
    int ret = fi_getinfo(FI_VERSION(ofi_version_major, ofi_version_minor), NULL, NULL, 0, hints, &prov);
    if (ret || prov == NULL) {
        // ROFI-R8: this used to carry on into rofi_transport_select_provider with a NULL list and crash
        ROFI_TRANSPORT_ERR_MSG("fi_getinfo", ret ? ret : -FI_ENODATA);
        ERR_MSG("Error initializing ROFI. No provider matches the requested capabilities. Aborting.");
        fi_freeinfo(prov);
        return ret ? ret : -FI_ENODATA;
    }    

#ifdef _DEBUG
    struct fi_info *prov_cur = prov; // rofi->info;
    while (prov_cur != NULL) {
        DEBUG_MSG("Available Provider: %s  Version: (%u.%u) Fabric: %s Domain: %s max_inject: %zu, max_msg: %zu, stx: %s, MR_RMA_EVENT: %s, msg: %s, rma: %s, read: %s, write: %s, remote_read: %s, remote_write: %s, rma_event: %s, atomic: %s, collective: %s",
                  prov_cur->fabric_attr->prov_name,
                  FI_MAJOR(prov_cur->fabric_attr->prov_version),
                  FI_MINOR(prov_cur->fabric_attr->prov_version),
                  prov_cur->fabric_attr->name,
                  prov_cur->domain_attr->name,
                  prov_cur->tx_attr->inject_size,
                  prov_cur->ep_attr->max_msg_size,
                  prov_cur->domain_attr->max_ep_stx_ctx == 0 ? "no" : "yes",
                  prov_cur->domain_attr->mr_mode & FI_MR_RMA_EVENT ? "yes" : " no",
                  prov_cur->caps & FI_MSG ? "yes" : "no",
                  prov_cur->caps & FI_RMA ? "yes" : "no",
                  prov_cur->caps & FI_READ ? "yes" : "no",
                  prov_cur->caps & FI_WRITE ? "yes" : "no",
                  prov_cur->caps & FI_REMOTE_READ ? "yes" : "no",
                  prov_cur->caps & FI_REMOTE_WRITE ? "yes" : "no",
                  prov_cur->caps & FI_RMA_EVENT ? "yes" : "no",
                  prov_cur->caps & FI_ATOMIC ? "yes" : "no",
                  prov_cur->caps & FI_COLLECTIVE ? "yes" : "no");
        prov_cur = prov_cur->next;
    }
#endif


    rofi_transport_select_provider(prov, rofi, prov_names, domain_names);
    

    if (rofi->info == NULL) {
        rofi_transport_select_provider(prov, rofi, NULL, NULL);
    }
    fi_freeinfo(prov);

    if (rofi->info == NULL) { // ROFI-R8: checked before the debug message below dereferences rofi->info
        ERR_MSG("Error initializing ROFI. No matching provider found. Aborting.");
        return -1;
    }

    DEBUG_MSG("Selected Provider: %s  Version: (%u.%u) Fabric: %s Domain: %s max_inject: %zu, max_msg: %zu, stx: %s, MR_RMA_EVENT: %s, msg: %s, rma: %s, read: %s, write: %s, remote_read: %s, remote_write: %s, rma_event: %s, atomic: %s, collective: %s",
              rofi->info->fabric_attr->prov_name,
              FI_MAJOR(rofi->info->fabric_attr->prov_version),
              FI_MINOR(rofi->info->fabric_attr->prov_version),
              rofi->info->fabric_attr->name,
              rofi->info->domain_attr->name,
              rofi->info->tx_attr->inject_size,
              rofi->info->ep_attr->max_msg_size,
              rofi->info->domain_attr->max_ep_stx_ctx == 0 ? "no" : "yes",
              rofi->info->domain_attr->mr_mode & FI_MR_RMA_EVENT ? "yes" : " no",
              rofi->info->caps & FI_MSG ? "yes" : "no",
              rofi->info->caps & FI_RMA ? "yes" : "no",
              rofi->info->caps & FI_READ ? "yes" : "no",
              rofi->info->caps & FI_WRITE ? "yes" : "no",
              rofi->info->caps & FI_REMOTE_READ ? "yes" : "no",
              rofi->info->caps & FI_REMOTE_WRITE ? "yes" : "no",
              rofi->info->caps & FI_RMA_EVENT ? "yes" : "no",
              rofi->info->caps & FI_ATOMIC ? "yes" : "no",
              rofi->info->caps & FI_COLLECTIVE ? "yes" : "no");

    DEBUG_MSG("rofi->info: %p, provider: %s, caps: 0x%lx\n",
       rofi->info, rofi->info->fabric_attr->prov_name, rofi->info->caps);

    DEBUG_MSG("Selected provider: %s\n", rofi->info->fabric_attr->prov_name);
    DEBUG_MSG("Selected caps: 0x%lx\n", rofi->info->caps);

    // ROFI-H14: one message instead of an if/else whose branches were identical (both empty) without _DEBUG
    DEBUG_MSG("Selected atomic: %s", (rofi->info->caps & FI_ATOMIC) ? "yes" : "no");

#ifdef __OFI_PROV_CXI__
    // The CXI tests in libfabric 2.1 follow up the selection of the 
    // CXI provider with some additional adjustments to the fi_info struct 
    // before initializing the fabric, creating the endpoint, etc.
    // It is not clear they are necessary but they are repeated here.
    // Before these adjustments, fi_getinfo will return cxi providers with all of 
    // the capabilities (including RMA) except FI_SOURCE and FI_SOURCE_ERR
    // Note: CXI man pages for 2.3.1 suggest not turning on FI_SOURCE/FI_SOURCE_ERR
    rofi->info->ep_attr->tx_ctx_cnt = rofi->info->domain_attr->tx_ctx_cnt;
    rofi->info->ep_attr->rx_ctx_cnt = rofi->info->domain_attr->rx_ctx_cnt;
//    rofi->info->caps |= FI_SOURCE | FI_SOURCE_ERR;
//    rofi->info->rx_attr->caps |= FI_SOURCE | FI_SOURCE_ERR;
#endif

    ret = rofi_transport_init_fabric_resources(rofi);
    if (ret) {
        // already would have printed the error.
        return ret;
    }

    rofi->desc.max_message_size = rofi->info->ep_attr->max_msg_size;
    rofi->desc.inject_size = rofi->info->tx_attr->inject_size;

    struct fi_collective_attr attr = {0};
    attr.op = FI_ATOMIC_READ;
    attr.datatype = FI_UINT64;
    attr.mode = 0;
    DEBUG_MSG("fi_query_collective: FI_ALLGATHER");
    ret = fi_query_collective(rofi->domain, FI_ALLGATHER, &attr, 0);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_query_collective", ret);
        rofi->fi_collective = 0;
    }
    else {
        rofi->fi_collective = FI_COLLECTIVE;
        DEBUG_MSG("fi_query_collective: FI_ALLGATHER supported");
    }

    ret = rofi_transport_init_endpoint_resources(rofi);
    if (ret) {
        // already would have printed the error.
        return ret;
    }

    char epname[512];
    size_t len = sizeof(epname); // ROFI-H10: was 64, so names over 64 bytes failed with -FI_ETOOSMALL despite the 512-byte buffer
    ret = fi_getname(&rofi->ep->fid, &epname, &len);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_getname", ret);
        return ret;
    }
    char buf[256];
    size_t buflen = 256;
    DEBUG_MSG("epname: %s", fi_av_straddr(rofi->av, epname, buf, &buflen));
    /* ROFI-R15: the PMI put/exchange results were ignored, so a failure showed up later as a confusing rt_get failure on
     * the peers (and init carried on). */
    ret = rt_put("epname_len", &len, sizeof(size_t));
    if (ret == 0) {
        ret = rt_put("epname", epname, len);
    }
    if (ret) {
        ERR_MSG("Error publishing the endpoint address to PMI (%d)", ret);
        return -1;
    }
    rofi->desc.addrlen = (int)len; // ROFI-H5: len <= sizeof(epname)
    ret = rt_exchange();
    if (ret) {
        ERR_MSG("Error exchanging endpoint addresses through PMI (%d)", ret);
        return -1;
    }

    ret = rofi_transport_init_av(rofi);
    if (ret) {
        // already would have printed the error.
        return ret;
    }

    return 0;
}

int rofi_transport_init_fabric_resources(rofi_transport_t *rofi) {
    DEBUG_MSG("FI_FABRIC");
    int ret = fi_fabric(rofi->info->fabric_attr, &rofi->fabric, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_fabric", ret);
        return ret;
    }

    struct fi_eq_attr eq_attr = {0};
    eq_attr.wait_obj = FI_WAIT_UNSPEC;
    DEBUG_MSG("FI_EQ_OPEN");
    ret = fi_eq_open(rofi->fabric, &eq_attr, &rofi->eq, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_eq_open", ret);
        return ret;
    }

    DEBUG_MSG("FI_DOMAIN");
    ret = fi_domain(rofi->fabric, rofi->info, &rofi->domain, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_domain", ret);
        return ret;
    }

    return 0;
}

int rofi_transport_init_endpoint_resources(rofi_transport_t *rofi) {
    struct fi_cntr_attr put_cntr_attr = {0};
    struct fi_cntr_attr get_cntr_attr = {0};
    struct fi_cntr_attr send_cntr_attr = {0};
    struct fi_cntr_attr recv_cntr_attr = {0};
    put_cntr_attr.events = FI_CNTR_EVENTS_COMP;
    get_cntr_attr.events = FI_CNTR_EVENTS_COMP;
    send_cntr_attr.events = FI_CNTR_EVENTS_COMP;
    recv_cntr_attr.events = FI_CNTR_EVENTS_COMP;
    put_cntr_attr.wait_obj = FI_WAIT_UNSPEC;
    get_cntr_attr.wait_obj = FI_WAIT_UNSPEC;
    send_cntr_attr.wait_obj = FI_WAIT_UNSPEC;
    recv_cntr_attr.wait_obj = FI_WAIT_UNSPEC;

    DEBUG_MSG("put FI_CNTR_OPEN");
    int ret = fi_cntr_open(rofi->domain, &put_cntr_attr, &rofi->put_cntr, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_cntr_open", ret);
        return ret;
    }

    DEBUG_MSG("get FI_CNTR_OPEN");
    ret = fi_cntr_open(rofi->domain, &get_cntr_attr, &rofi->get_cntr, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_cntr_open", ret);
        return ret;
    }

    DEBUG_MSG("send FI_CNTR_OPEN");
    ret = fi_cntr_open(rofi->domain, &send_cntr_attr, &rofi->send_cntr, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_cntr_open", ret);
        return ret;
    }

    DEBUG_MSG("recv FI_CNTR_OPEN");
    ret = fi_cntr_open(rofi->domain, &recv_cntr_attr, &rofi->recv_cntr, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_cntr_open", ret);
        return ret;
    }

    struct fi_cq_attr cq_attr = {0};
    cq_attr.format = FI_CQ_FORMAT_CONTEXT;
    cq_attr.wait_obj = FI_WAIT_UNSPEC;

    DEBUG_MSG("FI_CQ_OPEN");
    ret = fi_cq_open(rofi->domain, &cq_attr, &rofi->cq, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_cq_open", ret);
        return ret;
    }

    struct fi_av_attr av_attr = {0};
    if (rofi->info->domain_attr->av_type != FI_AV_UNSPEC) {
        av_attr.type = rofi->info->domain_attr->av_type;
    }

    DEBUG_MSG("FI_AV_OPEN");
    ret = fi_av_open(rofi->domain, &av_attr, &rofi->av, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_av_open", ret);
        return ret;
    }

    // The original verbs code (in the #else branch, below) makes adjustments to the 
    // fi_info struct containing information for the selected provider at this point. This is not 
    // required for CXI, so this directive removes it for CXI.
#ifdef __OFI_PROV_CXI__
    ;
#else
    rofi->info->ep_attr->tx_ctx_cnt = 0;
    rofi->info->caps = FI_RMA | FI_WRITE | FI_READ | FI_REMOTE_WRITE | FI_REMOTE_READ | FI_ATOMIC | rofi->fi_collective;
    rofi->info->tx_attr->op_flags = FI_DELIVERY_COMPLETE; // FI_TRANSMIT_COMPLETE fails, FI_DELIVERY_COMPLETE works but I dont see a difference?
    rofi->info->mode = 0;
    rofi->info->tx_attr->mode = 0;
    rofi->info->rx_attr->mode = 0;
    rofi->info->rx_attr->size = 1024;
    rofi->info->tx_attr->size = 1024;
    rofi->info->tx_attr->caps = rofi->info->caps;
    rofi->info->rx_attr->caps = FI_RECV | rofi->fi_collective; // to drive progress
#endif

    DEBUG_MSG("rofi->info: %p, provider: %s, caps: 0x%lx\n",
        rofi->info, rofi->info->fabric_attr->prov_name, rofi->info->caps);

    ret = fi_endpoint(rofi->domain, rofi->info, &rofi->ep, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_endpoint", ret);
        return ret;
    }

    // bind event queue
    DEBUG_MSG("FI_EP_BIND eq");
    ret = fi_ep_bind(rofi->ep, &rofi->eq->fid, 0);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_ep_bind eq", ret);
        return ret;
    }

    // bind address vector
    DEBUG_MSG("FI_EP_BIND av");
    ret = fi_ep_bind(rofi->ep, &rofi->av->fid, 0);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_ep_bind av", ret);
        return ret;
    }

    // bind put cntr
    DEBUG_MSG("FI_EP_BIND put_cntr");
    ret = fi_ep_bind(rofi->ep, &rofi->put_cntr->fid, FI_WRITE ); // we dont include FI_REMOTE_WRITE as this would update the counter whenever a remote request comes in, i.e. we only care about local requests
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_ep_bind put_cntr", ret);
        return ret;
    }

    // bind get cntr
    DEBUG_MSG("FI_EP_BIND get_cntr");
    ret = fi_ep_bind(rofi->ep, &rofi->get_cntr->fid, FI_READ );// we dont include FI_REMOTE_READ as this would update the counter whenever a remote request comes in, i.e. we only care about local requests
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_ep_bind get_cntr", ret);
        return ret;
    }

    // bind send cntr
    DEBUG_MSG("FI_EP_BIND send_cntr");
    ret = fi_ep_bind(rofi->ep, &rofi->send_cntr->fid, FI_SEND);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_ep_bind send_cntr", ret);
        return ret;
    }

    // bind recv cntr
    DEBUG_MSG("FI_EP_BIND recv_cntr");
    ret = fi_ep_bind(rofi->ep, &rofi->recv_cntr->fid, FI_RECV);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_ep_bind get_cntr", ret);
        return ret;
    }

    // bind cq -- use same completion queue for send and recv
    DEBUG_MSG("FI_EP_BIND cq");
    ret = fi_ep_bind(rofi->ep, &rofi->cq->fid, FI_SELECTIVE_COMPLETION | FI_TRANSMIT | FI_RECV);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_ep_bind cq", ret);
        return ret;
    }

    DEBUG_MSG("FI_ENABLE");
    ret = fi_enable(rofi->ep);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_enable", ret);
        return ret;
    }
    return ret;
}

int rofi_transport_init_av(rofi_transport_t *rofi) {
    size_t addrlen = (size_t)rofi->desc.addrlen; // ROFI-H5
    char *all_addrs = (char *)malloc(rofi->desc.nodes * addrlen);
    if (all_addrs == NULL) { // ROFI-H21: was assert(all_addrs)
        ERR_MSG("Error allocating memory for %u endpoint addresses", rofi->desc.nodes);
        return -ENOMEM;
    }

    for (unsigned int i = 0; i < rofi->desc.nodes; i++) { // ROFI-H5
        char *addr_ptr = all_addrs + i * addrlen;
        char buf[256];
        size_t buflen = 256;
        int ret = rt_get((int)i, "epname", addr_ptr, addrlen);
        DEBUG_MSG("Got EP address name from %u (%s).", i, fi_av_straddr(rofi->av, addr_ptr, buf, &buflen));
        if (ret) {
            /* ROFI-H10: every PE's name is read with this PE's length, so a peer with a different address length fails
             * here (the decode checks the length) */
            ERR_MSG("Error getting EP address name from %u (%d); endpoint address lengths may differ between PEs.", i, ret);
            free(all_addrs);
            return ret;
        }
    }

    DEBUG_MSG("FI_AV_INSERT");
    int ret = fi_av_insert(rofi->av, all_addrs, rofi->desc.nodes, rofi->remote_addrs, 0, NULL);
    if (ret < 0) {
        ROFI_TRANSPORT_ERR_MSG("ft_av_insert", ret);
        free(all_addrs);
        return ret;
    }
    else if ((unsigned int)ret != rofi->desc.nodes) { // ROFI-H5: ret >= 0 here
        ERR_MSG("fi_av_insert: number of addresses inserted = %d;"
                " number of addresses given = %u\n",
                ret, rofi->desc.nodes); // ROFI-H1: format matches the argument type
        free(all_addrs);
        return ret;
    }
    free(all_addrs);
    return 0;
}

/* ROFI-B2: the wait deadline. ROFI's blocking waits (counter waits, the CQ and event-queue waits of the collective MR
 * exchange and joins, the barriers, the -FI_EAGAIN retry loops of the posts) had no exit when an operation never
 * completes, which is what a get or fetch-atomic in flight to a dead peer does on verbs: the survivors hung. With
 * ROFI_WAIT_TIMEOUT_MS set, a wait that makes no progress for that long gives up with -FI_ETIMEDOUT and marks the
 * transport failed (rofi_transport_timed_out). "Progress" is per wait: a count that grows whenever the wait gets closer
 * to its end (operations completed on the counter, events or completions read, the barrier token arriving). The
 * deadline restarts each time the count moves, so a slow but live peer is never cut off while its operations keep
 * completing; only a wait that sees nothing at all for the whole interval times out. Unset or 0 (the default): no
 * deadline, and no clock is read, so the waits behave exactly as before. */
uint64_t rofi_transport_parse_wait_timeout(void) {
    const char *v = getenv("ROFI_WAIT_TIMEOUT_MS");
    if (v == NULL || *v == '\0') {
        return 0;
    }
    char *end = NULL;
    errno = 0;
    unsigned long long ms = strtoull(v, &end, 10);
    if (errno != 0 || end == v || *end != '\0' || v[0] == '-' || v[0] == '+') {
        WARN_MSG("ROFI_WAIT_TIMEOUT_MS=\"%s\" is not a number of milliseconds; ignored (waits have no deadline)", v);
        return 0;
    }
    if (ms > UINT64_MAX / 1000000ULL) {
        ms = UINT64_MAX / 1000000ULL;
    }
    return (uint64_t)ms * 1000000ULL;
}

static uint64_t rofi_transport_now_ns(void) {
    struct timespec ts;
    (void)clock_gettime(CLOCK_MONOTONIC, &ts); // ROFI-H3: CLOCK_MONOTONIC cannot fail on Linux
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

/* ROFI-B2: 1 when the wait owning `dl` has seen `progress` unchanged for the whole deadline, 0 otherwise. The first call
 * arms the deadline; a call that sees `progress` changed restarts it. Always 0, without reading the clock, when no
 * deadline is set. */
int rofi_transport_deadline_expired(rofi_transport_t *rofi, rofi_deadline_t *dl, uint64_t progress) {
    uint64_t timeout = rofi->wait_timeout_ns;
    if (timeout == 0) {
        return 0;
    }
    uint64_t now = rofi_transport_now_ns();
    if (!dl->armed || progress != dl->seen) {
        dl->armed = 1;
        dl->seen = progress;
        dl->expires_ns = now + timeout;
        return 0;
    }
    return now >= dl->expires_ns;
}

/* ROFI-B2: a wait (`what`) ran out of its deadline. Marks the transport failed for good and returns -FI_ETIMEDOUT for the
 * wait to return. The operations it waited for are still outstanding and may never complete; the NIC can still write
 * into the destination of a get that does complete late, so the PE must not reuse those buffers: it should only tear
 * down (rofi_finit, or exit). The first timeout on the PE prints the explanation; later ones print one line. */
int rofi_transport_timed_out(rofi_transport_t *rofi, const char *what) {
    if (atomic_exchange_explicit(&rofi->wait_failed, 1, memory_order_relaxed) == 0) {
        ERR_MSG("%s made no progress for %" PRIu64 " ms (ROFI_WAIT_TIMEOUT_MS): a peer has probably failed. ROFI is now "
                "failed on this PE: every later call that communicates returns -FI_ETIMEDOUT (%d) and rofi_barrier aborts. "
                "Treat the job as failed.",
                what, rofi->wait_timeout_ns / (uint64_t)1000000, -FI_ETIMEDOUT);
    }
    else {
        ERR_MSG("%s gave up: ROFI has failed on this PE (wait deadline)", what);
    }
    return -FI_ETIMEDOUT;
}

// Marks the in-flight collective whose completion carries `context` as finished (`err` is 0 or a positive errno-style code).
// Returns 1 when `context` belongs to a collective issued through rofi_collective_post, 0 otherwise. Called with rofi->lock held.
static int rofi_transport_coll_complete(rofi_transport_t *rofi, void *context, int err) ROFI_REQUIRES(rofi->lock) {
    for (struct rofi_coll_req *req = rofi->coll_pending; req != NULL; req = req->next) {
        if ((void *)req == context) {
            req->err = err;
            atomic_store_explicit(&req->done, 1, memory_order_release);
            return 1;
        }
    }
    return 0;
}

/* ROFI-R4: one place that prints a CQ error entry. `err` is a positive errno-style code and is described with
 * fi_strerror(); fi_cq_strerror() takes the provider's `prov_errno`. The old copies passed `err` to fi_cq_strerror too. */
static void rofi_transport_print_cq_err(rofi_transport_t *rofi, const struct fi_cq_err_entry *ebuf) ROFI_REQUIRES(rofi->lock) {
    const char *prov_msg = fi_cq_strerror(rofi->cq, ebuf->prov_errno, ebuf->err_data, NULL, 0);
#if __OFI_VERSION__ >= 120
    ERR_MSG("CQ error entry: context: %p flags 0x%" PRIx64 " len: %zu buf: %p data: %" PRIu64 " tag %" PRIu64 " olen %zu err %d (%s) prov_err %d (%s) err_data %p err_data_size %zu src_addr %" PRIu64,
            ebuf->op_context, (uint64_t)ebuf->flags, ebuf->len, ebuf->buf, (uint64_t)ebuf->data, (uint64_t)ebuf->tag, ebuf->olen,
            ebuf->err, fi_strerror(ebuf->err), ebuf->prov_errno, prov_msg ? prov_msg : "", ebuf->err_data, ebuf->err_data_size,
            (uint64_t)ebuf->src_addr);
#else
    ERR_MSG("CQ error entry: context: %p flags 0x%" PRIx64 " len: %zu buf: %p data: %" PRIu64 " tag %" PRIu64 " olen %zu err %d (%s) prov_err %d (%s) err_data %p err_data_size %zu",
            ebuf->op_context, (uint64_t)ebuf->flags, ebuf->len, ebuf->buf, (uint64_t)ebuf->data, (uint64_t)ebuf->tag, ebuf->olen,
            ebuf->err, fi_strerror(ebuf->err), ebuf->prov_errno, prov_msg ? prov_msg : "", ebuf->err_data, ebuf->err_data_size);
#endif
}

// only need this if we use MANUAL_PROGRESS
// because we are using FI_SELECTIVE_COMPLETION
// successfull completions should increment the respective cntrs
// this shouldn't return any completions, as thc cq should
// only handle error events now
int rofi_transport_progress(rofi_transport_t *rofi) {
    struct fi_cq_entry buf = {0};
    int ret = (int)fi_cq_read(rofi->cq, &buf, 1); // ROFI-H5: ssize_t, an errno or a count
    int err =ret;
    if (ret == 1) {
        // the only completions that reach the cq are those of collectives (everything else is selective), see rofi_collective_post
        if (!rofi_transport_coll_complete(rofi, buf.op_context, 0)) {
            WARN_MSG("unexpected cq event"); // warnd
        }
    }
    else if (ret < 0 && ret != -FI_EAGAIN) {
        ROFI_TRANSPORT_ERR_MSG("rofi_transport_progress", ret);
        /* ROFI-R12: drain every pending error entry. The loop used to declare its own `ret`, so the `while` tested the outer
         * (negative) one and the loop ran once; errors piled up and each later call reported an older one. */
        if (ret == -FI_EAVAIL) {
            err = 0;
        }
        for (;;) {
            struct fi_cq_err_entry ebuf = {0};
            ret = (int)fi_cq_readerr(rofi->cq, (void *)&ebuf, 0); // ROFI-H5: ssize_t, an errno or a count
            if (ret > 0 && rofi_transport_coll_complete(rofi, ebuf.op_context, ebuf.err ? ebuf.err : EIO)) {
                // a failed collective: reported to the caller of rofi_collective_progress, not to whoever happened to make progress
                continue;
            }
            else if (ret > 0) {
                rofi_transport_print_cq_err(rofi, &ebuf);
                err = ebuf.err ? ebuf.err : EIO;
            }
            else if (ret < 0 && ret != -FI_EAGAIN) {
                ROFI_TRANSPORT_ERR_MSG("fi_cq_readerr", ret);
                return ret;
            }
            else {
                break; // ROFI-R12: no more error entries (-FI_EAGAIN)
            }
        }
        return (err);
    }
    return 0;
}

// checks the rma return status, and aborts if not -FI_EAGAIN
// note this does not try to make progress
int rofi_transport_ctx_check_err(rofi_transport_t *rofi, int err) {
  
    if (err == -FI_EAGAIN || err == -FI_EAVAIL) {
        struct fi_cq_err_entry ebuf = {0};
        rofi_mutex_lock(&rofi->lock);
        int ret = (int)fi_cq_readerr(rofi->cq, (void *)&ebuf, 0); // ROFI-H5: ssize_t, an errno or a count
        /* ROFI-R4: `ebuf.err` is a positive errno-style code, so the old `ebuf.err == -FI_EACCES` test never matched and
         * every entry read here was dropped unreported. Report any entry and return it as a negative error. */
        if (ret > 0) {
            rofi_transport_print_cq_err(rofi, &ebuf);
            rofi_mutex_unlock(&rofi->lock);
            return -(ebuf.err ? ebuf.err : FI_EIO);
        }
        rofi_mutex_unlock(&rofi->lock);
        if (ret < 0 && ret != -FI_EAGAIN) {
            ROFI_TRANSPORT_ERR_MSG("fi_cq_readerr", ret);
            return ret;
        }
    }
    else if (err) {
        ROFI_TRANSPORT_ERR_MSG("", err);
        return err;
    }
    
    return 0;
}

// checks the rma return status, and aborts if not -FI_EAGAIN
// otherwise tries to make progress
int rofi_transport_check_rma_err(rofi_transport_t *rofi, int err, rofi_deadline_t *dl) {
    if (err == -FI_EAGAIN) {
        /* ROFI-B2: a post that keeps returning -FI_EAGAIN waits for room in the provider's queues, which operations to a
         * dead peer may never give back. The retry loop counts as a wait without progress (a post that succeeds ends it). */
        if (dl != NULL && (rofi_transport_has_failed(rofi) || rofi_transport_deadline_expired(rofi, dl, 0))) {
            return rofi_transport_timed_out(rofi, "a post retried on -FI_EAGAIN");
        }
        /* ROFI-R4: no fi_cq_readerr here any more. It consumed one pending error entry and, because `ebuf.err` (positive)
         * was compared with -FI_EACCES, dropped it unreported. Progress now reads, prints and returns every entry. */
        int ret = rofi_transport_progress(rofi);
        if (ret) {
            return ret;
        }
    }
    else if (err) {
        ROFI_TRANSPORT_ERR_MSG("", err);
        return err;
    }
    return 0;
}

#ifdef __OFI_PROV_CXI__
/* ROFI-R3: how long one fi_cntr_wait may block before the waiter re-reads the counts and drains the CQ.
 * ROFI-R18: used on CXI only; verbs polls (see rofi_transport_cntr_wait_locked). */
#define ROFI_CNTR_WAIT_MS 10
#endif

/* ROFI-R3: the error count of `cntr` that the last wait on it has already reported. */
static uint64_t *rofi_transport_cntr_err_seen(rofi_transport_t *rofi, struct fid_cntr *cntr) ROFI_REQUIRES(rofi->lock) {
    if (cntr == rofi->put_cntr) {
        return &rofi->put_err_seen;
    }
    if (cntr == rofi->get_cntr) {
        return &rofi->get_err_seen;
    }
    if (cntr == rofi->send_cntr) {
        return &rofi->send_err_seen;
    }
    return &rofi->recv_err_seen;
}

/* ROFI-R19: the completed-count record of the counter whose pending count is `pending_cntr`. Chosen by the pending
 * field's address, which never changes, so the lock-free skip in rofi_transport_wait_on_cntr touches no fid. */
static _Atomic uint64_t *rofi_transport_cntr_done(rofi_transport_t *rofi, _Atomic uint64_t *pending_cntr) {
    if (pending_cntr == &rofi->pending_put_cntr) {
        return &rofi->put_done;
    }
    if (pending_cntr == &rofi->pending_get_cntr) {
        return &rofi->get_done;
    }
    if (pending_cntr == &rofi->pending_send_cntr) {
        return &rofi->send_done;
    }
    return &rofi->recv_done;
}

/* ROFI-R3: waits, with rofi->lock held, until every operation counted in `pending_cntr` when the wait starts has
 * completed, successfully or in error, and returns -FI_EIO if `cntr`'s error count has grown since the last wait on it
 * reported errors (0 otherwise).
 * The old loop waited for the *success* count to reach the number of posted operations, so once any operation failed it
 * never finished: fi_cntr_wait(..., -1) blocked for good (the util counter returns -FI_EAVAIL only when the error count
 * moves during the call), the error count was read once and never used, and a shadowing `ret` discarded the results.
 * Failed operations now count as completed, the wait is bounded so the counts are re-read, and errors are returned.
 * This replaces rofi_transport_locked_ctx_check_err, whose only callers were the two old wait loops.
 * ROFI-R18: the wait polls the counters and the CQ instead of sleeping in fi_cntr_wait (CXI excepted).
 * ROFI-TSA: annotated as it is (R3): the whole wait runs with rofi->lock held, which REQUIRES states but cannot flag,
 * since the analysis has no notion of blocking. No annotation had to work around it. */
static int rofi_transport_cntr_wait_locked(rofi_transport_t *rofi, _Atomic uint64_t *pending_cntr, struct fid_cntr *cntr) ROFI_REQUIRES(rofi->lock) {
    uint64_t *err_seen = rofi_transport_cntr_err_seen(rofi, cntr);
    uint64_t target = atomic_load_explicit(pending_cntr, memory_order_relaxed);
    uint64_t errs;
    rofi_deadline_t dl = {0}; // ROFI-B2

    /* ROFI-B2: once a wait has timed out, the operations it waited for are lost, so every later wait would only run out
     * its deadline again; fail at once instead. */
    if (rofi_transport_has_failed(rofi)) {
        return -FI_ETIMEDOUT;
    }
    DEBUG_MSG("Waiting on cntr %p for %" PRIu64 " completions", (void *)cntr, target);
    for (;;) {
        uint64_t succ = fi_cntr_read(cntr);
        errs = fi_cntr_readerr(cntr);
        if (succ + errs >= target) {
            break;
        }
        /* ROFI-B2: progress is the number of operations completed on this counter, successfully or not. rofi->lock is
         * held for the whole wait, so nothing is posted meanwhile: a count that stays put for the whole deadline means
         * the remaining operations (target - succ - errs of them) are not completing at all. `done` is not raised on
         * this path (ROFI-R19), so no later wait can skip over the lost operations. */
        if (rofi_transport_deadline_expired(rofi, &dl, succ + errs)) {
            ERR_MSG("counter wait: %" PRIu64 " of %" PRIu64 " operation(s) completed (%" PRIu64 " in error)", succ + errs,
                    target, errs);
            return rofi_transport_timed_out(rofi, "a counter wait (rofi_wait, a blocking put/get or send/recv)");
        }
#ifdef __OFI_PROV_CXI__
        /* ROFI-R18: CXI keeps the bounded sleeping wait unchanged (compile-only here; not measured). */
        // the threshold counts successes only; operations that failed are made up for by the error count
        int ret = fi_cntr_wait(cntr, target - errs, ROFI_CNTR_WAIT_MS);
        if (ret && ret != -FI_ETIMEDOUT && ret != -FI_EAVAIL && ret != -FI_EAGAIN) {
            DEBUG_MSG("fi_cntr_wait: %d, polling instead", ret);
        }
#endif
        /* ROFI-R18: on verbs (and any non-CXI provider) the wait polls: fi_cntr_read / fi_cntr_readerr above and
         * fi_cq_read in progress drive the manual progress, with rofi->lock still held for the whole wait (ROFI-LOCK1:
         * kept), so no operation can be posted meanwhile and the entry-time target stays correct. The old
         * fi_cntr_wait(..., 10 ms) slept on the counter's fd wait object (epoll + interrupt wakeup, signal-socket
         * read/write) and added 25-60% to every blocking operation on verbs while saving no CPU. Error accounting
         * (error counter, CQ error entries, -FI_EIO) is unchanged. */
        // completes collectives and prints the CQ error entries of failed operations; the counts above decide the result
        (void)rofi_transport_progress(rofi);
    }

    /* ROFI-R19: every operation counted up to `target` has completed. Recorded for the skip in
     * rofi_transport_wait_on_cntr; only ever raised, and only here, under rofi->lock. The release store pairs with the
     * skip's acquire load, so a thread that skips sees what this wait saw complete (a get's destination data). */
    _Atomic uint64_t *done = rofi_transport_cntr_done(rofi, pending_cntr);
    if (atomic_load_explicit(done, memory_order_relaxed) < target) {
        atomic_store_explicit(done, target, memory_order_release);
    }

    if (errs > *err_seen) {
        ERR_MSG("%" PRIu64 " operation(s) completed in error since the last wait on this counter", errs - *err_seen);
        *err_seen = errs;
        return -FI_EIO;
    }
    return 0;
}

int rofi_transport_locked_wait_on_cntr(rofi_transport_t *rofi, _Atomic uint64_t *pending_cntr, struct fid_cntr *cntr) ROFI_REQUIRES(rofi->lock) {
    return rofi_transport_cntr_wait_locked(rofi, pending_cntr, cntr); // ROFI-R3
}

int rofi_transport_wait_on_cntr(rofi_transport_t *rofi, _Atomic uint64_t *pending_cntr, struct fid_cntr *cntr) {
    /* ROFI-R19: skip the wait, without taking the lock, when nothing has been counted on this counter since a wait saw
     * everything up to `done` complete (that wait reported any errors, R3). Sound under three conditions:
     *  (A1) whatever the caller waits for must happen-before this call: posted earlier by this thread, or by another
     *       thread that synchronised with this one (a mutex, or an acquire/release or seq_cst atomic). A post that is
     *       merely earlier in wall-clock time, with no such synchronisation, may not be covered; the lock-held wait
     *       covered it.
     *  (A2) the counting invariants: every operation on the put/get/send/recv counters is posted through the counted
     *       paths, which raise the pending count under rofi->lock in the same critical section as the post; nothing
     *       else completes on these counters; done <= pending always. A post outside those paths breaks the skip.
     *  (A3) a skipped wait makes no libfabric call, so it drives no progress. A caller that needs progress without
     *       waiting for anything (spinning on rofi_wait for a remote effect) must call rofi_flush.
     * Under A1 the post's pending increment happens-before the relaxed load below, so pending > done whenever the
     * caller has something outstanding. */
    if (atomic_load_explicit(pending_cntr, memory_order_relaxed) <=
        atomic_load_explicit(rofi_transport_cntr_done(rofi, pending_cntr), memory_order_acquire)) {
        return 0;
    }
    /* ROFI-R3: the lock is still held for the whole wait, as before (dropping it between bounded waits is a concurrency
     * change left to the maintainers); the wait itself now ends when an operation fails. */
    rofi_mutex_lock(&rofi->lock);
    // ROFI-R10: rofi_finit may have closed the transport (under this lock) since the caller read `cntr`
    int ret = rofi->cq != NULL ? rofi_transport_cntr_wait_locked(rofi, pending_cntr, cntr) : 0;
    rofi_mutex_unlock(&rofi->lock);
    return ret;
}

// Collective joins complete through the endpoint's single event queue, and two joins can be in flight at once (the
// memory-region exchange and an application group), so a waiter can read the completion of the other one. It parks that
// completion here, by context, and each waiter checks here before reading the queue; otherwise the other join would
// never see its event (and this one would fail). Both are called with rofi->lock held.
static void rofi_transport_park_join(rofi_transport_t *rofi, void *context) ROFI_REQUIRES(rofi->lock) {
    for (int i = 0; i < ROFI_JOIN_DONE_SLOTS; i++) {
        if (rofi->join_done[i] == NULL) {
            rofi->join_done[i] = context;
            return;
        }
    }
    ERR_MSG("no room to park a join completion for context %p", context);
}

static int rofi_transport_take_join(rofi_transport_t *rofi, void *context) ROFI_REQUIRES(rofi->lock) {
    for (int i = 0; i < ROFI_JOIN_DONE_SLOTS; i++) {
        if (rofi->join_done[i] == context) {
            rofi->join_done[i] = NULL;
            return 1;
        }
    }
    return 0;
}

int rofi_transport_wait_on_event(rofi_transport_t *rofi, uint32_t event, void *context) {
    uint32_t ev;
    struct fi_eq_entry entry;
    rofi_deadline_t dl = {0}; // ROFI-B2
    uint64_t events = 0;      // ROFI-B2: progress, the number of events read

    while (true) {
        if (event == FI_JOIN_COMPLETE && context && rofi_transport_take_join(rofi, context)) {
            return 0;
        }
        if (rofi_transport_has_failed(rofi) || rofi_transport_deadline_expired(rofi, &dl, events)) { // ROFI-B2
            return rofi_transport_timed_out(rofi, "an event-queue wait (collective join)");
        }
        int ret = (int)fi_eq_read(rofi->eq, &ev, &entry, sizeof(entry), 0); // ROFI-H5: ssize_t, an errno or a count
        if (ret >= 0) { // we got an event
            events++;
            if (ev == event) {
                if (!context || (context == entry.context)) {
                    return 0;
                }
                else if (ev == FI_JOIN_COMPLETE) {
                    rofi_transport_park_join(rofi, entry.context); // another join's completion: keep it for its waiter
                }
                else {
                    return -FI_EOTHER;
                }
            }
        }
        else if (ret != -FI_EAGAIN) {
            ROFI_TRANSPORT_ERR_MSG("fi_eq_read", ret);
            return ret;
        }
        ret = rofi_transport_progress(rofi);
        if (ret) {
            return ret;
        }
    }
}

int rofi_transport_wait_on_context_comp(rofi_transport_t *rofi, void *context) {
    DEBUG_MSG("Waiting on context comp %p", context);
    rofi_deadline_t dl = {0}; // ROFI-B2
    uint64_t entries = 0;     // ROFI-B2: progress, the number of CQ entries (completions or errors) read

    while (true) {
        if (rofi_transport_has_failed(rofi) || rofi_transport_deadline_expired(rofi, &dl, entries)) { // ROFI-B2
            return rofi_transport_timed_out(rofi, "a completion-queue wait (collective MR exchange)");
        }
        struct fi_cq_entry buf = {0}; // ROFI-L5: cleared before every read; a stale op_context used to be handled again
        int ret = (int)fi_cq_read(rofi->cq, &buf, 1); // ROFI-H5: ssize_t, an errno or a count
        if (ret > 0 || ret == -FI_EAVAIL) {
            entries++;
        }
        if (ret < 0 && ret != -FI_EAGAIN) {
            if (ret == -FI_EAVAIL) {
                struct fi_cq_err_entry err_entry = {0};
                ret = (int)fi_cq_readerr(rofi->cq, &err_entry, 0); // ROFI-H5: ssize_t, an errno or a count
                /* ROFI-R4 / ROFI-L5: `err_entry.err` is positive, so the old `== -FI_EACCES` test never matched: the entry was
                 * dropped and, when it was this wait's own operation, the wait spun forever. Now our own failure is returned,
                 * a failed rofi_collective_post is handed to its request, and any other entry is printed. */
                if (ret > 0) {
                    int err = err_entry.err ? err_entry.err : FI_EIO;
                    if (err_entry.op_context == context) {
                        rofi_transport_print_cq_err(rofi, &err_entry);
                        return -err;
                    }
                    if (!rofi_transport_coll_complete(rofi, err_entry.op_context, err)) {
                        rofi_transport_print_cq_err(rofi, &err_entry);
                    }
                }
                else if (ret < 0 && ret != -FI_EAGAIN) {
                    ROFI_TRANSPORT_ERR_MSG("fi_cq_readerr", ret);
                    return ret;
                }
                continue;
            }
            else{
                ROFI_TRANSPORT_ERR_MSG("fi_cq_read", ret);
                return ret;
            }
        }
        if (buf.op_context && buf.op_context == context) {
            return 0;
        }
        else if (buf.op_context) {
            // not ours: it is the completion of a collective issued through rofi_collective_post, hand it over
            if (!rofi_transport_coll_complete(rofi, buf.op_context, 0)) {
                DEBUG_MSG("Unexpected context comp %p != %p", buf.op_context, context);
            }
        }
    }
}

int rofi_transport_put_inject(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, fi_addr_t pe, const void *src_addr, size_t len) {
    rofi_mutex_lock(&rofi->lock);
    atomic_max_u64(&rofi->pending_put_cntr, fi_cntr_read(rofi->put_cntr));

    DEBUG_MSG("fi_inject_write %p %p %zu %" PRIu64 " 0x%" PRIx64 " 0x%" PRIx64 " pending_put_cntr=%" PRIu64, (void *)rofi->ep, src_addr, len, (uint64_t)pe, (uint64_t)rma_iov->addr, (uint64_t)rma_iov->key, (uint64_t)rofi->pending_put_cntr); // ROFI-H1: format matches the argument type
    int ret = (int)fi_inject_write(rofi->ep, src_addr, len, pe, rma_iov->addr, rma_iov->key); // ROFI-H5: ssize_t, an errno or a count
    rofi_deadline_t eagain_dl = {0}; // ROFI-B2
    while (ret) { // retry while FI_EAGAIN
        ret = rofi_transport_check_rma_err(rofi, ret, &eagain_dl);
        if (ret) {
            rofi_mutex_unlock(&rofi->lock);
            return ret;
        }
        ret = (int)fi_inject_write(rofi->ep, src_addr, len, pe, rma_iov->addr, rma_iov->key); // ROFI-H5: ssize_t, an errno or a count
    }
    atomic_fetch_add_explicit(&rofi->pending_put_cntr, 1, memory_order_relaxed); // ensure visibility
    rofi_mutex_unlock(&rofi->lock);
    DEBUG_MSG("fi_inject_write done %p %p %zu %" PRIu64 " 0x%" PRIx64 " 0x%" PRIx64 " pending_put_cntr=%" PRIu64, (void *)rofi->ep, src_addr, len, (uint64_t)pe, (uint64_t)rma_iov->addr, (uint64_t)rma_iov->key, (uint64_t)rofi->pending_put_cntr); // ROFI-H1: format matches the argument type
    return 0;
}

int rofi_transport_put_large(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, fi_addr_t pe, const void *src_addr, size_t len, void *desc, void *context) {

    uint8_t *src_cur_addr = (uint8_t *)src_addr;
    uint8_t *src_end_addr = src_cur_addr + len;
    uint64_t dst_cur_addr = (uint64_t)rma_iov->addr;
    rofi_mutex_lock(&rofi->lock);
    
    atomic_max_u64(&rofi->pending_put_cntr, fi_cntr_read(rofi->put_cntr));
    DEBUG_MSG("fi_write %p %p %lu %" PRIu64 " 0x%" PRIx64 " 0x%" PRIx64 " pending_put_cntr=%" PRIu64, (void *)rofi->ep, (void *)src_cur_addr, (unsigned long)len, (uint64_t)pe, (uint64_t)rma_iov->addr, (uint64_t)rma_iov->key, (uint64_t)rofi->pending_put_cntr); // ROFI-H1: format matches the argument type
    while (src_cur_addr < src_end_addr) {
        uint64_t cur_len = MIN((uint64_t)(src_end_addr - src_cur_addr), rofi->desc.max_message_size); // ROFI-H5: end >= cur in the loop
        

        int ret = (int)fi_write(rofi->ep, src_cur_addr, cur_len, desc, pe, dst_cur_addr, rma_iov->key, context); // ROFI-H5

        rofi_deadline_t eagain_dl = {0}; // ROFI-B2
        while (ret) { // retry while FI_EAGAIN
            ret = rofi_transport_check_rma_err(rofi, ret, &eagain_dl);
            if (ret) {
                rofi_mutex_unlock(&rofi->lock);
                return ret;
            }
            ret = (int)fi_write(rofi->ep, src_cur_addr, cur_len, desc, pe, dst_cur_addr, rma_iov->key, context); // ROFI-H5
        }
        atomic_fetch_add_explicit(&rofi->pending_put_cntr, 1, memory_order_relaxed);
        src_cur_addr += cur_len;
        dst_cur_addr += cur_len;
    }
    rofi_mutex_unlock(&rofi->lock);
    DEBUG_MSG("fi_write %p %p %lu %" PRIu64 " 0x%" PRIx64 " 0x%" PRIx64 " pending_put_cntr=%" PRIu64, (void *)rofi->ep, src_addr, (unsigned long)len, (uint64_t)pe, (uint64_t)rma_iov->addr, (uint64_t)rma_iov->key, (uint64_t)rofi->pending_put_cntr); // ROFI-H1: format matches the argument type
    return 0;
}

// for PE need to check if using FI_AV_MAP, and then index into that
int rofi_transport_put(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, const void *src_addr, size_t len, void *desc, void *context) {
    if (len < rofi->desc.inject_size) {
        return rofi_transport_put_inject(rofi, rma_iov, rofi->remote_addrs[pe], src_addr, len);
    }
    else {
        return rofi_transport_put_large(rofi, rma_iov, rofi->remote_addrs[pe], src_addr, len, desc, context);
    }
}

int rofi_transport_put_wait_all(rofi_transport_t *rofi) {
    return rofi_transport_wait_on_cntr(rofi, &rofi->pending_put_cntr, rofi->put_cntr);
}

int rofi_transport_get_small(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, void *dst_addr, size_t len, void *desc, void *context) {

    rofi_mutex_lock(&rofi->lock);
    atomic_max_u64(&rofi->pending_get_cntr, fi_cntr_read(rofi->get_cntr));
    int ret = (int)fi_read(rofi->ep, dst_addr, len, desc, pe, rma_iov->addr, rma_iov->key, context); // ROFI-H5
    rofi_deadline_t eagain_dl = {0}; // ROFI-B2
    while (ret) { // retry while FI_EAGAIN
        ret = rofi_transport_check_rma_err(rofi, ret, &eagain_dl);
        if (ret) {
            rofi_mutex_unlock(&rofi->lock); // ROFI-R1: this error return used to leave rofi->lock held, deadlocking every later ROFI call on the PE
            return ret;
        }
        ret = (int)fi_read(rofi->ep, dst_addr, len, desc, pe, rma_iov->addr, rma_iov->key, context); // ROFI-H5
    }
    atomic_fetch_add_explicit(&rofi->pending_get_cntr, 1, memory_order_relaxed);
    rofi_mutex_unlock(&rofi->lock);
    return 0;
}

int rofi_transport_get_large(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, void *dst_addr, size_t len, void *desc, void *context) {
    uint64_t src_cur_addr = (uint64_t)rma_iov->addr;

    uint8_t *dst_cur_addr = (uint8_t *)dst_addr;
    uint8_t *dst_end_addr = dst_cur_addr + len;
    rofi_mutex_lock(&rofi->lock);
    atomic_max_u64(&rofi->pending_get_cntr, fi_cntr_read(rofi->get_cntr));
    while (dst_cur_addr < dst_end_addr) {
        uint64_t cur_len = MIN((uint64_t)(dst_end_addr - dst_cur_addr), rofi->desc.max_message_size); // ROFI-H5
        int ret = (int)fi_read(rofi->ep, dst_cur_addr, cur_len, desc, pe, src_cur_addr, rma_iov->key, context); // ROFI-H5
        rofi_deadline_t eagain_dl = {0}; // ROFI-B2
        while (ret) { // retry while FI_EAGAIN
            ret = rofi_transport_check_rma_err(rofi, ret, &eagain_dl);
            if (ret) {
                rofi_mutex_unlock(&rofi->lock); // ROFI-R1: this error return used to leave rofi->lock held, deadlocking every later ROFI call on the PE
                return ret;
            }
            ret = (int)fi_read(rofi->ep, dst_cur_addr, cur_len, desc, pe, src_cur_addr, rma_iov->key, context); // ROFI-H5
            
        }
        atomic_fetch_add_explicit(&rofi->pending_get_cntr, 1, memory_order_relaxed);
        src_cur_addr += cur_len;
        dst_cur_addr += cur_len;
    }
    rofi_mutex_unlock(&rofi->lock);
    return 0;
}

int rofi_transport_get(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, void *dst_addr, size_t len, void *desc, void *context) {
    if (len < rofi->desc.max_message_size) {
        return rofi_transport_get_small(rofi, rma_iov, rofi->remote_addrs[pe], dst_addr, len, desc, context);
    }
    else {
        return rofi_transport_get_large(rofi, rma_iov, rofi->remote_addrs[pe], dst_addr, len, desc, context);
    }
}

int rofi_transport_get_wait_all(rofi_transport_t *rofi) {
    return rofi_transport_wait_on_cntr(rofi, &rofi->pending_get_cntr, rofi->get_cntr);
}

int rofi_transport_atomic(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, const void *value, size_t count,
                          enum fi_datatype datatype, enum fi_op op, void *value_desc, void *context) {
    rofi_mutex_lock(&rofi->lock);
    atomic_max_u64(&rofi->pending_put_cntr, fi_cntr_read(rofi->put_cntr));

    int ret = (int)fi_atomic(rofi->ep, value, count, value_desc, rofi->remote_addrs[pe], rma_iov->addr, rma_iov->key, // ROFI-H5
                        datatype, op, context);
    rofi_deadline_t eagain_dl = {0}; // ROFI-B2
    while (ret) {
        ret = rofi_transport_check_rma_err(rofi, ret, &eagain_dl);
        if (ret) {
            rofi_mutex_unlock(&rofi->lock);
            return ret;
        }
        ret = (int)fi_atomic(rofi->ep, value, count, value_desc, rofi->remote_addrs[pe], rma_iov->addr, rma_iov->key, // ROFI-H5
                        datatype, op, context);
    }
    atomic_fetch_add_explicit(&rofi->pending_put_cntr, 1, memory_order_relaxed);
    rofi_mutex_unlock(&rofi->lock);
    return 0;
}

int rofi_transport_atomic_fetch(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, const void *value, void *result,
                                size_t count, enum fi_datatype datatype, enum fi_op op, void *value_desc,
                                void *result_desc, void *context) {
    rofi_mutex_lock(&rofi->lock);
    atomic_max_u64(&rofi->pending_get_cntr, fi_cntr_read(rofi->get_cntr));

    int ret = (int)fi_fetch_atomic(rofi->ep, value, count, value_desc, result, result_desc, rofi->remote_addrs[pe], // ROFI-H5
                              rma_iov->addr, rma_iov->key, datatype, op, context);
    rofi_deadline_t eagain_dl = {0}; // ROFI-B2
    while (ret) {
        ret = rofi_transport_check_rma_err(rofi, ret, &eagain_dl);
        if (ret) {
            rofi_mutex_unlock(&rofi->lock);
            return ret;
        }
        ret = (int)fi_fetch_atomic(rofi->ep, value, count, value_desc, result, result_desc, rofi->remote_addrs[pe], // ROFI-H5
                              rma_iov->addr, rma_iov->key, datatype, op, context);
    }
    atomic_fetch_add_explicit(&rofi->pending_get_cntr, 1, memory_order_relaxed);
    rofi_mutex_unlock(&rofi->lock);
    return 0;
}

int rofi_transport_compare_atomic(rofi_transport_t *rofi, struct fi_rma_iov *rma_iov, uint64_t pe, const void *value,
                                  const void *compare, void *result, size_t count, enum fi_datatype datatype, enum fi_op op,
                                  void *value_desc, void *compare_desc, void *result_desc, void *context) {
    rofi_mutex_lock(&rofi->lock);
    atomic_max_u64(&rofi->pending_get_cntr, fi_cntr_read(rofi->get_cntr) );

    int ret = (int)fi_compare_atomic(rofi->ep, value, count, value_desc, compare, compare_desc, result, result_desc, // ROFI-H5
                                rofi->remote_addrs[pe], rma_iov->addr, rma_iov->key, datatype, op, context);
    rofi_deadline_t eagain_dl = {0}; // ROFI-B2
    while (ret) {
        ret = rofi_transport_check_rma_err(rofi, ret, &eagain_dl);
        if (ret) {
            rofi_mutex_unlock(&rofi->lock);
            return ret;
        }
        ret = (int)fi_compare_atomic(rofi->ep, value, count, value_desc, compare, compare_desc, result, result_desc, // ROFI-H5
                                rofi->remote_addrs[pe], rma_iov->addr, rma_iov->key, datatype, op, context);
    }
    atomic_fetch_add_explicit(&rofi->pending_get_cntr, 1, memory_order_relaxed);
    rofi_mutex_unlock(&rofi->lock);
    return 0;
}

int rofi_transport_send(rofi_transport_t *rofi, void *buf, size_t len, uint64_t pe) {
    rofi_mutex_lock(&rofi->lock);
    uint64_t finish_flag = 0;
    int ret = (int)fi_send(rofi->ep, buf, len, NULL, rofi->remote_addrs[pe], &finish_flag); // ROFI-H5: ssize_t, an errno or a count
    rofi_deadline_t eagain_dl = {0}; // ROFI-B2
    while (ret) { // retry while FI_EAGAIN
        ret = rofi_transport_check_rma_err(rofi, ret, &eagain_dl);
        if (ret) {
            rofi_mutex_unlock(&rofi->lock);
            return ret;
        }
        ret = (int)fi_send(rofi->ep, buf, len, NULL, rofi->remote_addrs[pe], &finish_flag); // ROFI-H5: ssize_t, an errno or a count
    }
    /* ROFI-R3: count the send only once it is posted (a failed post used to leave a phantom count that later waits never
     * reached) and return the wait's result (it was ignored). */
    atomic_fetch_add_explicit(&rofi->pending_send_cntr, 1, memory_order_relaxed);
    ret = rofi_transport_locked_wait_on_cntr(rofi, &rofi->pending_send_cntr, rofi->send_cntr);
    rofi_mutex_unlock(&rofi->lock);

    return ret;
}

// we actually need to make this async, so store the finish flag in a hashmap, that we can use to check on subsequent calls
int rofi_transport_recv(rofi_transport_t *rofi, void *buf, size_t len) {
    rofi_mutex_lock(&rofi->lock);
    uint64_t finish_flag = 0;
    int ret = (int)fi_recv(rofi->ep, buf, len, NULL, 0, &finish_flag); // ROFI-H5: ssize_t, an errno or a count
    rofi_deadline_t eagain_dl = {0}; // ROFI-B2
    while (ret) { // retry while FI_EAGAIN
        ret = rofi_transport_check_rma_err(rofi, ret, &eagain_dl);
        if (ret) {
            rofi_mutex_unlock(&rofi->lock);
            return ret;
        }
        ret = (int)fi_recv(rofi->ep, buf, len, NULL, 0, &finish_flag); // ROFI-H5: ssize_t, an errno or a count
    }
    /* ROFI-R3: count the receive only once it is posted and return the wait's result (see rofi_transport_send). */
    atomic_fetch_add_explicit(&rofi->pending_recv_cntr, 1, memory_order_relaxed);
    ret = rofi_transport_locked_wait_on_cntr(rofi, &rofi->pending_recv_cntr, rofi->recv_cntr);
    rofi_mutex_unlock(&rofi->lock);

    return ret;
}

// New function to be used only during rofi_init_internal to exchange addressing information 
// for the rofi.mr used for subsequent exchanges, barriers, etc.
int rofi_transport_exchange_init_mr_info(rofi_transport_t *rofi, rofi_mr_desc *mr) {

    struct fi_rma_iov rma_iov;
    rma_iov.addr = (uint64_t)mr->start;
    rma_iov.key = fi_mr_key(mr->fid);
    DEBUG_MSG("Exchanging initialization (rofi.mr) MR Info (key: 0x%lx, addr: 0x%lx)....", rma_iov.key, rma_iov.addr);

    /* ROFI-H24: exchanged into a scratch array and copied under mr_lock, as the other exchanges do, so that iov[] of a
     * region in mr_tab is only ever written under mr_lock's write side (init is single-threaded, so this one is for the
     * invariant, not for a race). */
    struct fi_rma_iov *all = (struct fi_rma_iov *)calloc(rofi->desc.nodes, sizeof(struct fi_rma_iov));
    if (all == NULL) {
        ERR_MSG("Error allocating memory for the initial MR exchange. Aborting!");
        return -ENOMEM;
    }
    int ret = rt_exchange_data("mr_init_info", &rma_iov, sizeof(struct fi_rma_iov), all, rofi->desc.nid, rofi->desc.nodes);
    if (ret) {
        ERR_MSG("Error exchanging info for memory region alloc buffer. Aborting!");
        free(all);
        return ret;
    }
    rofi_rwlock_wrlock(&rofi->mr_lock);
    memcpy(mr->iov, all, rofi->desc.nodes * sizeof(struct fi_rma_iov));
    rofi_rwlock_unlock(&rofi->mr_lock);
    free(all);

#ifdef _DEBUG
    for (unsigned int i = 0; i < rofi->desc.nodes; i++) { // ROFI-H5
        DEBUG_MSG("\t Results of exchanging inital MR info: Node: %u Key: 0x%lx Addr: 0x%lx", i, mr->iov[i].key, mr->iov[i].addr);
    }
#endif
    return 0;
}

/* ROFI-B3: on one PE there is nobody to exchange with, and the exchange used to be skipped altogether, so a region had no
 * entry for this PE (key 0, address 0): every put, get and atomic to self was refused ("No address found", "No Key
 * found"). This PE's entry is what the exchange would have produced: its own start address and key. Written under
 * mr_lock, like the exchanges' copies (ROFI-H24). */
static void rofi_transport_set_self_iov(rofi_transport_t *rofi, rofi_mr_desc *mr) ROFI_EXCLUDES(rofi->lock, rofi->mr_lock) {
    rofi_rwlock_wrlock(&rofi->mr_lock);
    mr->iov[rofi->desc.nid].addr = (uint64_t)(uintptr_t)mr->start;
    mr->iov[rofi->desc.nid].key = fi_mr_key(mr->fid);
    rofi_rwlock_unlock(&rofi->mr_lock);
}

/* REG-ERR1: the MR exchanges below take a NULL `mr` from a PE whose allocation or registration failed. That PE sends the
 * failed-entry marker (an entry with address 0; no region starts at 0) and every PE of the exchange then returns
 * ROFI_EXCHANGE_PEER_FAILED instead of the other PEs waiting forever or using a half-made region. */
#define ROFI_EXCHANGE_PEER_FAILED (-FI_ECANCELED)

int rofi_transport_exchange_mr_info(rofi_transport_t *rofi, rofi_mr_desc *mr) {
    if (rofi->desc.nodes == 1) {
        if (mr == NULL) { // REG-ERR1
            return ROFI_EXCHANGE_PEER_FAILED;
        }
        rofi_transport_set_self_iov(rofi, mr); // ROFI-B3
        return 0;
    }

    //create an array from 0..num_pes-1 to represent all PEs for the sub barrier
    uint64_t *pes = (uint64_t *)malloc(rofi->desc.nodes * sizeof(uint64_t));
    if (pes == NULL) { // ROFI-H25: was written unchecked (NULL dereference when the allocation fails)
        ERR_MSG("malloc failed");
        return -ENOMEM;
    }
    for (uint64_t i = 0; i < rofi->desc.nodes; i++) {
        pes[i] = i;
    }

    int ret = rofi_transport_sub_exchange_mr_info(rofi, mr, pes, rofi->desc.nodes);
    free(pes);
    return ret;


//     struct fi_rma_iov rma_iov;
//     rma_iov.addr = (uint64_t)mr->start;
//     rma_iov.key = fi_mr_key(mr->fid);
//     DEBUG_MSG("Exchanging MR Info (key: 0x%lx, addr: 0x%lx)....", rma_iov.key, rma_iov.addr);

//     int ret = rt_exchange_data("mr_info", &rma_iov, sizeof(struct fi_rma_iov), mr->iov, rofi->desc.nid, rofi->desc.nodes);
//     if (ret) {
//         ERR_MSG("Error exchanging info for memory region alloc buffer. Aborting!");
//         return ret;
//     }

// #ifdef _DEBUG
//     for (int i = 0; i < rofi->desc.nodes; i++) {
//         DEBUG_MSG("\t Node: %d Key: 0x%lx Addr: 0x%lx", i, mr->iov[i].key, mr->iov[i].addr);
//     }
// #endif
//     return 0;
}

// for use when FI_COLLECTIVE not available
int rofi_transport_sub_exchange_mr_info_manual(rofi_transport_t *rofi, rofi_mr_desc *mr, uint64_t *pes, uint64_t num_pes) {
    if (num_pes == 0) {
        ERR_MSG("Cannot exchange MR info with an empty PE set");
        return -EINVAL;
    }

    uint64_t global_me = rofi->desc.nid; // ROFI-H5: PE ids are compared with and stored as uint64_t
    uint64_t team_me = global_me;
    int found_me = pes == NULL;
    if (pes != NULL) { // doing sub barrier, figure out team pe id
        for (uint64_t i = 0; i < num_pes; i++) {
            if (pes[i] == global_me) {
                team_me = i;
                found_me = 1;
                break;
            }
        }
    }
    if (!found_me) {
        ERR_MSG("PE %" PRIu64 " is not part of the MR-info exchange", global_me);
        return -EINVAL;
    }

    // rofi->sub_alloc_buf, sub_alloc_barrier_buf, and sub_alloc_barrier_id are single
    // process-wide scratch fields on the shared rofi_transport_t (see rofi_internal.h).
    // Two concurrent calls to this function (e.g. from separate lamellar worker threads
    // each allocating a memory region) race on that shared state: one call's write/barrier
    // can be clobbered by another's before the corresponding rofi_get_internal reads land,
    // silently producing a zero-valued iov entry instead of an error. Serialize the whole
    // exchange on a dedicated lock to prevent that.
    if (rofi->sub_alloc_seq_sent == NULL || rofi->sub_alloc_seq_recvd == NULL) { // ROFI-R7: set up by rofi_init_internal
        ERR_MSG("MR-info exchange used before its barrier state was set up");
        return -EINVAL;
    }
    rofi_mutex_lock(&rofi->sub_alloc_lock);

    struct fi_rma_iov *sub_alloc_buf = rofi->sub_alloc_buf;
    sub_alloc_buf[global_me].addr = mr ? (uint64_t)mr->start : 0; // REG-ERR1: 0 is the failed-entry marker
    sub_alloc_buf[global_me].key = mr ? fi_mr_key(mr->fid) : 0;
    DEBUG_MSG("Placing mr info (key: 0x%lx, addr: 0x%lx)... at local address: %p", sub_alloc_buf[global_me].key, sub_alloc_buf[global_me].addr, &sub_alloc_buf[global_me]);
    // ROFI-R7: per-peer barrier tokens (see rofi_transport_dissemination_barrier); sub_alloc_barrier_id is no longer used
    int ret = rofi_transport_dissemination_barrier(rofi, NULL, rofi->sub_alloc_barrier_buf, pes, team_me, num_pes,
                                                   rofi->sub_alloc_seq_sent, rofi->sub_alloc_seq_recvd);
    if (ret) {
        rofi_mutex_unlock(&rofi->sub_alloc_lock);
        return ret;
    }

    for (uint64_t pe = team_me + 1; pe < num_pes; pe++) {
        uint64_t global_pe = pes == NULL ? pe : pes[pe];
        void *src = (void *)&sub_alloc_buf[global_pe]; // this will be translated to the remote PE
        void *dst = src;                               // this will be our local data

        ret = rofi_get_internal(dst, src, sizeof(struct fi_rma_iov), (unsigned int)global_pe, 0); // ROFI-H5: global_pe < nodes
        if (ret) {
            rofi_mutex_unlock(&rofi->sub_alloc_lock);
            return ret;
        }
    }
    for (uint64_t pe = 0; pe < team_me; pe++) {
        uint64_t global_pe = pes == NULL ? pe : pes[pe];
        void *src = (void *)&sub_alloc_buf[global_pe]; // this will be translated to the remote PE
        void *dst = src;                               // this will be our local data

        ret = rofi_get_internal(dst, src, sizeof(struct fi_rma_iov), (unsigned int)global_pe, 0); // ROFI-H5: global_pe < nodes
        if (ret) {
            rofi_mutex_unlock(&rofi->sub_alloc_lock);
            return ret;
        }
    }
    ret = rofi_transport_get_wait_all(rofi);
    if (ret) {
        ERR_MSG("\t Error waiting for get");
        rofi_mutex_unlock(&rofi->sub_alloc_lock);
        return ret;
    }
    /* ROFI-H24: the region is already in mr_tab (mr_add put it there), and mr_lookup_from_remote reads every region's
     * iov[] under mr_lock's read side, so the copy takes the write side: the lookups see the whole set of entries or
     * none of it, never a torn or half-written one. The order sub_alloc_lock -> mr_lock is not new (the gets above look
     * up rofi->mr under it), and rofi->lock is not held here. */
    int failed = mr == NULL; // REG-ERR1: did any PE (this one included) send the failed-entry marker?
    for (uint64_t pe = 0; pe < num_pes && !failed; pe++) {
        uint64_t global_pe = pes == NULL ? pe : pes[pe];
        if (sub_alloc_buf[global_pe].addr == 0) {
            ERR_MSG("PE %" PRIu64 " could not allocate or register its memory region", global_pe);
            failed = 1;
        }
    }
    if (!failed) {
        rofi_rwlock_wrlock(&rofi->mr_lock);
        for (uint64_t pe = 0; pe < num_pes; pe++) {
            uint64_t global_pe = pes == NULL ? pe : pes[pe];
            mr->iov[global_pe] = sub_alloc_buf[global_pe];
            DEBUG_MSG("i: %" PRIu64 "(pe: %" PRIu64 "), addr: 0x%" PRIx64 ", key: 0x%" PRIx64, pe, global_pe, (uint64_t)sub_alloc_buf[global_pe].addr, (uint64_t)sub_alloc_buf[global_pe].key); // ROFI-H1: format matches the argument type
        }
        rofi_rwlock_unlock(&rofi->mr_lock);
    }
    ret = rofi_transport_dissemination_barrier(rofi, NULL, rofi->sub_alloc_barrier_buf, pes, team_me, num_pes,
                                               rofi->sub_alloc_seq_sent, rofi->sub_alloc_seq_recvd); // ROFI-R7
    rofi_mutex_unlock(&rofi->sub_alloc_lock);
    return ret ? ret : (failed ? ROFI_EXCHANGE_PEER_FAILED : 0);
}

// libfabric's coll provider has 256 group ids per endpoint (see rofi_coll_group) and never gives one back, so past that a new
// join would mark a bit beyond its mask and corrupt memory. Groups are kept per distinct PE set, so this takes more than ~250
// different sub-teams; fail the join cleanly instead. Called with rofi->lock held.
#define ROFI_MAX_COLL_GROUPS 250
static int rofi_transport_coll_group_room(rofi_transport_t *rofi) ROFI_REQUIRES(rofi->lock) {
    int count = 0;
    for (struct rofi_coll_group *grp = rofi->coll_groups; grp != NULL; grp = grp->next) {
        count++;
    }
    if (count >= ROFI_MAX_COLL_GROUPS) {
        ERR_MSG("cannot join another collective group: %d distinct PE sets already have one (libfabric's coll provider has 256 group ids per endpoint)", count);
        return -FI_ENOSPC;
    }
    return 0;
}

// Returns the joined collective group over `pes`, joining it the first time. Called with rofi->lock held.
static int rofi_transport_get_coll_group(rofi_transport_t *rofi, uint64_t *pes, uint64_t num_pes, struct fid_mc **mc_out) ROFI_REQUIRES(rofi->lock) {
    for (struct rofi_coll_group *grp = rofi->coll_groups; grp != NULL; grp = grp->next) {
        if (grp->purpose == ROFI_COLL_GROUP_MR_EXCHANGE && grp->num_pes == num_pes && memcmp(grp->pes, pes, num_pes * sizeof(uint64_t)) == 0) {
            *mc_out = grp->mc;
            return 0;
        }
    }

    struct fi_av_set_attr av_set_attr = {0};
    av_set_attr.count = num_pes;
    av_set_attr.start_addr = rofi->remote_addrs[pes[0]];
    av_set_attr.end_addr = rofi->remote_addrs[pes[0]];
    av_set_attr.stride = 1;
    av_set_attr.flags = 0;

    struct fid_av_set *av_set;
    int ret = rofi_transport_coll_group_room(rofi);
    if (ret) {
        return ret;
    }
    ret = fi_av_set(rofi->av, &av_set_attr, &av_set, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_av_st", ret);
        return ret;
    }
    DEBUG_MSG("CREATED AV_SET: 0x%p", av_set);

    for (uint64_t i = 1; i < num_pes; i++) {
        ret = fi_av_set_insert(av_set, rofi->remote_addrs[pes[i]]);
        if (ret) {
            ROFI_TRANSPORT_ERR_MSG("fi_av_set_insert", ret);
            fi_close(&av_set->fid);
            return ret;
        }
        DEBUG_MSG("Inserted PE %" PRIu64 " into AV_SET: %p", pes[i], (void *)av_set); // ROFI-H1: format matches the argument type
    }
    fi_addr_t coll_addr = 0;
    ret = fi_av_set_addr(av_set, &coll_addr);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_av_set_addr", ret);
        fi_close(&av_set->fid);
        return ret;
    }
    DEBUG_MSG("COLL_ADDR: 0x%" PRIx64, (uint64_t)coll_addr); // ROFI-H1: format matches the argument type

    /* ROFI-L4: the join context is on the heap. It used to be a stack slot, and on the error return below the join stays in
     * flight: its completion would later park a dead stack address, which a later join reusing that slot would take for
     * its own completion. On that error path the context, av_set and mc are deliberately leaked, since the join may still
     * complete and closing the mc under an in-flight join is not safe. */
    uint64_t *done_flag = (uint64_t *)malloc(sizeof(uint64_t));
    if (done_flag == NULL) {
        fi_close(&av_set->fid);
        return -ENOMEM;
    }
    struct fid_mc *mc;
    ret = fi_join_collective(rofi->ep, coll_addr, av_set, 0, &mc, done_flag);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_join_collective", ret);
        fi_close(&av_set->fid);
        free(done_flag);
        return ret;
    }
    DEBUG_MSG("Initiated collective join...");
    ret = rofi_transport_wait_on_event(rofi, FI_JOIN_COMPLETE, done_flag);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("rofi_transport_wait_on_event", ret);
        return ret; // ROFI-L4: done_flag, av_set and mc leaked on purpose (see above)
    }
    free(done_flag);
    DEBUG_MSG("Joined collective");

    struct rofi_coll_group *grp = malloc(sizeof(*grp));
    uint64_t *pes_copy = malloc(num_pes * sizeof(uint64_t));
    if (grp == NULL || pes_copy == NULL) {
        free(grp);
        free(pes_copy);
        ERR_MSG("malloc failed");
        return -1;
    }
    memcpy(pes_copy, pes, num_pes * sizeof(uint64_t));
    grp->purpose = ROFI_COLL_GROUP_MR_EXCHANGE;
    grp->num_pes = num_pes;
    grp->pes = pes_copy;
    grp->av_set = av_set;
    grp->mc = mc;
    grp->next = rofi->coll_groups;
    rofi->coll_groups = grp;
    *mc_out = mc;
    return 0;
}

/* ROFI-L3: every PE in `pes` must be a valid PE id; they index remote_addrs[] and mr->iov[] unchecked. */
static int rofi_transport_check_pes(rofi_transport_t *rofi, const uint64_t *pes, uint64_t num_pes) {
    for (uint64_t i = 0; i < num_pes; i++) {
        if (pes[i] >= rofi->desc.nodes) {
            ERR_MSG("PE %" PRIu64 " (entry %" PRIu64 " of the PE set) is out of range (%u PEs)", pes[i], i, rofi->desc.nodes);
            return -FI_EINVAL;
        }
    }
    return 0;
}

/* ROFI-TSA: takes rofi->lock and keeps it across the join and the allgather wait (ROFI_REQUIRES on wait_on_event and
 * wait_on_context_comp), the same design point as R3. */
static int rofi_transport_sub_exchange_mr_info_coll(rofi_transport_t *rofi, rofi_mr_desc *mr, uint64_t *pes, uint64_t num_pes) ROFI_EXCLUDES(rofi->lock, rofi->mr_lock);

int rofi_transport_sub_exchange_mr_info(rofi_transport_t *rofi, rofi_mr_desc *mr, uint64_t *pes, uint64_t num_pes) {
    if (rofi->desc.nodes == 1) {
        if (mr == NULL) { // REG-ERR1
            return ROFI_EXCHANGE_PEER_FAILED;
        }
        rofi_transport_set_self_iov(rofi, mr); // ROFI-B3
        return 0;
    }
    if (pes != NULL && rofi_transport_check_pes(rofi, pes, num_pes)) { // ROFI-L3
        return -FI_EINVAL;
    }
    if (!rofi->fi_collective) {
        return rofi_transport_sub_exchange_mr_info_manual(rofi, mr, pes, num_pes);
    }

    /* ROFI-L3: the collective path dereferenced pes[0] even when `pes` is NULL (all PEs, which the manual path accepts),
     * and did not notice when this PE is not in `pes` (its `me` lookup was dead code). */
    if (num_pes == 0) {
        ERR_MSG("Cannot exchange MR info with an empty PE set");
        return -EINVAL;
    }
    uint64_t *world = NULL;
    if (pes == NULL) { // all PEs: an explicit 0..num_pes-1 set, checked like any other
        world = (uint64_t *)calloc(num_pes, sizeof(uint64_t));
        if (world == NULL) {
            return -ENOMEM;
        }
        for (uint64_t i = 0; i < num_pes; i++) {
            world[i] = i;
        }
        if (rofi_transport_check_pes(rofi, world, num_pes)) {
            free(world);
            return -FI_EINVAL;
        }
        pes = world;
    }
    int found_me = 0;
    for (uint64_t i = 0; i < num_pes; i++) {
        if (pes[i] == rofi->desc.nid) {
            found_me = 1;
            break;
        }
    }
    if (!found_me) {
        ERR_MSG("PE %u is not part of the MR-info exchange", rofi->desc.nid);
        free(world);
        return -EINVAL;
    }
    int ret = rofi_transport_sub_exchange_mr_info_coll(rofi, mr, pes, num_pes);
    free(world);
    return ret;
}

static int rofi_transport_sub_exchange_mr_info_coll(rofi_transport_t *rofi, rofi_mr_desc *mr, uint64_t *pes, uint64_t num_pes) {
    if (mr != NULL) {
        DEBUG_MSG("Broadcasting MR Info (key: 0x%" PRIx64 ", 0x%" PRIx64 ", addr: %p) to %" PRIu64 " PEs....", mr->mr_key, (uint64_t)fi_mr_key(mr->fid), mr->start, num_pes); // ROFI-H1: format matches the argument type
    }
    rofi_mutex_lock(&rofi->lock);
    struct fid_mc *mc;
    int ret = rofi_transport_get_coll_group(rofi, pes, num_pes, &mc);
    if (ret) {
        rofi_mutex_unlock(&rofi->lock);
        return ret;
    }

    // __OFI_PFOV_CXI__
    // NOTE: Currently CXI does not provide allgather as an OFI collective, so this code path is not followed
    // However, if it were, it would error because addresses are still virtual and need to be converted to offsets
    struct fi_rma_iov rma_iov;
    rma_iov.addr = mr ? (uint64_t)mr->start : 0; // REG-ERR1: 0 is the failed-entry marker
    rma_iov.key = mr ? fi_mr_key(mr->fid) : 0;

    struct fi_rma_iov *results = malloc(num_pes * sizeof(struct fi_rma_iov));
    if (results == NULL) {
        rofi_mutex_unlock(&rofi->lock);
        ERR_MSG("malloc failed");
        return -1;
    }

    uint64_t done_flag;
    fi_addr_t coll_addr2 = fi_mc_addr(mc);
    ret = (int)fi_allgather(rofi->ep, &rma_iov, sizeof(rma_iov), NULL, results, NULL, coll_addr2, FI_UINT8, 0, &done_flag); // ROFI-H5
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_allgather", ret);
        rofi_mutex_unlock(&rofi->lock);
        free(results);
        return ret;
    }
    ret = rofi_transport_wait_on_context_comp(rofi, &done_flag);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("rofi_transport_wait_on_event", ret);
        rofi_mutex_unlock(&rofi->lock);
        free(results);
        return ret;
    }

    // the group stays joined and is reused by every later exchange over the same PEs (see rofi_coll_group)
    rofi_mutex_unlock(&rofi->lock);

    /* ROFI-H24: copied under mr_lock's write side (see rofi_transport_sub_exchange_mr_info_manual), after rofi->lock is
     * dropped, so that mr_lock is never taken inside rofi->lock. */
    int failed = mr == NULL; // REG-ERR1, as in rofi_transport_sub_exchange_mr_info_manual
    for (uint64_t i = 0; i < num_pes && !failed; i++) {
        if (results[i].addr == 0) {
            ERR_MSG("PE %" PRIu64 " could not allocate or register its memory region", pes[i]);
            failed = 1;
        }
    }
    if (failed) {
        free(results);
        return ROFI_EXCHANGE_PEER_FAILED;
    }
    rofi_rwlock_wrlock(&rofi->mr_lock);
    for (uint64_t i = 0; i < num_pes; i++) { // ROFI-H5
        mr->iov[pes[i]] = results[i];
        DEBUG_MSG("i: %" PRIu64 "(pe: %" PRIu64 "), addr: 0x%" PRIx64 ", key: 0x%" PRIx64, i, pes[i], (uint64_t)results[i].addr, (uint64_t)results[i].key); // ROFI-H1: format matches the argument type
    }
    rofi_rwlock_unlock(&rofi->mr_lock);
    free(results);
    return 0;
}

// Returns the joined group of `purpose` over exactly `pes`, or NULL. Called with rofi->lock held.
static struct fid_mc *rofi_transport_find_coll_group(rofi_transport_t *rofi, int purpose, const uint64_t *pes, uint64_t num_pes) ROFI_REQUIRES(rofi->lock) {
    for (struct rofi_coll_group *grp = rofi->coll_groups; grp != NULL; grp = grp->next) {
        if (grp->purpose == purpose && grp->num_pes == num_pes && memcmp(grp->pes, pes, num_pes * sizeof(uint64_t)) == 0) {
            return grp->mc;
        }
    }
    return NULL;
}

// Returns the joined group for the application's collectives over `pes` (in group-rank order), joining it the first time.
// Unlike the memory-region exchange this does not hold rofi->lock while the join completes: joining is itself a collective
// that finishes only once every PE of the group has joined, and a PE can reach its join only after other threads of that PE
// (which need rofi->lock to put, get or flush) have made the progress it is waiting for. The lock is taken around each
// poll instead. The group is kept for later collectives over the same PEs, so group ids (see rofi_coll_group) are only used
// once per distinct PE set.
static int rofi_transport_get_user_coll_group(rofi_transport_t *rofi, const uint64_t *pes, uint64_t num_pes, struct fid_mc **mc_out) ROFI_EXCLUDES(rofi->lock, rofi->coll_join_lock) {
    if (rofi_transport_check_pes(rofi, pes, num_pes)) { // ROFI-L3
        return -FI_EINVAL;
    }
    rofi_mutex_lock(&rofi->lock);
    struct fid_mc *found = rofi_transport_find_coll_group(rofi, ROFI_COLL_GROUP_USER, pes, num_pes);
    rofi_mutex_unlock(&rofi->lock);
    if (found != NULL) {
        *mc_out = found;
        return 0;
    }

    rofi_mutex_lock(&rofi->coll_join_lock);
    rofi_mutex_lock(&rofi->lock);
    found = rofi_transport_find_coll_group(rofi, ROFI_COLL_GROUP_USER, pes, num_pes);
    if (found != NULL) { // joined by another thread while we waited for coll_join_lock
        rofi_mutex_unlock(&rofi->lock);
        rofi_mutex_unlock(&rofi->coll_join_lock);
        *mc_out = found;
        return 0;
    }

    struct fi_av_set_attr av_set_attr = {0};
    av_set_attr.count = num_pes;
    av_set_attr.start_addr = rofi->remote_addrs[pes[0]];
    av_set_attr.end_addr = rofi->remote_addrs[pes[0]];
    av_set_attr.stride = 1;
    av_set_attr.flags = 0;

    struct fid_av_set *av_set;
    // declared before the first goto (-Wjump-misses-init)
    fi_addr_t coll_addr = 0;
    uint64_t *done_flag;
    struct fid_mc *mc;
    int joined;
    struct rofi_coll_group *grp;
    uint64_t *pes_copy;
    int ret = rofi_transport_coll_group_room(rofi);
    if (ret) {
        goto fail_unlock;
    }
    ret = fi_av_set(rofi->av, &av_set_attr, &av_set, NULL);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_av_set", ret);
        goto fail_unlock;
    }
    for (uint64_t i = 1; i < num_pes; i++) {
        ret = fi_av_set_insert(av_set, rofi->remote_addrs[pes[i]]);
        if (ret) {
            ROFI_TRANSPORT_ERR_MSG("fi_av_set_insert", ret);
            fi_close(&av_set->fid);
            goto fail_unlock;
        }
    }
    ret = fi_av_set_addr(av_set, &coll_addr);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_av_set_addr", ret);
        fi_close(&av_set->fid);
        goto fail_unlock;
    }

    // ROFI-L4: heap join context, leaked on the error return of the wait loop below (see rofi_transport_get_coll_group)
    done_flag = (uint64_t *)calloc(1, sizeof(uint64_t));
    if (done_flag == NULL) {
        fi_close(&av_set->fid);
        rofi_mutex_unlock(&rofi->lock);
        rofi_mutex_unlock(&rofi->coll_join_lock);
        return -ENOMEM;
    }
    ret = fi_join_collective(rofi->ep, coll_addr, av_set, 0, &mc, done_flag);
    if (ret) {
        ROFI_TRANSPORT_ERR_MSG("fi_join_collective", ret);
        fi_close(&av_set->fid);
        free(done_flag);
        rofi_mutex_unlock(&rofi->lock);
        rofi_mutex_unlock(&rofi->coll_join_lock);
        return ret;
    }
    rofi_mutex_unlock(&rofi->lock);

    joined = 0;
    rofi_deadline_t join_dl = {0}; // ROFI-B2
    uint64_t join_events = 0;      // ROFI-B2: progress, the number of events read
    while (!joined) {
        uint32_t ev;
        struct fi_eq_entry entry;
        rofi_mutex_lock(&rofi->lock);
        if (rofi_transport_take_join(rofi, done_flag)) { // a memory-region exchange read our completion
            // joined: leave the loop (the flag was set here but never read again; clang deadcode.DeadStores)
            rofi_mutex_unlock(&rofi->lock);
            break;
        }
        if (rofi_transport_has_failed(rofi) || rofi_transport_deadline_expired(rofi, &join_dl, join_events)) { // ROFI-B2
            rofi_mutex_unlock(&rofi->lock);
            rofi_mutex_unlock(&rofi->coll_join_lock);
            return rofi_transport_timed_out(rofi, "a collective join"); // ROFI-L4: done_flag, av_set and mc leaked on purpose
        }
        ret = (int)fi_eq_read(rofi->eq, &ev, &entry, sizeof(entry), 0); // ROFI-H5: ssize_t, an errno or a count
        if (ret >= 0) {
            join_events++;
            if (ev == FI_JOIN_COMPLETE) {
                if (entry.context == done_flag) {
                    joined = 1;
                }
                else {
                    rofi_transport_park_join(rofi, entry.context); // the memory-region exchange's completion
                }
            }
            ret = 0;
        }
        else if (ret == -FI_EAGAIN) {
            ret = 0;
        }
        else {
            ROFI_TRANSPORT_ERR_MSG("fi_eq_read", ret);
        }
        if (ret == 0 && !joined) {
            ret = rofi_transport_progress(rofi);
        }
        rofi_mutex_unlock(&rofi->lock);
        if (ret) {
            rofi_mutex_unlock(&rofi->coll_join_lock);
            return ret; // ROFI-L4: done_flag, av_set and mc leaked on purpose: the join may still complete
        }
        if (!joined) {
            sched_yield();
        }
    }
    free(done_flag);

    grp = malloc(sizeof(*grp));
    pes_copy = malloc(num_pes * sizeof(uint64_t));
    if (grp == NULL || pes_copy == NULL) {
        free(grp);
        free(pes_copy);
        ERR_MSG("malloc failed");
        rofi_mutex_unlock(&rofi->coll_join_lock);
        return -ENOMEM;
    }
    memcpy(pes_copy, pes, num_pes * sizeof(uint64_t));
    grp->purpose = ROFI_COLL_GROUP_USER;
    grp->num_pes = num_pes;
    grp->pes = pes_copy;
    grp->av_set = av_set;
    grp->mc = mc;
    rofi_mutex_lock(&rofi->lock);
    grp->next = rofi->coll_groups;
    rofi->coll_groups = grp;
    rofi_mutex_unlock(&rofi->lock);
    rofi_mutex_unlock(&rofi->coll_join_lock);
    *mc_out = mc;
    return 0;

fail_unlock:
    rofi_mutex_unlock(&rofi->lock);
    rofi_mutex_unlock(&rofi->coll_join_lock);
    return ret;
}

static int rofi_transport_to_fi_collective_op(rofi_collective_op_t op, enum fi_collective_op *fi_op, int *reduces) {
    *reduces = 0;
    switch (op) {
        case ROFI_COLLECTIVE_BARRIER:
            *fi_op = FI_BARRIER;
            return 0;
        case ROFI_COLLECTIVE_BROADCAST:
            *fi_op = FI_BROADCAST;
            return 0;
        case ROFI_COLLECTIVE_ALLTOALL:
            *fi_op = FI_ALLTOALL;
            return 0;
        case ROFI_COLLECTIVE_ALLREDUCE:
            *fi_op = FI_ALLREDUCE;
            *reduces = 1;
            return 0;
        case ROFI_COLLECTIVE_ALLGATHER:
            *fi_op = FI_ALLGATHER;
            return 0;
        case ROFI_COLLECTIVE_REDUCE_SCATTER:
            *fi_op = FI_REDUCE_SCATTER;
            *reduces = 1;
            return 0;
        case ROFI_COLLECTIVE_REDUCE:
            *fi_op = FI_REDUCE;
            *reduces = 1;
            return 0;
        case ROFI_COLLECTIVE_SCATTER:
            *fi_op = FI_SCATTER;
            return 0;
        case ROFI_COLLECTIVE_GATHER:
            *fi_op = FI_GATHER;
            return 0;
        default:
            return -1;
    }
}

// 0 when the provider implements `op` for `datatype` (and, for the reducing ones, `reduce_op`), otherwise a libfabric error
int rofi_transport_query_collective(rofi_transport_t *rofi, rofi_collective_op_t op, enum fi_datatype datatype, enum fi_op reduce_op) {
    enum fi_collective_op fi_cop;
    int reduces;
    if (rofi_transport_to_fi_collective_op(op, &fi_cop, &reduces) != 0) {
        return -FI_EINVAL;
    }
    if (rofi->domain == NULL) {
        return -FI_ENOSYS;
    }
    struct fi_collective_attr attr = {0};
    attr.op = reduces ? reduce_op : FI_NOOP;
    attr.datatype = datatype;
    attr.mode = 0;
    rofi_mutex_lock(&rofi->lock);
    int ret = fi_query_collective(rofi->domain, fi_cop, &attr, 0);
    rofi_mutex_unlock(&rofi->lock);
    return ret;
}

size_t rofi_transport_datatype_size(enum fi_datatype datatype) { // ROFI-L2: no longer static, core.c sizes atomics with it
    switch (datatype) {
        case FI_INT8:
        case FI_UINT8:
            return 1;
        case FI_INT16:
        case FI_UINT16:
            return 2;
        case FI_INT32:
        case FI_UINT32:
        case FI_FLOAT:
            return 4;
        case FI_INT64:
        case FI_UINT64:
        case FI_DOUBLE:
        case FI_FLOAT_COMPLEX:
            return 8;
        case FI_DOUBLE_COMPLEX:
            return 16;
        default:
            return 0;
    }
}

// Starts a collective over the PEs `pes` (all PEs when NULL) and returns at once; rofi_transport_collective_progress says when
// it has completed. `root` is the root's rank within the group, i.e. its index in `pes`. `src` and `dst` must stay valid
// until then. `count` is as libfabric takes it: per PE for allgather, alltoall and scatter, the whole buffer otherwise.
// For broadcast the data is in/out in `dst`. The lock is held only while the operation is handed to libfabric, never while
// waiting for it: the collective finishes once every PE has joined it, and joining can depend on another thread of this PE
// taking the lock.
int rofi_transport_collective_post(rofi_transport_t *rofi, rofi_collective_op_t op, const uint64_t *pes, uint64_t num_pes, uint64_t root,
                                   const void *src, void *dst, size_t count, enum fi_datatype datatype, enum fi_op reduce_op, void **req_out) {
    uint64_t *world = NULL;
    if (pes == NULL) {
        num_pes = rofi->desc.nodes;
        world = malloc(num_pes * sizeof(uint64_t));
        if (world == NULL) {
            return -ENOMEM;
        }
        for (uint64_t i = 0; i < num_pes; i++) {
            world[i] = i;
        }
        pes = world;
    }
    if (num_pes == 0 || root >= num_pes) {
        free(world);
        return -FI_EINVAL;
    }

    struct fid_mc *mc;
    int ret = rofi_transport_get_user_coll_group(rofi, pes, num_pes, &mc);
    free(world);
    if (ret) {
        return ret;
    }

    struct rofi_coll_req *req = calloc(1, sizeof(*req));
    if (req == NULL) {
        return -ENOMEM;
    }

    // libfabric's broadcast scatters `count` elements in chunks of ceil(count / num_pes) and then all-gathers the chunks back
    // into the buffer, so for a count that is not a multiple of the group size it reads and writes past the end of the
    // buffer (and, for a small count, gives some PEs a different chunk size than the others). Work on a zero-padded copy
    // whose count is a whole number of chunks and copy the caller's part back when the broadcast completes.
    if (op == ROFI_COLLECTIVE_BROADCAST && count % num_pes != 0) {
        size_t elem = rofi_transport_datatype_size(datatype);
        size_t padded = ((count + num_pes - 1) / num_pes) * num_pes;
        if (elem == 0) {
            free(req);
            return -FI_EINVAL;
        }
        req->bounce = calloc(padded, elem);
        if (req->bounce == NULL) {
            free(req);
            return -ENOMEM;
        }
        req->user_dst = dst;
        req->user_bytes = count * elem;
        memcpy(req->bounce, dst, req->user_bytes);
        dst = req->bounce;
        count = padded;
    }

    req->posted_ns = rofi->wait_timeout_ns != 0 ? rofi_transport_now_ns() : 0; // ROFI-B2: see rofi_transport_collective_progress
    rofi_mutex_lock(&rofi->lock);
    req->next = rofi->coll_pending;
    rofi->coll_pending = req;
    fi_addr_t coll_addr = fi_mc_addr(mc);
    rofi_deadline_t post_dl = {0}; // ROFI-B2: the -FI_EAGAIN retries below, as in the RMA posts
    do {
        switch (op) {
            case ROFI_COLLECTIVE_BARRIER:
                ret = (int)fi_barrier(rofi->ep, coll_addr, req); // ROFI-H5: ssize_t, an errno or a count
                break;
            case ROFI_COLLECTIVE_BROADCAST:
                ret = (int)fi_broadcast(rofi->ep, dst, count, NULL, coll_addr, root, datatype, 0, req); // ROFI-H5
                break;
            case ROFI_COLLECTIVE_ALLTOALL:
                ret = (int)fi_alltoall(rofi->ep, src, count, NULL, dst, NULL, coll_addr, datatype, 0, req); // ROFI-H5
                break;
            case ROFI_COLLECTIVE_ALLREDUCE:
                ret = (int)fi_allreduce(rofi->ep, src, count, NULL, dst, NULL, coll_addr, datatype, reduce_op, 0, req); // ROFI-H5
                break;
            case ROFI_COLLECTIVE_ALLGATHER:
                ret = (int)fi_allgather(rofi->ep, src, count, NULL, dst, NULL, coll_addr, datatype, 0, req); // ROFI-H5
                break;
            case ROFI_COLLECTIVE_REDUCE_SCATTER:
                ret = (int)fi_reduce_scatter(rofi->ep, src, count, NULL, dst, NULL, coll_addr, datatype, reduce_op, 0, req); // ROFI-H5
                break;
            case ROFI_COLLECTIVE_REDUCE:
                ret = (int)fi_reduce(rofi->ep, src, count, NULL, dst, NULL, coll_addr, root, datatype, reduce_op, 0, req); // ROFI-H5
                break;
            case ROFI_COLLECTIVE_SCATTER:
                ret = (int)fi_scatter(rofi->ep, src, count, NULL, dst, NULL, coll_addr, root, datatype, 0, req); // ROFI-H5
                break;
            case ROFI_COLLECTIVE_GATHER:
                ret = (int)fi_gather(rofi->ep, src, count, NULL, dst, NULL, coll_addr, root, datatype, 0, req); // ROFI-H5
                break;
            default:
                ret = -FI_EINVAL;
                break;
        }
        if (ret == -FI_EAGAIN) {
            if (rofi_transport_has_failed(rofi) || rofi_transport_deadline_expired(rofi, &post_dl, 0)) { // ROFI-B2
                ret = rofi_transport_timed_out(rofi, "a collective post retried on -FI_EAGAIN");
                break;
            }
            ret = rofi_transport_progress(rofi);
            if (ret == 0) {
                rofi_mutex_unlock(&rofi->lock);
                sched_yield();
                rofi_mutex_lock(&rofi->lock);
                ret = -FI_EAGAIN;
            }
        }
    } while (ret == -FI_EAGAIN);

    if (ret) {
        for (struct rofi_coll_req **cur = &rofi->coll_pending; *cur != NULL; cur = &(*cur)->next) {
            if (*cur == req) {
                *cur = req->next;
                break;
            }
        }
        rofi_mutex_unlock(&rofi->lock);
        ROFI_TRANSPORT_ERR_MSG("collective post", ret);
        free(req->bounce);
        free(req);
        return ret;
    }
    rofi_mutex_unlock(&rofi->lock);
    *req_out = req;
    return 0;
}

// Joins the collective group over `pes` (all PEs when NULL) if it has not been joined yet. Joining is itself a collective that
// finishes only once every PE of the group has joined, and it blocks the calling thread until then; rofi_transport_collective_post
// does it on its first use of a group, so a caller that cannot afford to block there (a PE with a single thread that still has
// to answer messages) joins the groups it will use up front, at a point where every PE of the group is known to be arriving.
int rofi_transport_collective_join(rofi_transport_t *rofi, const uint64_t *pes, uint64_t num_pes) {
    uint64_t *world = NULL;
    if (pes == NULL) {
        num_pes = rofi->desc.nodes;
        world = malloc(num_pes * sizeof(uint64_t));
        if (world == NULL) {
            return -ENOMEM;
        }
        for (uint64_t i = 0; i < num_pes; i++) {
            world[i] = i;
        }
        pes = world;
    }
    if (num_pes == 0) {
        free(world);
        return -FI_EINVAL;
    }
    struct fid_mc *mc;
    int ret = rofi_transport_get_user_coll_group(rofi, pes, num_pes, &mc);
    free(world);
    return ret;
}

// Makes progress and checks whether the collective `req_ptr` (from rofi_transport_collective_post) has completed. Never
// waits for the lock. Returns 1 when it has completed (the request is then released and must not be used again), 0 while
// it is still running, and a negative error if it failed (also released) or progress failed (not released).
int rofi_transport_collective_progress(rofi_transport_t *rofi, void *req_ptr) {
    struct rofi_coll_req *req = (struct rofi_coll_req *)req_ptr;
    if (!atomic_load_explicit(&req->done, memory_order_acquire)) {
        /* ROFI-B2: the caller polls this, so the deadline runs from the post (a collective shows no progress before it
         * completes). A timed-out request is not released: libfabric may still complete it into `req`. */
        if (rofi_transport_has_failed(rofi)) {
            return -FI_ETIMEDOUT;
        }
        if (req->posted_ns != 0 && rofi_transport_now_ns() - req->posted_ns >= rofi->wait_timeout_ns) {
            return rofi_transport_timed_out(rofi, "a collective (rofi_collective_progress)");
        }
        if (rofi_mutex_trylock(&rofi->lock) != 0) {
            return 0;
        }
        int ret = rofi_transport_progress(rofi);
        rofi_mutex_unlock(&rofi->lock);
        if (ret && !atomic_load_explicit(&req->done, memory_order_acquire)) {
            return ret < 0 ? ret : -ret;
        }
        if (!atomic_load_explicit(&req->done, memory_order_acquire)) {
            return 0;
        }
    }

    rofi_mutex_lock(&rofi->lock);
    for (struct rofi_coll_req **cur = &rofi->coll_pending; *cur != NULL; cur = &(*cur)->next) {
        if (*cur == req) {
            *cur = req->next;
            break;
        }
    }
    rofi_mutex_unlock(&rofi->lock);
    int err = req->err;
    if (req->bounce != NULL) {
        if (err == 0) {
            memcpy(req->user_dst, req->bounce, req->user_bytes);
        }
        free(req->bounce);
    }
    free(req);
    return err ? (err < 0 ? err : -err) : 1;
}

int euclid_rem(int a, int b) {
    int r = a % b;
    return r >= 0 ? r : r + abs(b);
}

/* Dissemination barrier over `pes` (all PEs when NULL); `me` is this PE's index in `pes`. Each round a PE puts a token
 * into slot barrier_buf[its global id] of n partners and waits for the tokens of n others.
 *
 * Two token schemes:
 * - shared (`barrier_id` != NULL, the global barrier): the token is the PE's barrier count and a PE waits until each
 *   partner's slot reaches its own count. Correct only when every PE takes part in every barrier on that counter.
 * - per peer (`seq_sent`/`seq_recvd` != NULL, the MR exchange over sub-teams): ROFI-R7. The token sent to PE p is the
 *   number of tokens this PE has sent to p, and a PE waits for one more token from p than it has consumed. Teams with
 *   different membership used to share one process-wide count, so after a sub-team exchange the counts of the members
 *   differed: one PE could wait for a value its partner never sends (hang), another could pass at once and read the
 *   partner's exchange slot before it was written (stale MR key and address). Per-peer counts stay consistent for any
 *   membership, because a pair of PEs exchanges exactly the same tokens in a barrier both take part in. */
static int rofi_transport_dissemination_barrier(rofi_transport_t *rofi, uint64_t *barrier_id, uint64_t *barrier_buf, uint64_t *pes,
                                                uint64_t me, uint64_t num_pes, uint64_t *seq_sent, uint64_t *seq_recvd) {
    const uint64_t n = 2;

    int num_rounds = (int)ceil(log2((double)num_pes) / log2((double)n));

    int ret = 0;

    if (barrier_id != NULL) {
        *barrier_id += 1;
    }
    rofi_mutex_lock(&rofi->lock);
    ret = rofi_transport_progress(rofi);
    rofi_mutex_unlock(&rofi->lock);
    /* ROFI-R2: this progress result was discarded (clang deadcode.DeadStores); the wait loop below returns it.
     * ROFI-R17: only a negative result (the CQ could not be read) fails the barrier. A positive one is the errno of some
     * other operation's error entry, which progress has printed and which that operation's counter wait reports; it
     * used to end the barrier early on this PE only, so the PE ran ahead of its partners. */
    if (ret < 0) {
        return ret;
    }
    /* ROFI-L6: partners are computed in 64-bit integers; `(int)(me + i * pow(3, round))` overflowed int (undefined
     * behaviour) for very large PE counts. stride == (n + 1)^round. */
    uint64_t stride = 1;
    for (int round = 0; round < num_rounds; round++, stride *= n + 1) {
        for (uint64_t i = 1; i <= n; i++) {
            uint64_t send_pe = (me + (i * stride) % num_pes) % num_pes;
            send_pe = pes == NULL ? send_pe : pes[send_pe]; // if pes not null we are doing sub barrier

            // we need to store in the absolute pe location to prevent races.
            // allocations on multiple teams including the same PE can occur simultaneously,
            // the upper level runtime must ensure a given PE is only participating in one allocation at a time
            void *dst = (void *)(&barrier_buf[rofi->desc.nid]);
            uint64_t *src = barrier_id;
            if (seq_sent != NULL) {
                seq_sent[send_pe] += 1; // ROFI-R7: the token for send_pe is the count of tokens sent to it
                src = &seq_sent[send_pe];
            }

            DEBUG_MSG("%" PRIu64 " Sending %" PRIu64 " to %" PRIu64 " %p - %p + %p", me, *src, send_pe, dst, rofi->mr->start, (void *)(uintptr_t)rofi->mr->iov[send_pe].addr);
            struct fi_rma_iov rma_iov;
            rma_iov.addr = rofi_transport_rma_addr(dst, rofi->mr->start, rofi->mr->iov[send_pe].addr); // ROFI-R6
            rma_iov.key = rofi->mr->iov[send_pe].key;
            DEBUG_MSG("%" PRIu64 " Sending barrier token %" PRIu64 " to PE %" PRIu64 " at remote addr 0x%" PRIx64 " with key 0x%" PRIx64, me, *src, send_pe, (uint64_t)rma_iov.addr, (uint64_t)rma_iov.key);
            // ROFI-H2: src (a counter outside any registered region) has no local descriptor; the MR's was passed
            ret = rofi_transport_put(rofi, &rma_iov, send_pe, src, sizeof(uint64_t), NULL, NULL);
            if (ret) {
                return ret;
            }
        }
        for (uint64_t i = 1; i <= n; i++) {
            uint64_t recv_pe = (me + num_pes - (i * stride) % num_pes) % num_pes;
            recv_pe = pes == NULL ? recv_pe : pes[recv_pe]; // if pes not null we are doing sub barrier
            // ROFI-R7: per peer, wait for one token more than consumed from recv_pe; shared, for this PE's own count
            uint64_t expected = seq_recvd != NULL ? seq_recvd[recv_pe] + 1 : *barrier_id;
            DEBUG_MSG("%" PRIu64 " Receiving barrier token %" PRIu64 " from PE %" PRIu64 " at remote addr 0x%" PRIx64 " with key 0x%" PRIx64, me, expected, recv_pe, (uint64_t)rofi->mr->iov[recv_pe].addr, (uint64_t)rofi->mr->iov[recv_pe].key);

            rofi_deadline_t dl = {0}; // ROFI-B2
            while (barrier_buf[recv_pe] < expected) {
                /* ROFI-B2: no intermediate progress exists here (the partner's token arrives or it does not), so the
                 * deadline runs from the start of this wait: a partner that reaches the barrier more than the deadline
                 * after this PE is taken for failed. */
                if (rofi_transport_has_failed(rofi) || rofi_transport_deadline_expired(rofi, &dl, 0)) {
                    ERR_MSG("barrier: no token from PE %" PRIu64 " (round %d)", recv_pe, round);
                    return rofi_transport_timed_out(rofi, "a barrier");
                }
                rofi_mutex_lock(&rofi->lock);
                ret = rofi_transport_progress(rofi);
                if (ret < 0) { // ROFI-R17: as above, an unrelated operation's error entry (ret > 0) does not fail the barrier
                    rofi_mutex_unlock(&rofi->lock); // ROFI-R2: this error return used to leave rofi->lock held
                    return ret;
                }
                rofi_mutex_unlock(&rofi->lock);
                sched_yield();
            }
            if (seq_recvd != NULL) {
                seq_recvd[recv_pe] = expected;
            }
        }
    }
    return 0;
}

// This can support sub barriers
int rofi_transport_inner_barrier(rofi_transport_t *rofi, uint64_t *barrier_id, uint64_t *barrier_buf, uint64_t *pes, uint64_t me, uint64_t num_pes) {
    return rofi_transport_dissemination_barrier(rofi, barrier_id, barrier_buf, pes, me, num_pes, NULL, NULL);
}

int rofi_transport_barrier(rofi_transport_t *rofi) {
    /* ROFI-L6: global_barrier_id is updated without rofi->lock, so two threads in rofi_barrier at once corrupted the
     * barrier protocol; serialize them. */
    rofi_mutex_lock(&rofi->barrier_lock);
    int ret = rofi_transport_inner_barrier(rofi, &rofi->global_barrier_id, rofi->global_barrier_buf, NULL, rofi->desc.nid, rofi->desc.nodes);
    rofi_mutex_unlock(&rofi->barrier_lock);
    return ret;
}

#ifdef __OFI_PROV_CXI__
/* ROFI-R13: reads one completion from `cq` if there is one and counts it in `*completed`. Returns 0, or a negative error
 * when the read fails or yields an error entry (which is printed). */
static int rofi_transport_barrier_msg_poll(struct fid_cq *cq, int *completed) {
  struct fi_cq_entry cqe = {0};
  int ret = (int)fi_cq_read(cq, &cqe, 1); // ROFI-H5: ssize_t, an errno or a count
  if (ret == 1) {
    (*completed)++;
    return 0;
  }
  if (ret == -FI_EAGAIN) {
    return 0;
  }
  ROFI_TRANSPORT_ERR_MSG("fi_cq_read", ret);
  if (ret == -FI_EAVAIL) {
    struct fi_cq_err_entry ebuf = {0};
    int eret = (int)fi_cq_readerr(cq, (void *)&ebuf, 0); // ROFI-H5: ssize_t, an errno or a count
    if (eret > 0) {
      const char *errmsg = fi_cq_strerror(cq, ebuf.prov_errno, ebuf.err_data, NULL, 0);
      ERR_MSG("Error: %s (%s)", fi_strerror(ebuf.err), errmsg ? errmsg : "");
      return -(ebuf.err ? ebuf.err : FI_EIO);
    }
    return eret < 0 ? eret : -FI_EIO;
  }
  return ret;
}

// This and the following function are to avoid a race condition using RMA for the very first 
// barrier at the end of initialization
int rofi_transport_wait_on_cq(struct fid_cq *cq, struct fi_cq_entry *cqe, const int num_entries) {
  /* ROFI-R13: a failed read is no longer counted as a completion, and a CQ error is returned instead of calling abort(). */
  int count = 0;
  (void)cqe;

  while (count < num_entries) {
    int ret = rofi_transport_barrier_msg_poll(cq, &count);
    if (ret) {
      return ret;
    }
  }
  return 0;
}

/* ROFI-R13: posts a barrier send or receive, retrying while the provider returns -FI_EAGAIN (an -FI_EAGAIN send used to be
 * dropped, hanging the job at init). Completions read while retrying are counted in `*completed`. */
static int rofi_transport_barrier_msg_post(rofi_transport_t *rofi, struct fi_msg *msg, int is_send, uint64_t flags, int *completed) {
  for (;;) {
    int ret = is_send ? (int)fi_sendmsg(rofi->ep, msg, flags) : (int)fi_recvmsg(rofi->ep, msg, flags);
    if (ret == 0) {
      // ROFI-R13: count it, or later rofi_send/rofi_recv waits would take this operation's completion for their own
      atomic_fetch_add_explicit(is_send ? &rofi->pending_send_cntr : &rofi->pending_recv_cntr, 1, memory_order_relaxed);
      return 0;
    }
    if (ret != -FI_EAGAIN) {
      ROFI_TRANSPORT_ERR_MSG("barrier fi_sendmsg/fi_recvmsg", ret);
      return ret;
    }
    ret = rofi_transport_barrier_msg_poll(rofi->cq, completed);
    if (ret) {
      return ret;
    }
  }
}

/* ROFI-R13: waits until `*completed` reaches `target` receive completions. */
static int rofi_transport_barrier_msg_wait(rofi_transport_t *rofi, int *completed, int target) {
  rofi_deadline_t dl = {0}; // ROFI-B2: progress is the number of completions counted
  while (*completed < target) {
    if (rofi_transport_deadline_expired(rofi, &dl, (uint64_t)*completed)) {
      return rofi_transport_timed_out(rofi, "the init barrier (CXI message barrier)");
    }
    int ret = rofi_transport_barrier_msg_poll(rofi->cq, completed);
    if (ret) {
      return ret;
    }
  }
  return 0;
}

int rofi_transport_barrier_msg(rofi_transport_t *rofi)
{
  int ret;

  unsigned int my_rank = rofi->desc.nid;
  unsigned int num_ranks = rofi->desc.nodes;
  uint8_t barrier_send_buf[1]; // buffer used for sends in the barrier
  uint8_t barrier_recv_buf[1]; // ditto but for recvs

  struct iovec iov_send = {barrier_send_buf, sizeof(uint8_t)};
  struct fi_msg msg_send = {};
  msg_send.msg_iov = &iov_send;
  msg_send.iov_count = 1;

  struct iovec iov_recv = {barrier_recv_buf, sizeof(uint8_t)};
  struct fi_msg msg_recv = {};
  msg_recv.msg_iov = &iov_recv;
  msg_recv.iov_count = 1;

  // ROFI-H15: unsigned tree arithmetic; the parent is only computed for rank > 0 (it wrapped for rank 0, where it is unused)
  unsigned int parent = my_rank > 0 ? (my_rank - 1) / 2 : 0;
  unsigned int left_child = (2 * my_rank) + 1;
  unsigned int right_child = 2 * (my_rank + 1);

  // ROFI-R13: every post and wait result is checked and the function returns a value (it used to fall off the end)
  int num_waits = 0;
  int completed = 0; // receive completions read so far

  if (right_child < num_ranks) {
    num_waits++;
    msg_recv.addr = (rofi->remote_addrs)[right_child];
    ret = rofi_transport_barrier_msg_post(rofi, &msg_recv, 0, FI_COMPLETION, &completed);
    if (ret) {
      return ret;
    }
  }
  if (left_child < num_ranks) {
    num_waits++;
    msg_recv.addr = (rofi->remote_addrs)[left_child];
    ret = rofi_transport_barrier_msg_post(rofi, &msg_recv, 0, FI_COMPLETION, &completed);
    if (ret) {
      return ret;
    }
  }
  ret = rofi_transport_barrier_msg_wait(rofi, &completed, num_waits);
  if (ret) {
    return ret;
  }
  if (my_rank > 0) {
    msg_send.addr = (rofi->remote_addrs)[parent];
    ret = rofi_transport_barrier_msg_post(rofi, &msg_send, 1, 0, &completed);
    if (ret) {
      return ret;
    }
  }

  if (my_rank > 0) {
    num_waits++;
    msg_recv.addr = rofi->remote_addrs[parent];
    ret = rofi_transport_barrier_msg_post(rofi, &msg_recv, 0, FI_COMPLETION, &completed);
    if (ret) {
      return ret;
    }
    ret = rofi_transport_barrier_msg_wait(rofi, &completed, num_waits);
    if (ret) {
      return ret;
    }
  }
  if (left_child < num_ranks) {
    msg_send.addr = (rofi->remote_addrs)[left_child];
    ret = rofi_transport_barrier_msg_post(rofi, &msg_send, 1, 0, &completed);
    if (ret) {
      return ret;
    }
  }
  if (right_child < num_ranks) {
    msg_send.addr = (rofi->remote_addrs)[right_child];
    ret = rofi_transport_barrier_msg_post(rofi, &msg_send, 1, 0, &completed);
    if (ret) {
      return ret;
    }
  }
  /* ROFI-R13 (and ROFI-H16): wait for the sends before returning. The send buffer is on this stack frame, and the sends
   * are counted on send_cntr, so returning earlier left them reading a dead frame. */
  return rofi_transport_wait_on_cntr(rofi, &rofi->pending_send_cntr, rofi->send_cntr);
}

#endif // __OFI_PROV_CXI__

