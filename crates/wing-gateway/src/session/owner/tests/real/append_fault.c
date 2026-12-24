#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <string.h>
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

static int refuse_event_sync(int fd, const char *event, const char *flag, const char *marker) {
    if (!target(fd, "append-target") || access(flag, F_OK) != 0) return 0;
    struct stat info;
    if (fstat(fd, &info) != 0) return 0;
    char tail[1024];
    off_t start = info.st_size > (off_t)sizeof(tail) ? info.st_size - (off_t)sizeof(tail) : 0;
    ssize_t count = pread(fd, tail, sizeof(tail), start);
    if (count < 2) return 0;
    char *previous = memrchr(tail, '\n', count - 1);
    char *line = previous ? previous + 1 : tail;
    if (memmem(line, tail + count - line, event, strlen(event)) == NULL) return 0;
    return fail(fd, flag, marker, 1);
}

#define INTERPOSE_SYNC(name) \
    int name(int fd) { \
        hold_sync(fd); \
        if (refuse_event_sync(fd, "\"type\":\"done\"", "append-done-error", "append-done-hit") || \
            refuse_event_sync(fd, "\"type\":\"user_message_accepted\"", "append-steer-error", "append-steer-hit") || \
            fail(fd, "append-sync-error", "append-sync-hit", 1)) return -1; \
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
