/* Native regression for the private PMIx-backed shim's ownership boundary.
 * Link libpmi_simple.a and the same libpmix used to build it; launch with a
 * PMIx process manager. Run once normally and once with argument shim-first.
 */
#include <pmix.h>
#include <stdio.h>
#include <string.h>

extern int rofi_pmi_Init(int *spawned);
extern int rofi_pmi_Initialized(int *initialized);
extern int rofi_pmi_Get_rank(int *rank);
extern int rofi_pmi_Barrier(void);
extern int rofi_pmi_Finalize(void);

int main(int argc, char **argv)
{
    pmix_proc_t proc;
    int spawned, initialized, rank;
    int shim_first = argc > 1 && strcmp(argv[1], "shim-first") == 0;
    if (shim_first && rofi_pmi_Init(&spawned)) return 1;
    if (PMIx_Init(&proc, NULL, 0) != PMIX_SUCCESS) return 2;
    if (!shim_first && rofi_pmi_Init(&spawned)) return 3;
    /* Repeated shim init is idempotent and must not acquire another PMIx ref. */
    if (rofi_pmi_Init(&spawned) || rofi_pmi_Initialized(&initialized) || !initialized)
        return 4;
    if (rofi_pmi_Get_rank(&rank) || rank != (int)proc.rank || rofi_pmi_Barrier())
        return 5;
    if (rofi_pmi_Finalize() || rofi_pmi_Initialized(&initialized) || initialized)
        return 6;
    if (rofi_pmi_Finalize()) return 7;
    /* The independent parent's PMIx reference and connection must survive. */
    if (!PMIx_Initialized() || PMIx_Fence(NULL, 0, NULL, 0) != PMIX_SUCCESS)
        return 8;
    if (PMIx_Finalize(NULL, 0) != PMIX_SUCCESS || PMIx_Initialized()) return 9;
    printf("PASS ownership %s rank=%d\n", shim_first ? "shim-first" : "parent-first", rank);
    return 0;
}
