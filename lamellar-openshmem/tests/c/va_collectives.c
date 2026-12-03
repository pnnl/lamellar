/* Whole-team collectives while the symmetric heap is mapped at a canonical address (SHMEM_SYMMETRIC_VA=1; the runner sets it).
 * The heap is then registered with the runtime as external memory, which must still support the runtime's collectives:
 * reduction (sum_to_all), broadcast and fcollect, each with the source in the symmetric heap and with the source in the data
 * segment (a static array, which takes the staging path). Also checks that shmem_malloc returns the same address on every PE,
 * which is what SHMEM_SYMMETRIC_VA promises. Every PE prints "va_collectives OK" when its checks pass. */
#include <shmem.h>
#include <stdio.h>
#include <stdlib.h>

#define N 19

static long gsrc[N]; /* data segment: a non-heap source */
static long gred[N];
static long g_ptr_slot; /* symmetric (data segment) slot used to compare addresses */

static int me, np, bad;

static void fail(const char *what, int i, long got, long want) {
    if (bad < 8) fprintf(stderr, "PE%d %s[%d]: got %ld want %ld\n", me, what, i, got, want);
    bad++;
}

int main(void) {
    shmem_init();
    me = shmem_my_pe();
    np = shmem_n_pes();

    long *src = shmem_malloc(N * sizeof(long)), *dst = shmem_malloc(N * sizeof(long));
    long *all = shmem_malloc((size_t)np * N * sizeof(long));
    long *wrk = shmem_malloc((N / 2 + 1 + SHMEM_REDUCE_MIN_WRKDATA_SIZE) * sizeof(long));
    long *rsync = shmem_malloc(SHMEM_REDUCE_SYNC_SIZE * sizeof(long));
    long *bsync = shmem_malloc(SHMEM_BCAST_SYNC_SIZE * sizeof(long));
    long *csync = shmem_malloc(SHMEM_COLLECT_SYNC_SIZE * sizeof(long));
    for (int i = 0; i < SHMEM_REDUCE_SYNC_SIZE; i++) rsync[i] = SHMEM_SYNC_VALUE;
    for (int i = 0; i < SHMEM_BCAST_SYNC_SIZE; i++) bsync[i] = SHMEM_SYNC_VALUE;
    for (int i = 0; i < SHMEM_COLLECT_SYNC_SIZE; i++) csync[i] = SHMEM_SYNC_VALUE;
    for (int i = 0; i < N; i++) { src[i] = me * 100 + i; gsrc[i] = me * 100 + i; dst[i] = -1; }
    shmem_barrier_all();

    /* the promise of SHMEM_SYMMETRIC_VA: the same address on every PE */
    g_ptr_slot = (long)(size_t)src;
    shmem_barrier_all();
    if (shmem_long_g(&g_ptr_slot, (me + 1) % np) != g_ptr_slot) fail("symmetric address", 0, 0, 0);

    /* sum_to_all, heap source then data-segment source */
    for (int pass = 0; pass < 2; pass++) {
        long *s = pass ? gred : src, *d = dst;
        if (pass) for (int i = 0; i < N; i++) gred[i] = me * 100 + i;
        shmem_barrier_all();
        shmem_long_sum_to_all(d, s, N, 0, 0, np, wrk, rsync);
        shmem_barrier_all();
        for (int i = 0; i < N; i++) {
            long want = 0;
            for (int p = 0; p < np; p++) want += p * 100 + i;
            if (d[i] != want) fail(pass ? "sum_to_all (data segment source)" : "sum_to_all (heap source)", i, d[i], want);
        }
    }

    /* broadcast64 from PE np-1 (the root's own dest is not written) */
    for (int pass = 0; pass < 2; pass++) {
        long *s = pass ? gsrc : src;
        for (int i = 0; i < N; i++) dst[i] = -1;
        shmem_barrier_all();
        shmem_broadcast64(dst, s, N, np - 1, 0, 0, np, bsync);
        shmem_barrier_all();
        if (me != np - 1)
            for (int i = 0; i < N; i++)
                if (dst[i] != (np - 1) * 100 + i) fail(pass ? "broadcast64 (data segment source)" : "broadcast64 (heap source)", i, dst[i], (np - 1) * 100 + i);
    }

    /* fcollect64 */
    for (int pass = 0; pass < 2; pass++) {
        long *s = pass ? gsrc : src;
        for (int i = 0; i < np * N; i++) all[i] = -1;
        shmem_barrier_all();
        shmem_fcollect64(all, s, N, 0, 0, np, csync);
        shmem_barrier_all();
        for (int p = 0; p < np; p++)
            for (int i = 0; i < N; i++)
                if (all[p * N + i] != p * 100 + i) fail(pass ? "fcollect64 (data segment source)" : "fcollect64 (heap source)", p * N + i, all[p * N + i], p * 100 + i);
    }

    shmem_barrier_all();
    if (bad) { fprintf(stderr, "PE%d va_collectives FAILED: %d mismatches\n", me, bad); shmem_global_exit(1); }
    printf("PE %d/%d va_collectives OK\n", me, np);
    shmem_free(csync); shmem_free(bsync); shmem_free(rsync); shmem_free(wrk);
    shmem_free(all); shmem_free(dst); shmem_free(src);
    shmem_finalize();
    return 0;
}
