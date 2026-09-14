#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <unistd.h>

/*
 * LD_PRELOAD fault-injection shim for tests only: lets a small set of
 * syscalls be forced to fail via environment variables, so a handful of
 * genuinely-hard-to-reach error paths in state.rs/config.rs (an flock()
 * failure, an fsync() failure, a std::env::current_exe() failure) can be
 * exercised deterministically end-to-end through the real compiled `cm`
 * binary, without a second process holding a conflicting lock (racy) or
 * any real disk/hardware fault. Never linked into the production binary -
 * test-only, loaded via LD_PRELOAD from a handful of integration tests.
 *
 * - CM_TEST_FAIL_FLOCK set -> every flock() call fails with ENOLCK.
 * - CM_TEST_FAIL_FSYNC set -> every fsync() call fails with EIO.
 * - CM_TEST_FAIL_CURRENT_EXE set -> readlink("/proc/self/exe", ...) fails
 *   with EACCES (std::env::current_exe() on Linux is implemented as
 *   exactly this one readlink call), while every other readlink() call
 *   is left alone so normal symlink resolution elsewhere is unaffected.
 */
int flock(int fd, int operation) {
    if (getenv("CM_TEST_FAIL_FLOCK") != NULL) {
        errno = ENOLCK;
        return -1;
    }
    static int (*real_flock)(int, int) = NULL;
    if (!real_flock) {
        real_flock = dlsym(RTLD_NEXT, "flock");
    }
    return real_flock(fd, operation);
}

int fsync(int fd) {
    if (getenv("CM_TEST_FAIL_FSYNC") != NULL) {
        errno = EIO;
        return -1;
    }
    static int (*real_fsync)(int) = NULL;
    if (!real_fsync) {
        real_fsync = dlsym(RTLD_NEXT, "fsync");
    }
    return real_fsync(fd);
}

ssize_t readlink(const char *path, char *buf, size_t bufsiz) {
    static ssize_t (*real_readlink)(const char *, char *, size_t) = NULL;
    if (!real_readlink) {
        real_readlink = dlsym(RTLD_NEXT, "readlink");
    }
    if (getenv("CM_TEST_FAIL_CURRENT_EXE") != NULL && path != NULL
        && strcmp(path, "/proc/self/exe") == 0) {
        errno = EACCES;
        return -1;
    }
    return real_readlink(path, buf, bufsiz);
}
