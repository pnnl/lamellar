/* ROFI's bundled PMI client is private implementation, not a replacement for
 * an application's independently selected PMI1/PMI2 library. Keep both its
 * public-looking entry points and its MPICH-derived helpers out of that ABI.
 * Include this from the shim headers so definitions AND rt.c's calls agree in
 * wire-PMI and PMIx-backed builds, including shared libraries.
 */
#ifndef ROFI_PMI_NAMESPACE_H
#define ROFI_PMI_NAMESPACE_H

#define PMI_Init rofi_pmi_Init
#define PMI_Initialized rofi_pmi_Initialized
#define PMI_Finalize rofi_pmi_Finalize
#define PMI_Get_size rofi_pmi_Get_size
#define PMI_Get_rank rofi_pmi_Get_rank
#define PMI_Get_universe_size rofi_pmi_Get_universe_size
#define PMI_Get_appnum rofi_pmi_Get_appnum
#define PMI_Publish_name rofi_pmi_Publish_name
#define PMI_Unpublish_name rofi_pmi_Unpublish_name
#define PMI_Lookup_name rofi_pmi_Lookup_name
#define PMI_Barrier rofi_pmi_Barrier
#define PMI_Abort rofi_pmi_Abort
#define PMI_KVS_Get_my_name rofi_pmi_KVS_Get_my_name
#define PMI_KVS_Get_name_length_max rofi_pmi_KVS_Get_name_length_max
#define PMI_KVS_Get_key_length_max rofi_pmi_KVS_Get_key_length_max
#define PMI_KVS_Get_value_length_max rofi_pmi_KVS_Get_value_length_max
#define PMI_KVS_Put rofi_pmi_KVS_Put
#define PMI_KVS_Commit rofi_pmi_KVS_Commit
#define PMI_KVS_Get rofi_pmi_KVS_Get
#define PMI_Spawn_multiple rofi_pmi_Spawn_multiple

#define PMIU_Set_rank rofi_pmiu_Set_rank
#define PMIU_SetServer rofi_pmiu_SetServer
#define PMIU_printf rofi_pmiu_printf
#define PMIU_readline rofi_pmiu_readline
#define PMIU_writeline rofi_pmiu_writeline
#define PMIU_parse_keyvals rofi_pmiu_parse_keyvals
#define PMIU_dump_keyvals rofi_pmiu_dump_keyvals
#define PMIU_getval rofi_pmiu_getval
#define PMIU_chgval rofi_pmiu_chgval

#endif
