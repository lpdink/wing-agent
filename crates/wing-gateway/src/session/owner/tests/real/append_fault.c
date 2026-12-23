#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>

static int target(int fd, const char *path) {
    struct stat expected, actual;
    return stat(path, &expected) == 0 && fstat(fd, &actual) == 0 &&
           expected.st_dev == actual.st_dev && expected.st_ino == actual.st_ino;
}

static int fail(int fd, const char *flag, const char *marker, int once) {
    if (!target(fd, "append-target") || (once ? unlink(flag) : access(flag, F_OK)) != 0) return 0;
    int mark = open(marker, O_WRONLY | O_CREAT | O_CLOEXEC, 0600);
    if (mark >= 0) close(mark);
    errno = EIO;
    return 1;
}

static void hold_sync(int fd) {
    if (!target(fd, "append-hold-target") || access("append-sync-hold", F_OK) != 0) return;
    int mark = open("append-sync-entered", O_WRONLY | O_CREAT | O_CLOEXEC, 0600);
    if (mark < 0) return;
    close(mark);
    for (int attempt = 0; attempt < 5000 && access("append-sync-hold", F_OK) == 0; ++attempt)
        usleep(2000);
}

#define INTERPOSE_SYNC(name) \
    int name(int fd) { \
        hold_sync(fd); \
        if (fail(fd, "append-sync-error", "append-sync-hit", 1)) return -1; \
        int (*next)(int) = dlsym(RTLD_NEXT, #name); \
        return next(fd); \
    }
INTERPOSE_SYNC(fsync)
INTERPOSE_SYNC(fdatasync)

#define INTERPOSE_TRUNCATE(name, offset) \
    int name(int fd, offset size) { \
        if (fail(fd, "append-truncate-error", "append-truncate-hit", 0)) return -1; \
        int (*next)(int, offset) = dlsym(RTLD_NEXT, #name); \
        return next(fd, size); \
    }
INTERPOSE_TRUNCATE(ftruncate, off_t)
INTERPOSE_TRUNCATE(ftruncate64, off64_t)
