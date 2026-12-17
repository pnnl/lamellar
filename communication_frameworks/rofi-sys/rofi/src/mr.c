#include <assert.h>
#include <inttypes.h> /* ROFI-H1: PRIx64 and friends */
#include <pthread.h>
#include <rdma/fi_rma.h>
#include <stdio.h>
#include <sys/mman.h>

#define ROFI_TRANSPORT_NO_GLOBAL // ROFI-H4: see rofi_internal.h
#include <rofi_debug.h>
#include <rofi_internal.h>

/* ROFI-H19: ROFI is Linux-only; the macOS (mach-o) data-segment code was removed. */
/* Declare data_start and end as weak to avoid a linker error if the symbols
 * are not present.  During initialization we check if the symbols exist. */
#pragma weak __data_start
#pragma weak _end
extern int __data_start;
extern int _end;

rofi_mr_desc *mr_tab = NULL;
void *mr_next_addr;
uint64_t mr_next_key = 0;
void *ofi_data_base = NULL;
unsigned long ofi_data_length = 0;

extern struct fid_domain *domain;

int mr_init() {
    mr_tab = NULL;

    if (&__data_start == (int *)0 || &_end == (int *)0)
        ERR_MSG("Unable to locate symmetric data segment (%p, %p)\n",
                (void *)&__data_start, (void *)&_end);

    ofi_data_base = (void *)&__data_start;
    ofi_data_length = (unsigned long)((char *)&_end - (char *)&__data_start); // ROFI-H5: the type of ofi_data_length
    mr_next_addr = (void *)(((unsigned long)ofi_data_base + ofi_data_length + GIGA) & ~(GIGA - 1));

    DEBUG_MSG("data base=%p length=%lu next address=%p", ofi_data_base, ofi_data_length, mr_next_addr); // ROFI-H1: format matches the argument type
    return 0;
}

/* ROFI-B1: registers [addr, addr + size) for remote access and stores the MR in el->fid. Takes rofi->lock (FI_THREAD_DOMAIN:
 * see mr_add); the caller holds neither rofi->lock nor mr_lock. Returns 0 or the libfabric error, with nothing left
 * registered on failure. */
static int mr_register(rofi_transport_t *rofi, rofi_mr_desc *el, void *addr, size_t size, uint64_t key)
    ROFI_EXCLUDES(rofi->lock, rofi->mr_lock) {
    rofi_mutex_lock(&rofi->lock);
    int err = fi_mr_reg(rofi->domain, addr, size,
                        FI_READ | FI_WRITE | FI_REMOTE_READ | FI_REMOTE_WRITE,
                        0, key, 0x0,
                        &(el->fid), &(el->ctx));
    if (err != FI_SUCCESS) {
        rofi_mutex_unlock(&rofi->lock);
        ERR_MSG("Error creating OFI memory region (%d). Aborting.", err);
        return err;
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
    rofi_mutex_unlock(&rofi->lock);
    return 0;

#ifdef __OFI_PROV_CXI__
err_mr:
    (void)fi_close((struct fid *)el->fid); // ROFI-R11: as mr_add_external does; ROFI-H3: already failing, result unused
    rofi_mutex_unlock(&rofi->lock);
    return err;
#endif
}

/* ROFI-B1: closes a registration made by mr_register, under rofi->lock. Returns fi_close's result. */
static int mr_deregister(rofi_transport_t *rofi, rofi_mr_desc *el) ROFI_EXCLUDES(rofi->lock, rofi->mr_lock) {
    rofi_mutex_lock(&rofi->lock);
    int err = fi_close((struct fid *)el->fid);
    rofi_mutex_unlock(&rofi->lock);
    return err;
}

rofi_mr_desc *mr_add(rofi_transport_t *rofi, size_t size, unsigned long mode) {
    rofi_mr_desc *el; // ROFI-H7: tmp went with the removed lookup
    void *addr = NULL;
    uint64_t key;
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
    for (unsigned int i = 0; i < rofi->desc.nodes; i++) // ROFI-H5
        DEBUG_MSG("\t Node: %u Key: 0x%" PRIx64 " Addr: 0x%" PRIx64, i, (uint64_t)el->iov[i].key, (uint64_t)el->iov[i].addr); // ROFI-H1: was %o (octal) for the node id
#endif

    /* ROFI-B1: mr_lock covers the table and the address/key cursor only. The libfabric calls (fi_mr_reg, and on CXI
     * fi_mr_bind/fi_mr_enable) run under rofi->lock, outside mr_lock: under FI_THREAD_DOMAIN libfabric takes no lock of its
     * own, so every call on the domain's objects must be serialised with the posts, progress and waits, which hold
     * rofi->lock. They used to run under mr_lock only, concurrently with those. mr_lock stays a leaf: it is never held
     * while rofi->lock is taken, and rofi->lock is never held while mr_lock is taken (see ROFI.md, "Lock order"). */
    rofi_rwlock_wrlock(&rofi->mr_lock);
    /* ROFI-H7: removed HASH_FIND_PTR(mr_tab, &addr, tmp) here: addr was always NULL at this point, so it never found
     * anything. mr_add_external keeps its lookup, which is on the caller's address. */

    if (size > SIZE_MAX - PageSize) { // ROFI-H6: the round-up below would wrap to a small size
        ERR_MSG("Memory region size %zu is too large", size);
        rofi_rwlock_unlock(&rofi->mr_lock);
        goto err_iov;
    }
    size = ((PageSize - 1) & size) ? ((size + PageSize) & ~(PageSize - 1)) : size;

    addr = mmap(mr_next_addr, size, PROT_READ | PROT_WRITE,
                MAP_ANON | MAP_PRIVATE, -1, 0);

    if (addr == MAP_FAILED) {
        ERR_MSG("Error mapping memory region (%zu bytes) at %p. Aborting!", size, mr_next_addr); // ROFI-H1: format matches the argument type
        perror("mmap");
        rofi_rwlock_unlock(&rofi->mr_lock);
        goto err_iov;
    }
    /* ROFI-B1: the cursor moves now, before mr_lock is dropped for the registration, so that a concurrent mr_add maps
     * past this region. If the registration fails the hint skips this range; it is only a hint (no MAP_FIXED). */
    key = mr_next_key++;
    mr_next_addr += size;
    rofi_rwlock_unlock(&rofi->mr_lock);

    err = mr_register(rofi, el, addr, size, key);
    if (err != FI_SUCCESS) {
        goto err_mmap;
    }

    // ROFI-H21: removed assert(err == 0); every non-zero err above already jumped to an error label

    el->start = addr;
    el->size = size;
    el->mode = (unsigned int)mode; // ROFI-H5: the field is unsigned int; modes are small flag values
    el->mr_key = fi_mr_key(el->fid);
    el->mr_desc = fi_mr_desc(el->fid);

    rofi_rwlock_wrlock(&rofi->mr_lock);
    HASH_ADD_PTR(mr_tab, start, el);
    DEBUG_MSG("\t Added new memory region: ADDR=%p size=0x%lx mode=%u key=0x%lx desc=%p next=%p",
              el->start, el->size, el->mode, el->mr_key, el->mr_desc, mr_next_addr);
    rofi_rwlock_unlock(&rofi->mr_lock);
    return el;

err_mmap:
    (void)munmap(addr, size); // ROFI-H3: already failing, result unused
err_iov:
    // ROFI-H7: removed the unused err_iov label (ROFI-B1: the label is back, for the paths that now unlock first)
    free(el->iov);
err_el:
    free(el);
err:
    return NULL;
}

/* Register memory the caller owns (for example the data and bss segments, or a buffer from another allocator) so that
 * other PEs can address it. Unlike mr_add nothing is mapped: the region keeps the caller's address and size, and
 * mr_rm / mr_free only deregister it. The size is not rounded up to a page, since that would run past the caller's mapping. */
rofi_mr_desc *mr_add_external(rofi_transport_t *rofi, void *addr, size_t size, unsigned long mode) {
    rofi_mr_desc *el, *tmp;
    uint64_t key;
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

    // ROFI-B1: as mr_add, the registration runs under rofi->lock, outside mr_lock
    rofi_rwlock_wrlock(&rofi->mr_lock);
    HASH_FIND_PTR(mr_tab, &addr, tmp);
    if (tmp) {
        ERR_MSG("Memory region %p is already registered", addr);
        rofi_rwlock_unlock(&rofi->mr_lock);
        goto err_el;
    }
    key = mr_next_key++;
    rofi_rwlock_unlock(&rofi->mr_lock);

    err = mr_register(rofi, el, addr, size, key);
    if (err != FI_SUCCESS) {
        goto err_el;
    }

    el->start = addr;
    el->size = size;
    el->mode = (unsigned int)mode; // ROFI-H5: the field is unsigned int; modes are small flag values
    el->mr_key = fi_mr_key(el->fid);
    el->mr_desc = fi_mr_desc(el->fid);

    rofi_rwlock_wrlock(&rofi->mr_lock);
    /* ROFI-B1: checked again, since mr_lock was dropped for the registration: a concurrent rofi_register_external of
     * the same address may have been added meanwhile (two registrations of one address are a caller error). */
    HASH_FIND_PTR(mr_tab, &addr, tmp);
    if (tmp) {
        rofi_rwlock_unlock(&rofi->mr_lock);
        ERR_MSG("Memory region %p is already registered", addr);
        (void)mr_deregister(rofi, el); // ROFI-H3: already failing, result unused
        goto err_el;
    }
    HASH_ADD_PTR(mr_tab, start, el);
    DEBUG_MSG("\t Added external memory region: ADDR=%p size=0x%lx mode=%u key=0x%lx desc=%p",
              el->start, el->size, el->mode, el->mr_key, el->mr_desc);
    rofi_rwlock_unlock(&rofi->mr_lock);
    return el;

err_el:
    free(el->iov);
    free(el);
    return NULL;
}

rofi_mr_desc *mr_get(rofi_transport_t *rofi, const void *addr) {
    rofi_mr_desc *el = NULL;
    rofi_mr_desc *tmp = NULL;

    rofi_rwlock_rdlock(&rofi->mr_lock);
    HASH_ITER(hh, mr_tab, el, tmp) {
        // DEBUG_MSG("\t MR %p - %p size=%ld mode=0x%x",
        //           el->start, el->start + el->size, el->size, el->mode);
        if (el->start <= addr && addr < (el->start + el->size))
            goto out;
    }
    el = NULL;

out:
    rofi_rwlock_unlock(&rofi->mr_lock);
    return el;
}

rofi_mr_desc *mr_get_from_remote(rofi_transport_t *rofi, const void *remote_addr, unsigned long remote_id) {
    rofi_mr_desc *el = NULL;
    rofi_mr_desc *tmp = NULL;

    if (remote_id >= rofi->desc.nodes) { // ROFI-L2: el->iov has one entry per PE; a larger id read past its end
        ERR_MSG("PE %lu is out of range (%u PEs)", remote_id, rofi->desc.nodes);
        return NULL;
    }
    rofi_rwlock_rdlock(&rofi->mr_lock);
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
    rofi_rwlock_unlock(&rofi->mr_lock);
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
    rofi_rwlock_rdlock(&rofi->mr_lock);
    HASH_ITER(hh, mr_tab, el, tmp) {
        if (el->start <= addr && (const char *)addr < ((const char *)el->start + el->size)) {
            mr_fill_info(el, pe, out);
            ret = 0;
            break;
        }
    }
    rofi_rwlock_unlock(&rofi->mr_lock);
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
    rofi_rwlock_rdlock(&rofi->mr_lock);
    HASH_ITER(hh, mr_tab, el, tmp) {
        const char *start = (const char *)(uintptr_t)el->iov[remote_id].addr;
        const char *end = start + el->size;
        if (start <= (const char *)remote_addr && (const char *)remote_addr < end) {
            mr_fill_info(el, remote_id, out);
            ret = 0;
            break;
        }
    }
    rofi_rwlock_unlock(&rofi->mr_lock);
    return ret;
}

/* ROFI-H3: deregisters and frees a region already removed from mr_tab. A failed fi_close or munmap is reported; the
 * caller's result is unchanged, since the region is gone from the table either way and there is nothing to retry.
 * ROFI-B1: called without mr_lock; fi_close runs under rofi->lock (mr_deregister). Once the region is out of mr_tab
 * nothing can look it up any more (lookups copy what they need under mr_lock, ROFI-L1), so it can be closed and freed
 * after mr_lock is dropped. */
static void mr_release(rofi_transport_t *rofi, rofi_mr_desc *el) ROFI_EXCLUDES(rofi->lock, rofi->mr_lock) {
    int err = mr_deregister(rofi, el);
    if (err) {
        ERR_MSG("Error closing OFI memory region %p (%d)", el->start, err);
    }
    if (!el->external && munmap(el->start, el->size) != 0) {
        perror("munmap");
    }
    free(el->iov);
    free(el);
}

int mr_rm(rofi_transport_t *rofi, void *addr) {
    rofi_mr_desc *el, *tmp, *found = NULL;

    rofi_rwlock_wrlock(&rofi->mr_lock);
    HASH_ITER(hh, mr_tab, el, tmp) {
        if (el->start == addr) {
            DEBUG_MSG("Removing memory region %p size 0x%lx", el->start, el->size);
            HASH_DEL(mr_tab, el);
            found = el;
            break;
        }
    }
    rofi_rwlock_unlock(&rofi->mr_lock);
    if (found == NULL) {
        ERR_MSG("Memory region %p not found!", addr);
        return -1;
    }
    mr_release(rofi, found); // ROFI-H3; ROFI-B1: outside mr_lock
    return 0;
}

int mr_free(rofi_transport_t *rofi) {
    rofi_mr_desc *el, *tmp;

    // ROFI-B1: one region at a time, out of the table under mr_lock, then deregistered without it (mr_release)
    for (;;) {
        rofi_mr_desc *found = NULL;
        rofi_rwlock_wrlock(&rofi->mr_lock);
        HASH_ITER(hh, mr_tab, el, tmp) {
            DEBUG_MSG("\t MR ADDR=%p size=%zu mode=0x%x",
                      el->start, el->size, el->mode); // ROFI-H1: format matches the argument type
            HASH_DEL(mr_tab, el);
            found = el;
            break;
        }
        rofi_rwlock_unlock(&rofi->mr_lock);
        if (found == NULL) {
            break;
        }
        mr_release(rofi, found); // ROFI-H3
    }
    return 0;
}
