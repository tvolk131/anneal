/* Client written against zlib 1.3.1, deployed where zlib 1.2.11 is still installed. */
#include <stdio.h>
#include <zlib.h>

int main(void) {
    static const Bytef a[] = "first half ", b[] = "second half";
    uLong ca = crc32(0L, a, sizeof a - 1), cb = crc32(0L, b, sizeof b - 1);
    uLong op = crc32_combine_gen(sizeof b - 1);   /* added in zlib 1.2.12 */
    printf("crc32 combined %08lx\n", crc32_combine_op(ca, cb, op));
    return 0;
}
