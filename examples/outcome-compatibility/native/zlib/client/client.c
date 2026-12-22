/* Old client: written and built against zlib 1.2.11 (the released ABI). */
#include <stdio.h>
#include <string.h>
#include <zlib.h>

static const char text[] =
    "Anneal compatibility probe: the quick brown fox jumps over the lazy dog. "
    "Anneal compatibility probe: the quick brown fox jumps over the lazy dog.";

static int roundtrip(int level) {
    Bytef packed[512], unpacked[512];
    uLongf plen = sizeof packed, ulen = sizeof unpacked;
    if (compress2(packed, &plen, (const Bytef *)text, sizeof text, level) != Z_OK) return 1;
    if (uncompress(unpacked, &ulen, packed, plen) != Z_OK) return 2;
    if (ulen != sizeof text || memcmp(unpacked, text, ulen) != 0) return 3;
    printf("level %d roundtrip ok (%lu bytes)\n", level, (unsigned long)ulen);
    return 0;
}

static int stream(void) {
    z_stream s;
    Bytef out[512];
    memset(&s, 0, sizeof s);
    if (deflateInit2(&s, 6, Z_DEFLATED, 15 + 16, 8, Z_DEFAULT_STRATEGY) != Z_OK) return 4;
    s.next_in = (Bytef *)text; s.avail_in = sizeof text;
    s.next_out = out; s.avail_out = sizeof out;
    if (deflate(&s, Z_FINISH) != Z_STREAM_END) return 5;
    printf("gzip stream total_in %lu adler/crc %08lx\n", (unsigned long)s.total_in, (unsigned long)s.adler);
    deflateEnd(&s);
    return 0;
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "checksums";
    if (strcmp(mode, "checksums") == 0) {
        uLong a = adler32(adler32(0L, Z_NULL, 0), (const Bytef *)text, sizeof text);
        uLong c = crc32(crc32(0L, Z_NULL, 0), (const Bytef *)text, sizeof text);
        uLong c2 = crc32_combine(crc32(0L, (const Bytef *)text, 10), crc32(0L, (const Bytef *)text + 10, sizeof text - 10), sizeof text - 10);
        printf("adler32 %08lx\ncrc32 %08lx\ncrc32_combine %08lx\n", a, c, c2);
        return c == c2 ? 0 : 9;
    }
    if (strcmp(mode, "roundtrip") == 0) return roundtrip(1) || roundtrip(9);
    if (strcmp(mode, "stream") == 0) return stream();
    if (strcmp(mode, "bound") == 0) {
        printf("compressBound(1000) %lu\n", (unsigned long)compressBound(1000));
        return 0;
    }
    if (strcmp(mode, "version") == 0) {
        printf("major %c\n", zlibVersion()[0]);
        return 0;
    }
    fprintf(stderr, "unknown mode %s\n", mode);
    return 64;
}
