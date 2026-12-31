#define _GNU_SOURCE
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/statfs.h>
#include <sys/resource.h>

typedef struct {
    int64_t total;
    int64_t used;
    int64_t avail;
    int32_t ok;
} DeDiskInfo;

DeDiskInfo de_statfs(const char *path) {
    DeDiskInfo out = {0, 0, 0, 0};
    struct statfs st;
    if (statfs(path, &st) == 0) {
        int64_t bs = (int64_t)st.f_bsize;
        out.total = (int64_t)st.f_blocks * bs;
        out.used = ((int64_t)st.f_blocks - (int64_t)st.f_bfree) * bs;
        out.avail = (int64_t)st.f_bavail * bs;
        out.ok = 1;
    }
    return out;
}

int64_t de_gethostname(uint8_t *buf, size_t len) {
    if (len == 0) return 0;
    if (gethostname((char *)buf, len) != 0) return 0;
    buf[len - 1] = 0;
    return (int64_t)strlen((const char *)buf);
}

int64_t de_getcwd(uint8_t *buf, size_t len) {
    if (len == 0) return 0;
    if (getcwd((char *)buf, len) == NULL) return 0;
    return (int64_t)strlen((const char *)buf);
}

void de_exit(int32_t code) {
    _exit(code);
}

int32_t de_isatty(int32_t fd) {
    return isatty(fd) ? 1 : 0;
}

int64_t de_nofile_soft(void) {
    struct rlimit rl;
    if (getrlimit(RLIMIT_NOFILE, &rl) != 0) return 1024;
    return (int64_t)rl.rlim_cur;
}

#include <stdio.h>
int64_t de_fmt_f64_1(double val, uint8_t *buf, size_t len) {
    if (len == 0) return 0;
    int n = snprintf((char *)buf, len, "%.1f", val);
    if (n < 0) return 0;
    if ((size_t)n >= len) return (int64_t)(len - 1);
    return (int64_t)n;
}
