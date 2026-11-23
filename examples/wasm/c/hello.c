/* A WebAssembly program in C for seOS. Build:
 *   $(brew --prefix llvm)/bin/clang --target=wasm32-wasip1 -O2 \
 *     --sysroot=$(brew --prefix wasi-libc)/share/wasi-sysroot -o hello-c.wasm hello.c
 */
#include <stdio.h>

int main(int argc, char **argv) {
    printf("hello from C on seOS\n");
    for (int i = 1; i < argc; i++)
        printf("arg %d: %s\n", i, argv[i]);
    return 0;
}
