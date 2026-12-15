/*
 * A model of the PMI-1 runtime for Goblint (see run-goblint.sh). Two ranks, this process is rank 0. The KVS keeps the
 * last value put and returns it for every key, which has the length rt_get expects, so the exchange paths in rt.c and
 * transport.c decode a well-formed value. Every call can also fail (__VERIFIER_nondet_int) so error paths are analysed.
 * pmi.h maps the PMI_* names onto the ROFI-private namespace, as in the real builds.
 */
#include <string.h>

#include "pmi.h"

extern int __VERIFIER_nondet_int(void);

#define M_LEN 256
static char m_value[M_LEN];

static int m_ret(void) { return __VERIFIER_nondet_int() ? PMI_FAIL : PMI_SUCCESS; }

int PMI_Init(int *spawned) { *spawned = 0; return m_ret(); }
int PMI_Initialized(int *initialized) { *initialized = __VERIFIER_nondet_int() != 0; return m_ret(); }
int PMI_Finalize(void) { return PMI_SUCCESS; }
int PMI_Get_size(int *size) { *size = 2; return m_ret(); }
int PMI_Get_rank(int *rank) { *rank = 0; return m_ret(); }
int PMI_Barrier(void) { return m_ret(); }
int PMI_Abort(int exit_code, const char error_msg[]) { (void)exit_code; (void)error_msg; return PMI_SUCCESS; }
int PMI_KVS_Get_my_name(char kvsname[], int length) {
    if (length > 0) { strncpy(kvsname, "kvs", (size_t)length); kvsname[length - 1] = '\0'; }
    return m_ret();
}
int PMI_KVS_Get_name_length_max(int *length) { *length = 64; return m_ret(); }
int PMI_KVS_Get_key_length_max(int *length) { *length = 64; return m_ret(); }
int PMI_KVS_Get_value_length_max(int *length) { *length = M_LEN; return m_ret(); }
int PMI_KVS_Put(const char kvsname[], const char key[], const char value[]) {
    (void)kvsname; (void)key;
    strncpy(m_value, value, M_LEN - 1);
    return m_ret();
}
int PMI_KVS_Commit(const char kvsname[]) { (void)kvsname; return m_ret(); }
int PMI_KVS_Get(const char kvsname[], const char key[], char value[], int length) {
    (void)kvsname; (void)key;
    if (length <= 0) return PMI_FAIL;
    strncpy(value, m_value, (size_t)length - 1);
    value[length - 1] = '\0';
    return m_ret();
}
