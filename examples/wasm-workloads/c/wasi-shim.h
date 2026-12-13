/* declarations for wasi-shim.c (wasi-libc's unistd.h has no owners). */
#include <sys/types.h>
int chown(const char *path, uid_t uid, gid_t gid);
int fchown(int fd, uid_t uid, gid_t gid);
