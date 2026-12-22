/*
 * Architecture-gated hardware nondeterminism probes for Anneal.
 *
 * Emits Schema v1 JSON matching `probes/py_probes.py`:
 *   - hw_x86_rdtsc   (x86_64 RDTSC cycle counter)
 *   - hw_x86_rdrand  (x86_64 RDRAND hardware RNG, CPUID-gated, SHA-256 hashed)
 *   - hw_arm64_cntvct (ARM64 CNTVCT_EL0 virtual counter)
 *   - hw_arm64_rndr  (ARM64 ARMv8.5 RNDR hardware RNG, feature-gated, SHA-256 hashed)
 *   - selftest-sha256 (internal SHA-256 verification helper for offline tests)
 *
 * Strict invariants:
 *   - Unsupported architectures or missing CPU features ALWAYS emit
 *     `"status": "unsupported"` with an explicit `"reason"` and NEVER fake success.
 *   - Raw hardware random bytes are NEVER written to output; only their SHA-256
 *     digest is emitted.
 */

#include <stdint.h>
#include <stdio.h>
#include <string.h>

#if defined(__APPLE__)
#include <sys/sysctl.h>
#elif defined(__linux__)
#include <sys/auxv.h>
#endif

/* -------------------------------------------------------------------------
 * Minimal portable SHA-256 (FIPS 180-4) so hardware RNG samples are hashed
 * in-process with zero external crypto library dependencies.
 * ------------------------------------------------------------------------- */

typedef struct {
    uint32_t state[8];
    uint64_t bitlen;
    uint8_t data[64];
    size_t datalen;
} sha256_ctx;

static const uint32_t SHA256_K[64] = {
    0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u,
    0x3956c25bu, 0x59f111f1u, 0x923f82a4u, 0xab1c5ed5u,
    0xd807aa98u, 0x12835b01u, 0x243185beu, 0x550c7dc3u,
    0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u, 0xc19bf174u,
    0xe49b69c1u, 0xefbe4786u, 0x0fc19dc6u, 0x240ca1ccu,
    0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau,
    0x983e5152u, 0xa831c66du, 0xb00327c8u, 0xbf597fc7u,
    0xc6e00bf3u, 0xd5a79147u, 0x06ca6351u, 0x14292967u,
    0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu, 0x53380d13u,
    0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u,
    0xa2bfe8a1u, 0xa81a664bu, 0xc24b8b70u, 0xc76c51a3u,
    0xd192e819u, 0xd6990624u, 0xf40e3585u, 0x106aa070u,
    0x19a4c116u, 0x1e376c08u, 0x2748774cu, 0x34b0bcb5u,
    0x391c0cb3u, 0x4ed8aa4au, 0x5b9cca4fu, 0x682e6ff3u,
    0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u,
    0x90befffau, 0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u
};

static uint32_t rotr32(uint32_t x, uint32_t n) {
    return (x >> n) | (x << (32u - n));
}

static void sha256_transform(sha256_ctx *ctx, const uint8_t block[64]) {
    uint32_t m[64];
    for (int i = 0; i < 16; ++i) {
        m[i] = ((uint32_t)block[i * 4] << 24) |
               ((uint32_t)block[i * 4 + 1] << 16) |
               ((uint32_t)block[i * 4 + 2] << 8) |
               ((uint32_t)block[i * 4 + 3]);
    }
    for (int i = 16; i < 64; ++i) {
        uint32_t s0 = rotr32(m[i - 15], 7) ^ rotr32(m[i - 15], 18) ^ (m[i - 15] >> 3);
        uint32_t s1 = rotr32(m[i - 2], 17) ^ rotr32(m[i - 2], 19) ^ (m[i - 2] >> 10);
        m[i] = m[i - 16] + s0 + m[i - 7] + s1;
    }

    uint32_t a = ctx->state[0], b = ctx->state[1], c = ctx->state[2], d = ctx->state[3];
    uint32_t e = ctx->state[4], f = ctx->state[5], g = ctx->state[6], h = ctx->state[7];

    for (int i = 0; i < 64; ++i) {
        uint32_t s1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
        uint32_t ch = (e & f) ^ ((~e) & g);
        uint32_t t1 = h + s1 + ch + SHA256_K[i] + m[i];
        uint32_t s0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
        uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
        uint32_t t2 = s0 + maj;

        h = g; g = f; f = e; e = d + t1;
        d = c; c = b; b = a; a = t1 + t2;
    }

    ctx->state[0] += a; ctx->state[1] += b; ctx->state[2] += c; ctx->state[3] += d;
    ctx->state[4] += e; ctx->state[5] += f; ctx->state[6] += g; ctx->state[7] += h;
}

static void sha256_init(sha256_ctx *ctx) {
    ctx->datalen = 0;
    ctx->bitlen = 0;
    ctx->state[0] = 0x6a09e667u; ctx->state[1] = 0xbb67ae85u;
    ctx->state[2] = 0x3c6ef372u; ctx->state[3] = 0xa54ff53au;
    ctx->state[4] = 0x510e527fu; ctx->state[5] = 0x9b05688cu;
    ctx->state[6] = 0x1f83d9abu; ctx->state[7] = 0x5be0cd19u;
}

static void sha256_update(sha256_ctx *ctx, const uint8_t *data, size_t len) {
    for (size_t i = 0; i < len; ++i) {
        ctx->data[ctx->datalen++] = data[i];
        if (ctx->datalen == 64) {
            sha256_transform(ctx, ctx->data);
            ctx->bitlen += 512;
            ctx->datalen = 0;
        }
    }
}

static void sha256_final_hex(sha256_ctx *ctx, char out_hex[65]) {
    static const char HEX[] = "0123456789abcdef";
    size_t i = ctx->datalen;
    ctx->bitlen += (uint64_t)ctx->datalen * 8u;

    ctx->data[i++] = 0x80u;
    if (i > 56) {
        while (i < 64) ctx->data[i++] = 0x00u;
        sha256_transform(ctx, ctx->data);
        i = 0;
    }
    while (i < 56) ctx->data[i++] = 0x00u;

    for (int j = 0; j < 8; ++j) {
        ctx->data[63 - j] = (uint8_t)(ctx->bitlen >> (j * 8));
    }
    sha256_transform(ctx, ctx->data);

    for (int w = 0; w < 8; ++w) {
        for (int b = 3; b >= 0; --b) {
            uint8_t byte = (uint8_t)(ctx->state[w] >> (b * 8));
            int pos = (w * 4 + (3 - b)) * 2;
            out_hex[pos] = HEX[(byte >> 4) & 0xFu];
            out_hex[pos + 1] = HEX[byte & 0xFu];
        }
    }
    out_hex[64] = '\0';
}

static void sha256_hash_u64_array(const char *tag, const uint64_t *vals, size_t count, char out_hex[65]) {
    sha256_ctx ctx;
    sha256_init(&ctx);
    sha256_update(&ctx, (const uint8_t *)tag, strlen(tag));
    for (size_t i = 0; i < count; ++i) {
        uint8_t be[8];
        for (int b = 0; b < 8; ++b) {
            be[b] = (uint8_t)(vals[i] >> ((7 - b) * 8));
        }
        sha256_update(&ctx, be, 8);
    }
    sha256_final_hex(&ctx, out_hex);
}

/* -------------------------------------------------------------------------
 * Platform helpers
 * ------------------------------------------------------------------------- */

static const char *host_os(void) {
#if defined(__APPLE__)
    return "darwin";
#elif defined(__linux__)
    return "linux";
#else
    return "unknown";
#endif
}

static const char *host_arch(void) {
#if defined(__x86_64__) || defined(_M_X64)
    return "x86_64";
#elif defined(__aarch64__) || defined(__arm64__)
    return "arm64";
#else
    return "other";
#endif
}

static void emit_ok(
    const char *probe_id,
    const char *digest_hex,
    const char *instruction,
    const char *required_arch,
    size_t sample_words
) {
    printf(
        "{\n"
        "  \"arch\": \"%s\",\n"
        "  \"category\": \"hardware\",\n"
        "  \"kind\": \"probe\",\n"
        "  \"os\": \"%s\",\n"
        "  \"probe_id\": \"%s\",\n"
        "  \"reason\": null,\n"
        "  \"schema_version\": 1,\n"
        "  \"signal_digest\": \"%s\",\n"
        "  \"status\": \"ok\",\n"
        "  \"summary\": {\n"
        "    \"instruction\": \"%s\",\n"
        "    \"required_arch\": \"%s\",\n"
        "    \"sample_words\": %zu\n"
        "  }\n"
        "}\n",
        host_arch(),
        host_os(),
        probe_id,
        digest_hex,
        instruction,
        required_arch,
        sample_words
    );
}

static void emit_unsupported(
    const char *probe_id,
    const char *reason,
    const char *instruction,
    const char *required_arch
) {
    printf(
        "{\n"
        "  \"arch\": \"%s\",\n"
        "  \"category\": \"hardware\",\n"
        "  \"kind\": \"probe\",\n"
        "  \"os\": \"%s\",\n"
        "  \"probe_id\": \"%s\",\n"
        "  \"reason\": \"%s\",\n"
        "  \"schema_version\": 1,\n"
        "  \"signal_digest\": null,\n"
        "  \"status\": \"unsupported\",\n"
        "  \"summary\": {\n"
        "    \"instruction\": \"%s\",\n"
        "    \"required_arch\": \"%s\"\n"
        "  }\n"
        "}\n",
        host_arch(),
        host_os(),
        probe_id,
        reason,
        instruction,
        required_arch
    );
}

/* -------------------------------------------------------------------------
 * Hardware probes
 * ------------------------------------------------------------------------- */

static void run_hw_x86_rdtsc(void) {
#if defined(__x86_64__)
    uint64_t samples[2];
    for (int i = 0; i < 2; ++i) {
        uint32_t lo = 0, hi = 0;
        __asm__ volatile("rdtsc" : "=a"(lo), "=d"(hi));
        samples[i] = ((uint64_t)hi << 32) | (uint64_t)lo;
    }
    char digest[65];
    sha256_hash_u64_array("hw_x86_rdtsc:", samples, 2, digest);
    emit_ok("hw_x86_rdtsc", digest, "RDTSC", "x86_64", 2);
#else
    emit_unsupported(
        "hw_x86_rdtsc",
        "requires x86_64 architecture for RDTSC",
        "RDTSC",
        "x86_64"
    );
#endif
}

static void run_hw_x86_rdrand(void) {
#if defined(__x86_64__)
    uint32_t eax = 1, ebx = 0, ecx = 0, edx = 0;
    __asm__ volatile("cpuid" : "+a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx));
    if ((ecx & (1u << 30)) == 0) {
        emit_unsupported(
            "hw_x86_rdrand",
            "CPUID leaf 1 ECX bit 30 (RDRAND) is not set on this CPU",
            "RDRAND",
            "x86_64"
        );
        return;
    }

    uint64_t samples[4];
    for (int i = 0; i < 4; ++i) {
        uint64_t val = 0;
        unsigned char ok = 0;
        for (int attempt = 0; attempt < 16 && !ok; ++attempt) {
            __asm__ volatile("rdrand %0; setc %1" : "=r"(val), "=qm"(ok));
        }
        if (!ok) {
            emit_unsupported(
                "hw_x86_rdrand",
                "RDRAND instruction failed to produce entropy within retry budget",
                "RDRAND",
                "x86_64"
            );
            return;
        }
        samples[i] = val;
    }
    char digest[65];
    sha256_hash_u64_array("hw_x86_rdrand:", samples, 4, digest);
    emit_ok("hw_x86_rdrand", digest, "RDRAND", "x86_64", 4);
#else
    emit_unsupported(
        "hw_x86_rdrand",
        "requires x86_64 architecture for RDRAND",
        "RDRAND",
        "x86_64"
    );
#endif
}

static void run_hw_arm64_cntvct(void) {
#if defined(__aarch64__) || defined(__arm64__)
    uint64_t samples[2];
    for (int i = 0; i < 2; ++i) {
        uint64_t v = 0;
        __asm__ volatile("mrs %0, cntvct_el0" : "=r"(v));
        samples[i] = v;
    }
    char digest[65];
    sha256_hash_u64_array("hw_arm64_cntvct:", samples, 2, digest);
    emit_ok("hw_arm64_cntvct", digest, "CNTVCT_EL0", "arm64", 2);
#else
    emit_unsupported(
        "hw_arm64_cntvct",
        "requires arm64 architecture for CNTVCT_EL0",
        "CNTVCT_EL0",
        "arm64"
    );
#endif
}

#if defined(__aarch64__) || defined(__arm64__)
static int has_arm64_feat_rng(void) {
#if defined(__APPLE__)
    int val = 0;
    size_t len = sizeof(val);
    if (sysctlbyname("hw.optional.arm.FEAT_RNG", &val, &len, NULL, 0) == 0 && val == 1) {
        return 1;
    }
    return 0;
#elif defined(__linux__)
#if defined(AT_HWCAP2)
    unsigned long hwcap2 = getauxval(AT_HWCAP2);
    /* Linux aarch64 HWCAP2_RNG is bit 16 (1UL << 16). */
    return (hwcap2 & (1UL << 16)) != 0;
#else
    return 0;
#endif
#else
    return 0;
#endif
}
#endif

static void run_hw_arm64_rndr(void) {
#if defined(__aarch64__) || defined(__arm64__)
    if (!has_arm64_feat_rng()) {
        emit_unsupported(
            "hw_arm64_rndr",
            "CPU/OS does not advertise ARMv8.5 FEAT_RNG (RNDR)",
            "RNDR",
            "arm64"
        );
        return;
    }
    uint64_t samples[4];
    for (int i = 0; i < 4; ++i) {
        uint64_t val = 0;
        __asm__ volatile("mrs %0, s3_3_c2_c4_0" : "=r"(val));
        samples[i] = val;
    }
    char digest[65];
    sha256_hash_u64_array("hw_arm64_rndr:", samples, 4, digest);
    emit_ok("hw_arm64_rndr", digest, "RNDR", "arm64", 4);
#else
    emit_unsupported(
        "hw_arm64_rndr",
        "requires arm64 architecture for ARMv8.5 RNDR",
        "RNDR",
        "arm64"
    );
#endif
}

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: %s <hw_x86_rdtsc|hw_x86_rdrand|hw_arm64_cntvct|hw_arm64_rndr|selftest-sha256>\n", argv[0]);
        return 2;
    }
    if (strcmp(argv[1], "hw_x86_rdtsc") == 0) {
        run_hw_x86_rdtsc();
        return 0;
    }
    if (strcmp(argv[1], "hw_x86_rdrand") == 0) {
        run_hw_x86_rdrand();
        return 0;
    }
    if (strcmp(argv[1], "hw_arm64_cntvct") == 0) {
        run_hw_arm64_cntvct();
        return 0;
    }
    if (strcmp(argv[1], "hw_arm64_rndr") == 0) {
        run_hw_arm64_rndr();
        return 0;
    }
    if (strcmp(argv[1], "selftest-sha256") == 0) {
        sha256_ctx ctx;
        char hex[65];
        sha256_init(&ctx);
        sha256_update(&ctx, (const uint8_t *)"anneal-hw-sha256-selftest", 25);
        sha256_final_hex(&ctx, hex);
        printf("%s\n", hex);
        return 0;
    }
    fprintf(stderr, "unknown hardware probe: %s\n", argv[1]);
    return 2;
}
