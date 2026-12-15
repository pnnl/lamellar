#include <assert.h>
#include <pthread.h>
#include <rdma/fi_rma.h>
#include <stdio.h>
#include <sys/mman.h>

#include <rofi_debug.h>
#include <rofi_internal.h>

#ifdef __APPLE__
#include <mach-o/getsect.h>
#else
/* Declare data_start and end as weak to avoid a linker error if the symbols
 * are not present.  During initialization we check if the symbols exist. */
#pragma weak __data_start
#pragma weak _end
extern int __data_start;
extern int _end;
#endif

rofi_mr_desc *mr_tab = NULL;
void *mr_next_addr;
uint64_t mr_next_key = 0;
void *ofi_data_base = NULL;
unsigned long ofi_data_length = 0;

extern struct fid_domain *domain;

int mr_init() {
    mr_tab = NULL;

#ifdef __APPLE__
    ofi_data_base = (void *)get_etext();
    ofi_data_length = get_end() - get_etext();
#else
    if (&__data_start == (int *)0 || &_end == (int *)0)
        ERR_MSG("Unable to locate symmetric data segment (%p, %p)\n",
                (void *)&__data_start, (void *)&_end);

    ofi_data_base = (void *)&__data_start;
    ofi_data_length = (long)((char *)&_end - (char *)&__data_start);
#endif
    mr_next_addr = (void *)(((unsigned long)ofi_data_base + ofi_data_length + GIGA) & ~(GIGA - 1));

    DEBUG_MSG("data base=%p length=%ld next address=%p", ofi_data_base, ofi_data_length, mr_next_addr);
    return 0;
}

rofi_mr_desc *mr_add(rofi_transport_t *rofi, size_t size, unsigned long mode) {
    rofi_mr_desc *el, *tmp;
    void *addr = NULL;
    int err;
    unsigned long PageSize = rofi->desc.PageSize;

    el = malloc(sizeof(rofi_mr_desc));
    if (!(el)) {
        ERR_MSG("Error allocating memory for memory region descriptor. Aborting!");
        goto err;
    }

    el->external = 0;
    el->iov = (struct fi_rma_iov *)calloc(1, rofi->desc.nodes * sizeof(struct fi_rma_iov));
    if (!(el->iov)) {
        ERR_MSG("Error allocating memory for remote memory region keys. Aborting!");
        goto err_el;
    }
#ifdef _DEBUG
    for (int i = 0; i < rofi->desc.nodes; i++)
        DEBUG_MSG("\t Node: %o Key: 0x%lx Addr: 0x%lx", i, el->iov[i].key, el->iov[i].addr);
#endif

    pthread_rwlock_wrlock(&rofi->mr_lock);
    HASH_FIND_PTR(mr_tab, &addr, tmp);
    if (tmp)
        goto err_lock;

    size = ((PageSize - 1) & size) ? ((size + PageSize) & ~(PageSize - 1)) : size;

    addr = mmap(mr_next_addr, size, PROT_READ | PROT_WRITE,
                MAP_ANON | MAP_PRIVATE, -1, 0);

    if (addr == MAP_FAILED) {
        ERR_MSG("Error mapping memory region (%ld bytes) at %p. Aborting!", size, mr_next_addr);
        perror("mmap");
        goto err_lock;
    }

    err = fi_mr_reg(rofi->domain, addr, size,
                    FI_READ | FI_WRITE | FI_REMOTE_READ | FI_REMOTE_WRITE,
                    0, mr_next_key, 0x0,
                    &(el->fid), &(el->ctx));

    if (err != FI_SUCCESS) {
        ERR_MSG("Error creating OFI memory region (%d). Aborting.", err);
        goto err_mmap;
    }

#ifdef __OFI_PROV_CXI__
    // CXI requires memory regions that can be the targets of external 
    // writes or reads be (i) registered, (ii) associated with an endpoint, 
    // and (iii) enabled.
    err = fi_mr_bind(el->fid, &(rofi->ep->fid), 0);
    if (err != FI_SUCCESS) {
        ERR_MSG("Error binding OFI MR (%d). Aborting.", err);
        goto err_mr; // ROFI-R11: was err_mmap, which unmapped the memory but never closed the registered MR
    }
    err = fi_mr_enable(el->fid);
    if (err != FI_SUCCESS) {
        ERR_MSG("Error enabling OFI MR (%d). Aborting.", err);
        goto err_mr; // ROFI-R11
    }
    DEBUG_MSG("Performed fi_mr_bind and fi_mr_enable for CXI provider");
#endif

    assert(err == 0);

    el->start = addr;
    el->size = size;
    el->mode = mode;
    el->mr_key = fi_mr_key(el->fid);
    el->mr_desc = fi_mr_desc(el->fid);
    HASH_ADD_PTR(mr_tab, start, el);

    mr_next_addr += size;
    mr_next_key++;
    DEBUG_MSG("\t Added new memory region: ADDR=%p (%p) size=0x%lx mode=%u key=0x%lx desc=%p next=%p",
              el->start, mr_next_addr, el->size, el->mode, el->mr_key, el->mr_desc, mr_next_addr);

    pthread_rwlock_unlock(&rofi->mr_lock);
    return el;

#ifdef __OFI_PROV_CXI__
err_mr:
    fi_close((struct fid *)el->fid); // ROFI-R11: as mr_add_external does
#endif
err_mmap:
    munmap(addr, size);
err_lock:
    pthread_rwlock_unlock(&rofi->mr_lock);
err_iov:
    free(el->iov);
err_el:
    free(el);
err:
    return NULL;
    ;
}

/* Register memory the caller owns (for example the data and bss segments, or a buffer from another allocator) so that
 * other PEs can address it. Unlike mr_add nothing is mapped: the region keeps the caller's address and size, and
 * mr_rm / mr_free only deregister it. The size is not rounded up to a page, since that would run past the caller's mapping. */
rofi_mr_desc *mr_add_external(rofi_transport_t *rofi, void *addr, size_t size, unsigned long mode) {
    rofi_mr_desc *el, *tmp;
    int err;

    if (!addr || !size) {
        ERR_MSG("Invalid external memory region (%p, %lu bytes)", addr, (unsigned long)size);
        return NULL;
    }

    el = malloc(sizeof(rofi_mr_desc));
    if (!el) {
        ERR_MSG("Error allocating memory for memory region descriptor. Aborting!");
        return NULL;
    }
    el->external = 1;

    el->iov = (struct fi_rma_iov *)calloc(1, rofi->desc.nodes * sizeof(struct fi_rma_iov));
    if (!(el->iov)) {
        ERR_MSG("Error allocating memory for remote memory region keys. Aborting!");
        free(el);
        return NULL;
    }

    pthread_rwlock_wrlock(&rofi->mr_lock);
    HASH_FIND_PTR(mr_tab, &addr, tmp);
    if (tmp) {
        ERR_MSG("Memory region %p is already registered", addr);
        goto err_lock;
    }

    err = fi_mr_reg(rofi->domain, addr, size,
                    FI_READ | FI_WRITE | FI_REMOTE_READ | FI_REMOTE_WRITE,
                    0, mr_next_key, 0x0,
                    &(el->fid), &(el->ctx));
    if (err != FI_SUCCESS) {
        ERR_MSG("Error creating OFI memory region for external memory (%d). Aborting.", err);
        goto err_lock;
    }

#ifdef __OFI_PROV_CXI__
    err = fi_mr_bind(el->fid, &(rofi->ep->fid), 0);
    if (err != FI_SUCCESS) {
        ERR_MSG("Error binding OFI MR (%d). Aborting.", err);
        goto err_mr;
    }
    err = fi_mr_enable(el->fid);
    if (err != FI_SUCCESS) {
        ERR_MSG("Error enabling OFI MR (%d). Aborting.", err);
        goto err_mr;
    }
#endif

    el->start = addr;
    el->size = size;
    el->mode = mode;
    el->mr_key = fi_mr_key(el->fid);
    el->mr_desc = fi_mr_desc(el->fid);
    HASH_ADD_PTR(mr_tab, start, el);

    mr_next_key++;
    DEBUG_MSG("\t Added external memory region: ADDR=%p size=0x%lx mode=%u key=0x%lx desc=%p",
              el->start, el->size, el->mode, el->mr_key, el->mr_desc);

    pthread_rwlock_unlock(&rofi->mr_lock);
    return el;

#ifdef __OFI_PROV_CXI__
err_mr:
    fi_close((struct fid *)el->fid);
#endif
err_lock:
    pthread_rwlock_unlock(&rofi->mr_lock);
    free(el->iov);
    free(el);
    return NULL;
}

rofi_mr_desc *mr_get(rofi_transport_t *rofi, const void *addr) {
    rofi_mr_desc *el = NULL;
    rofi_mr_desc *tmp = NULL;

    pthread_rwlock_rdlock(&rofi->mr_lock);
    HASH_ITER(hh, mr_tab, el, tmp) {
        // DEBUG_MSG("\t MR %p - %p size=%ld mode=0x%x",
        //           el->start, el->start + el->size, el->size, el->mode);
        if (el->start <= addr && addr < (el->start + el->size))
            goto out;
    }
    el = NULL;

out:
    pthread_rwlock_unlock(&rofi->mr_lock);
    return el;
}

rofi_mr_desc *mr_get_from_remote(rofi_transport_t *rofi, const void *remote_addr, unsigned long remote_id) {
    rofi_mr_desc *el = NULL;
    rofi_mr_desc *tmp = NULL;

    if (remote_id >= rofi->desc.nodes) { // ROFI-L2: el->iov has one entry per PE; a larger id read past its end
        ERR_MSG("PE %lu is out of range (%u PEs)", remote_id, rofi->desc.nodes);
        return NULL;
    }
    pthread_rwlock_rdlock(&rofi->mr_lock);
    HASH_ITER(hh, mr_tab, el, tmp) {

        void *start = (void *)el->iov[remote_id].addr;
        void *end = start + el->size;
        // DEBUG_MSG("\t MR %p - %p size=%ld mode=0x%x remote address = %p",
        //   start, end, el->size, el->mode, remote_addr);
        if (start <= remote_addr && remote_addr < end) {
            // DEBUG_MSG("\t start <= remote_addr %d  remote_addr < end %d", start <= remote_addr, remote_addr < end);
            goto out;
        }
    }
    el = NULL; // ROFI-L2: was the no-op statement `el == NULL;`

out:
    pthread_rwlock_unlock(&rofi->mr_lock);
    return el;
}

static void mr_fill_info(const rofi_mr_desc *el, unsigned long pe, rofi_mr_info *out) {
    out->start = el->start;
    out->size = el->size;
    out->mr_desc = el->mr_desc;
    out->mr_key = el->mr_key;
    out->remote = el->iov[pe];
}

/* ROFI-L1: copies what an operation on `pe` needs from the region holding `addr` while mr_lock is held. Returns 0, or -1
 * when no region holds `addr` or `pe` is out of range (ROFI-L2). */
int mr_lookup(rofi_transport_t *rofi, const void *addr, unsigned long pe, rofi_mr_info *out) {
    rofi_mr_desc *el, *tmp;
    int ret = -1;

    if (pe >= rofi->desc.nodes) { // ROFI-L2
        ERR_MSG("PE %lu is out of range (%u PEs)", pe, rofi->desc.nodes);
        return -1;
    }
    pthread_rwlock_rdlock(&rofi->mr_lock);
    HASH_ITER(hh, mr_tab, el, tmp) {
        if (el->start <= addr && addr < (el->start + el->size)) {
            mr_fill_info(el, pe, out);
            ret = 0;
            break;
        }
    }
    pthread_rwlock_unlock(&rofi->mr_lock);
    return ret;
}

/* ROFI-L1: as mr_lookup, for an address in PE `remote_id`'s copy of a region. */
int mr_lookup_from_remote(rofi_transport_t *rofi, const void *remote_addr, unsigned long remote_id, rofi_mr_info *out) {
    rofi_mr_desc *el, *tmp;
    int ret = -1;

    if (remote_id >= rofi->desc.nodes) { // ROFI-L2
        ERR_MSG("PE %lu is out of range (%u PEs)", remote_id, rofi->desc.nodes);
        return -1;
    }
    pthread_rwlock_rdlock(&rofi->mr_lock);
    HASH_ITER(hh, mr_tab, el, tmp) {
        void *start = (void *)el->iov[remote_id].addr;
        void *end = start + el->size;
        if (start <= remote_addr && remote_addr < end) {
            mr_fill_info(el, remote_id, out);
            ret = 0;
            break;
        }
    }
    pthread_rwlock_unlock(&rofi->mr_lock);
    return ret;
}

int mr_rm(rofi_transport_t *rofi, void *addr) {
    rofi_mr_desc *el, *tmp;
    int ret = 0;

    pthread_rwlock_wrlock(&rofi->mr_lock);
    HASH_ITER(hh, mr_tab, el, tmp) {
        if (el->start == addr) {
            DEBUG_MSG("Removing memory region %p size 0x%lx", el->start, el->size);
            HASH_DEL(mr_tab, el);
            fi_close((struct fid *)el->fid);
            if (!el->external)
                munmap(el->start, el->size);
            free(el->iov);
            free(el);
            goto out;
        }
    }
    ERR_MSG("Memory region %p not found!", addr);
    ret = -1;

out:
    pthread_rwlock_unlock(&rofi->mr_lock);
    return ret;
}

int mr_free(rofi_transport_t *rofi) {
    rofi_mr_desc *el, *tmp;

    pthread_rwlock_wrlock(&rofi->mr_lock);
    HASH_ITER(hh, mr_tab, el, tmp) {
        DEBUG_MSG("\t MR ADDR=%p size=%ld mode=0x%x",
                  el->start, el->size, el->mode);
        HASH_DEL(mr_tab, el);
        fi_close((struct fid *)el->fid);
        if (!el->external)
            munmap(el->start, el->size);
        free(el->iov);
        free(el);
    }
    pthread_rwlock_unlock(&rofi->mr_lock);
    return 0;
}
