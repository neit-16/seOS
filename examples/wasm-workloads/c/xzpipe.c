/* `xzpipe -z|-d <in> <out>`: liblzma (xz 5.8.5, unchanged) compresses a file to
 * the .xz format (preset 6, CRC64: xz's defaults) or decompresses one. xz's own command line
 * needs signals, alarms and owners, which WASI does not have; this is the library alone. */
#include <lzma.h>
#include <stdio.h>
#include <string.h>

int main(int argc, char **argv) {
    if (argc != 4 || (strcmp(argv[1], "-z") && strcmp(argv[1], "-d"))) {
        fprintf(stderr, "usage: xzpipe -z|-d <in> <out>\n");
        return 2;
    }
    FILE *in = fopen(argv[2], "rb"), *out = fopen(argv[3], "wb");
    if (!in || !out) {
        perror("xzpipe");
        return 1;
    }
    lzma_stream s = LZMA_STREAM_INIT;
    lzma_ret r = argv[1][1] == 'z' ? lzma_easy_encoder(&s, 6, LZMA_CHECK_CRC64)
                                   : lzma_stream_decoder(&s, UINT64_MAX, 0);
    if (r != LZMA_OK) {
        fprintf(stderr, "xzpipe: lzma init %d\n", r);
        return 1;
    }
    static uint8_t ibuf[1 << 16], obuf[1 << 16];
    lzma_action action = LZMA_RUN;
    unsigned long long total_in = 0, total_out = 0;
    s.next_out = obuf;
    s.avail_out = sizeof obuf;
    for (;;) {
        if (s.avail_in == 0 && action == LZMA_RUN) {
            s.next_in = ibuf;
            s.avail_in = fread(ibuf, 1, sizeof ibuf, in);
            total_in += s.avail_in;
            if (feof(in)) action = LZMA_FINISH;
        }
        r = lzma_code(&s, action);
        if (s.avail_out == 0 || r == LZMA_STREAM_END) {
            size_t n = sizeof obuf - s.avail_out;
            fwrite(obuf, 1, n, out);
            total_out += n;
            s.next_out = obuf;
            s.avail_out = sizeof obuf;
        }
        if (r == LZMA_STREAM_END) break;
        if (r != LZMA_OK) {
            fprintf(stderr, "xzpipe: lzma error %d\n", r);
            return 1;
        }
    }
    lzma_end(&s);
    fclose(out);
    printf("xzpipe %s: %llu bytes in, %llu bytes out\n", argv[1], total_in, total_out);
    return 0;
}
