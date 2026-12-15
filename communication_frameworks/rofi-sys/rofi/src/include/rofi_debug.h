#ifndef ROFI_DEBUG_H
#define ROFI_DEBUG_H

#include <sys/syscall.h>
#include <sys/types.h>
#include <unistd.h>

/* ROFI-H1: the thread id is a long (syscall's return type) printed with %d, so it is cast to int (Linux thread ids fit).
 * ROFI-H3: the fprintf results are discarded on purpose with a (void) cast; a failed diagnostic write has no recovery. */
#define ROFI_GETTID() ((int)syscall(__NR_gettid))

#ifdef _DEBUG
#define DEBUG_MSG(fmt, ...)                                                                                                            \
    do {                                                                                                                               \
        (void)fprintf(stderr, "[ROFI DEBUG][PE: %d][TID: %d][%s][%s:%d] " fmt "\n", rt_get_rank(), ROFI_GETTID(), __func__, __FILE__, \
                      __LINE__, ##__VA_ARGS__);                                                                                        \
    } while (0)
#else
#define DEBUG_MSG(fmt, args...)
#endif

#define PRINT_MSG(fmt, ...)                                                                                                      \
    do {                                                                                                                         \
        (void)fprintf(stdout, "[ROFI][PE: %d][TID: %d][%s][%s:%d] " fmt "\n", rt_get_rank(), ROFI_GETTID(), __func__, __FILE__, \
                      __LINE__, ##__VA_ARGS__);                                                                                  \
    } while (0)

#define WARN_MSG(fmt, args...) (void)fprintf(stderr, "[ROFI WARNING][PE: %d][TID: %d][%s][%s:%d] " fmt "\n", rt_get_rank(), ROFI_GETTID(), __func__, __FILE__, __LINE__, ##args)

#define ERR_MSG(fmt, args...) (void)fprintf(stderr, "[ROFI ERROR][PE: %d][TID: %d][%s][%s:%d] " fmt "\n", rt_get_rank(), ROFI_GETTID(), __func__, __FILE__, __LINE__, ##args)

#endif
