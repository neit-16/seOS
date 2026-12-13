/* what wasi-libc does not have and the C programs call. Linked beside their
 * unchanged sources; each says "not supported", as a system without the feature would. */
#include <errno.h>
#include <stdio.h>
#include <sys/types.h>

/* No owners in WASI. */
int chown(const char *path, uid_t uid, gid_t gid) {
    (void)path; (void)uid; (void)gid;
    errno = ENOTSUP;
    return -1;
}

int fchown(int fd, uid_t uid, gid_t gid) {
    (void)fd; (void)uid; (void)gid;
    errno = ENOTSUP;
    return -1;
}

/* No temporary directory a module may rely on. */
FILE *tmpfile(void) {
    errno = ENOTSUP;
    return NULL;
}
