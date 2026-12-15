
#ifndef ROFI_MR_H
#define ROFI_MR_H

#include <pthread.h>
#include <rdma/fi_rma.h> /* ROFI-L1: rofi_mr_info holds a struct fi_rma_iov by value */

typedef struct {
    void *start;
    size_t size;
    unsigned int mode;
    struct fid_mr *fid;
    struct fi_context2 ctx;
    uint64_t mr_key;
    void *mr_desc;
    struct fi_rma_iov *iov;
    int external; /* 1: the memory belongs to the caller; it is registered, never mapped or unmapped here */
    UT_hash_handle hh;
} rofi_mr_desc; 

/* ROFI-L1: what an RMA or atomic operation needs from a region, copied while mr_lock is held. mr_get returns the table
 * entry itself, after dropping the lock, so a concurrent rofi_release could free it while the caller still reads it. */
typedef struct {
    void *start;
    size_t size;
    void *mr_desc;
    uint64_t mr_key;
    struct fi_rma_iov remote; /* the region on the PE the lookup was made for */
} rofi_mr_info;

int mr_init(void);
int mr_lookup(rofi_transport_t *rofi, const void *addr, unsigned long pe, rofi_mr_info *out);
int mr_lookup_from_remote(rofi_transport_t *rofi, const void *remote_addr, unsigned long remote_id, rofi_mr_info *out);
rofi_mr_desc *mr_add(rofi_transport_t *rofi, size_t, unsigned long);
rofi_mr_desc *mr_add_external(rofi_transport_t *rofi, void *, size_t, unsigned long);
rofi_mr_desc *mr_get(rofi_transport_t *rofi, const void *);
rofi_mr_desc *mr_get_from_remote(rofi_transport_t *rofi, const void *, unsigned long);
int mr_free(rofi_transport_t *rofi);
int mr_rm(rofi_transport_t *rofi, void *);

#endif