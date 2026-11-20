/* Native client for pmi2-handshake.py; link against the vendored libpmi2. */
#include <pmi2.h>
int main(void)
{
    int spawned, size, rank, appnum;
    if (PMI2_Init(&spawned, &size, &rank, &appnum) != PMI2_SUCCESS)
        return 1;
    if (size != 1 || rank != 0 || spawned != 0 || appnum != 0)
        return 2;
    return PMI2_Finalize() == PMI2_SUCCESS ? 0 : 3;
}
