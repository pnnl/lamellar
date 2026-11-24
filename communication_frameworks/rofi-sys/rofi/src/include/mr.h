
#ifndef ROFI_MR_H
#define ROFI_MR_H

#include <pthread.h>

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

int mr_init(void);
rofi_mr_desc *mr_add(rofi_transport_t *rofi, size_t, unsigned long);
rofi_mr_desc *mr_add_external(rofi_transport_t *rofi, void *, size_t, unsigned long);
rofi_mr_desc *mr_get(rofi_transport_t *rofi, const void *);
rofi_mr_desc *mr_get_from_remote(rofi_transport_t *rofi, const void *, unsigned long);
int mr_free(rofi_transport_t *rofi);
int mr_rm(rofi_transport_t *rofi, void *);

#endif