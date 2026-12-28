// NON-PRODUCTION assay apparatus. LD_PRELOAD shim for fsync and fdatasync:
//   PROSPECT_FSYNC_DELAY_US  sleep this long after each real sync (a slower disk)
//   PROSPECT_FSYNC_LOG       append "<size> <path>" for each finished sync, with the file size
//                            read BEFORE the sync, so the log never claims more than is durable
// Counts syncs of files under a "/wal/" directory.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

static atomic_uint_fast64_t wal_syncs;
static long delay_us;
static int log_fd = -1;
static int (*real_fsync)(int), (*real_fdatasync)(int);

__attribute__((constructor)) static void init(void) {
    real_fsync = (int (*)(int))dlsym(RTLD_NEXT, "fsync");
    real_fdatasync = (int (*)(int))dlsym(RTLD_NEXT, "fdatasync");
    const char *d = getenv("PROSPECT_FSYNC_DELAY_US");
    delay_us = d ? atol(d) : 0;
    const char *l = getenv("PROSPECT_FSYNC_LOG");
    if (l) log_fd = open(l, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0644);
}

uint64_t prospect_wal_syncs(void) { return atomic_load(&wal_syncs); }

static int sync_with(int (*real)(int), int fd) {
    char link[64], path[4096];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, path, sizeof path - 1);
    path[n > 0 ? n : 0] = 0;
    struct stat st = {0};
    fstat(fd, &st);
    int rc = real(fd), saved = errno;
    if (delay_us > 0) {
        struct timespec t = {delay_us / 1000000, (delay_us % 1000000) * 1000};
        while (nanosleep(&t, &t) != 0 && errno == EINTR) {}
    }
    if (rc == 0) {
        if (strstr(path, "/wal/")) atomic_fetch_add(&wal_syncs, 1);
        if (log_fd >= 0) dprintf(log_fd, "%lld %s\n", (long long)st.st_size, path);
    }
    errno = saved;
    return rc;
}
int fsync(int fd) { return sync_with(real_fsync, fd); }
int fdatasync(int fd) { return sync_with(real_fdatasync, fd); }
