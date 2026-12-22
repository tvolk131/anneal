/*
 * Independent C99 native reference implementation of the Anneal API Service
 * Contract & Route Compiler (api_contract_codegen v1).
 *
 * Implements the exact same formal specification, canonical framing, FIPS 180-4
 * SHA-256 digests, semantic checks, deterministic sorting, structural route
 * collision detection, error codes (-1..-10), and ES module output format as
 * `examples/wasm-generator/generators/api_contract_codegen.wasm`.
 *
 * Zero external dependencies beyond ISO C99 libc. Designed to run cleanly under
 * Anneal `standard`, `normalized`, and (on supported Linux x86_64) `hermit`
 * execution policies with minimal syscalls and no ambient clock/RNG queries.
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define INPUT_CAP 163840U
#define OUTPUT_CAP 524288U

#define MAX_SERVICES 128
#define MAX_SYMBOLS 768
#define MAX_VARIANTS 2048
#define MAX_FIELDS 3072
#define MAX_ROUTES 768
#define MAX_INPUT_FILES 256

#define ERR_BAD_MAGIC -1
#define ERR_BAD_FRAME -2
#define ERR_BAD_DIRECTIVE -3
#define ERR_BAD_TOKEN -4
#define ERR_OUT_OF_CONTEXT -5
#define ERR_CAPACITY -6
#define ERR_DUPLICATE -7
#define ERR_BAD_PATH -8
#define ERR_UNRESOLVED_TYPE -9
#define ERR_ROUTE_COLLISION -10

typedef struct {
  const uint8_t *ptr;
  size_t len;
} Slice;

typedef struct {
  Slice name;
  uint32_t version;
  Slice prefix;
  Slice source;
  Slice block;
  char digest[65];
} Service;

typedef struct {
  int kind; /* 1 = enum, 2 = type */
  int svc_idx;
  Slice name;
  char *qname;
  size_t qname_len;
  int child_start;
  int child_count;
} Symbol;

typedef struct {
  Slice name;
  Slice raw_type;
  int kind; /* 0 = primitive, 1 = enum, 2 = type */
  const char *resolved_qname;
  size_t resolved_qname_len;
  int required;
} Field;

typedef struct {
  Slice method;
  char *full_path;
  size_t full_len;
  char *norm_path;
  size_t norm_len;
  int svc_idx;
  Slice handler;
  Slice raw_req;
  Slice raw_resp;
  const char *req_qname;
  size_t req_qname_len;
  const char *resp_qname;
  size_t resp_qname_len;
  Slice auth;
  uint32_t rate_rpm;
} Route;

/* Global compiler state (bounded, deterministic, zero global-pointer ordering). */
static Service g_services[MAX_SERVICES];
static int g_svc_cnt = 0;

static Symbol g_symbols[MAX_SYMBOLS];
static int g_sym_cnt = 0;
static int g_enum_cnt = 0;
static int g_type_cnt = 0;

static Slice g_variants[MAX_VARIANTS];
static int g_var_cnt = 0;

static Field g_fields[MAX_FIELDS];
static int g_fld_cnt = 0;

static Route g_routes[MAX_ROUTES];
static int g_rte_cnt = 0;

static int g_sort_svc[MAX_SERVICES];
static int g_sort_sym[MAX_SYMBOLS];
static int g_sort_rte[MAX_ROUTES];
static int g_sort_rte_aux[MAX_ROUTES];
static int g_sort_child[512];

static uint32_t g_file_cnt = 0;
static char g_input_sha256[65];

static uint8_t g_output[OUTPUT_CAP];
static size_t g_out_pos = 0;
static int g_out_ovf = 0;

/* ------------------------------------------------------------------------- */
/* FIPS 180-4 SHA-256                                                        */
/* ------------------------------------------------------------------------- */

static const uint32_t SHA256_K[64] = {
    0x428a2f98U, 0x71374491U, 0xb5c0fbcfU, 0xe9b5dba5U, 0x3956c25bU, 0x59f111f1U,
    0x923f82a4U, 0xab1c5ed5U, 0xd807aa98U, 0x12835b01U, 0x243185beU, 0x550c7dc3U,
    0x72be5d74U, 0x80deb1feU, 0x9bdc06a7U, 0xc19bf174U, 0xe49b69c1U, 0xefbe4786U,
    0x0fc19dc6U, 0x240ca1ccU, 0x2de92c6fU, 0x4a7484aaU, 0x5cb0a9dcU, 0x76f988daU,
    0x983e5152U, 0xa831c66dU, 0xb00327c8U, 0xbf597fc7U, 0xc6e00bf3U, 0xd5a79147U,
    0x06ca6351U, 0x14292967U, 0x27b70a85U, 0x2e1b2138U, 0x4d2c6dfcU, 0x53380d13U,
    0x650a7354U, 0x766a0abbU, 0x81c2c92eU, 0x92722c85U, 0xa2bfe8a1U, 0xa81a664bU,
    0xc24b8b70U, 0xc76c51a3U, 0xd192e819U, 0xd6990624U, 0xf40e3585U, 0x106aa070U,
    0x19a4c116U, 0x1e376c08U, 0x2748774cU, 0x34b0bcb5U, 0x391c0cb3U, 0x4ed8aa4aU,
    0x5b9cca4fU, 0x682e6ff3U, 0x748f82eeU, 0x78a5636fU, 0x84c87814U, 0x8cc70208U,
    0x90befffaU, 0xa4506cebU, 0xbef9a3f7U, 0xc67178f2U};

static uint32_t rotr32(uint32_t x, uint32_t n) { return (x >> n) | (x << (32U - n)); }

static void sha256_compress(uint32_t h[8], const uint8_t blk[64]) {
  uint32_t w[64];
  for (int i = 0; i < 16; i++) {
    w[i] = ((uint32_t)blk[i * 4] << 24) | ((uint32_t)blk[i * 4 + 1] << 16) |
           ((uint32_t)blk[i * 4 + 2] << 8) | (uint32_t)blk[i * 4 + 3];
  }
  for (int i = 16; i < 64; i++) {
    uint32_t s0 = rotr32(w[i - 15], 7) ^ rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
    uint32_t s1 = rotr32(w[i - 2], 17) ^ rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
    w[i] = w[i - 16] + s0 + w[i - 7] + s1;
  }
  uint32_t a = h[0], b = h[1], c = h[2], d = h[3];
  uint32_t e = h[4], f = h[5], g = h[6], hh = h[7];
  for (int i = 0; i < 64; i++) {
    uint32_t S1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25);
    uint32_t ch = (e & f) ^ ((~e) & g);
    uint32_t t1 = hh + S1 + ch + SHA256_K[i] + w[i];
    uint32_t S0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22);
    uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
    uint32_t t2 = S0 + maj;
    hh = g;
    g = f;
    f = e;
    e = d + t1;
    d = c;
    c = b;
    b = a;
    a = t1 + t2;
  }
  h[0] += a;
  h[1] += b;
  h[2] += c;
  h[3] += d;
  h[4] += e;
  h[5] += f;
  h[6] += g;
  h[7] += hh;
}

static void sha256_hex(const uint8_t *data, size_t len, char out_hex[65]) {
  static const char HEX[] = "0123456789abcdef";
  uint32_t h[8] = {0x6a09e667U, 0xbb67ae85U, 0x3c6ef372U, 0xa54ff53aU,
                   0x510e527fU, 0x9b05688cU, 0x1f83d9abU, 0x5be0cd19U};
  size_t pos = 0;
  while (len - pos >= 64) {
    sha256_compress(h, data + pos);
    pos += 64;
  }
  uint8_t blk[64];
  memset(blk, 0, sizeof(blk));
  size_t rem = len - pos;
  if (rem > 0) memcpy(blk, data + pos, rem);
  blk[rem] = 0x80;
  if (rem >= 56) {
    sha256_compress(h, blk);
    memset(blk, 0, sizeof(blk));
  }
  uint64_t bit_len = (uint64_t)len * 8ULL;
  for (int i = 0; i < 8; i++) {
    blk[56 + i] = (uint8_t)((bit_len >> ((7 - i) * 8)) & 0xffU);
  }
  sha256_compress(h, blk);
  for (int i = 0; i < 8; i++) {
    for (int nib = 0; nib < 8; nib++) {
      out_hex[i * 8 + nib] = HEX[(h[i] >> ((7 - nib) * 4)) & 0x0fU];
    }
  }
  out_hex[64] = '\0';
}

/* ------------------------------------------------------------------------- */
/* Slice & output helpers                                                    */
/* ------------------------------------------------------------------------- */

static int cmp_bytes(const uint8_t *a, size_t la, const uint8_t *b, size_t lb) {
  size_t m = la < lb ? la : lb;
  for (size_t i = 0; i < m; i++) {
    if (a[i] != b[i]) return (int)a[i] - (int)b[i];
  }
  if (la < lb) return -1;
  if (la > lb) return 1;
  return 0;
}

static int eq_cstr(Slice s, const char *lit) {
  size_t n = strlen(lit);
  return s.len == n && memcmp(s.ptr, lit, n) == 0;
}

static int is_ident(Slice s) {
  if (s.len == 0 || s.len > 48) return 0;
  uint8_t c0 = s.ptr[0];
  if (!((c0 >= 'A' && c0 <= 'Z') || (c0 >= 'a' && c0 <= 'z') || c0 == '_')) return 0;
  for (size_t i = 1; i < s.len; i++) {
    uint8_t c = s.ptr[i];
    if (!((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_')) {
      return 0;
    }
  }
  return 1;
}

static int parse_u32_slice(Slice s, uint32_t *out) {
  if (s.len == 0 || s.len > 7) return 0;
  uint32_t acc = 0;
  for (size_t i = 0; i < s.len; i++) {
    uint8_t c = s.ptr[i];
    if (c < '0' || c > '9') return 0;
    acc = acc * 10U + (uint32_t)(c - '0');
  }
  if (acc < 1U || acc > 1000000U) return 0;
  *out = acc;
  return 1;
}

static int validate_prefix(Slice s) {
  if (s.len == 0 || s.len > 96 || s.ptr[0] != '/') return 0;
  if (s.len == 1) return 1;
  if (s.ptr[s.len - 1] == '/') return 0;
  int prev_slash = 1;
  for (size_t i = 1; i < s.len; i++) {
    uint8_t c = s.ptr[i];
    if (c == '/') {
      if (prev_slash) return 0;
      prev_slash = 1;
    } else {
      if (!((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') ||
            c == '_' || c == '-')) {
        return 0;
      }
      prev_slash = 0;
    }
  }
  return 1;
}

static void out_bytes(const void *p, size_t n) {
  if (g_out_pos + n > OUTPUT_CAP) {
    g_out_ovf = 1;
    return;
  }
  if (n > 0) memcpy(g_output + g_out_pos, p, n);
  g_out_pos += n;
}

static void out_str(const char *s) { out_bytes(s, strlen(s)); }

static void out_u32(uint32_t v) {
  char buf[16];
  int n = snprintf(buf, sizeof(buf), "%u", v);
  if (n > 0) out_bytes(buf, (size_t)n);
}

static uint32_t read_u32_le(const uint8_t *p) {
  return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static void write_u32_le(uint8_t *p, uint32_t v) {
  p[0] = (uint8_t)(v & 0xffU);
  p[1] = (uint8_t)((v >> 8) & 0xffU);
  p[2] = (uint8_t)((v >> 16) & 0xffU);
  p[3] = (uint8_t)((v >> 24) & 0xffU);
}

/* ------------------------------------------------------------------------- */
/* Route path validation & normalization                                     */
/* ------------------------------------------------------------------------- */

static int build_route_paths(Slice prefix, Slice sub, char **out_full, size_t *out_full_len,
                             char **out_norm, size_t *out_norm_len) {
  if (sub.len == 0 || sub.len > 128 || sub.ptr[0] != '/') return ERR_BAD_PATH;
  if (sub.len > 1 && sub.ptr[sub.len - 1] == '/') return ERR_BAD_PATH;

  char fbuf[512];
  char nbuf[512];
  size_t flen = 0, nlen = 0;
  Slice params[32];
  int pcnt = 0;

  if (prefix.len > 1) {
    memcpy(fbuf, prefix.ptr, prefix.len);
    memcpy(nbuf, prefix.ptr, prefix.len);
    flen = prefix.len;
    nlen = prefix.len;
  }

  if (sub.len == 1) {
    if (flen == 0) {
      fbuf[flen++] = '/';
      nbuf[nlen++] = '/';
    }
  } else {
    size_t i = 1;
    while (i < sub.len) {
      size_t seg_start = i;
      while (i < sub.len && sub.ptr[i] != '/') i++;
      size_t seg_len = i - seg_start;
      if (seg_len == 0) return ERR_BAD_PATH;
      if (flen + 1 + seg_len >= sizeof(fbuf) || nlen + 1 + seg_len >= sizeof(nbuf)) {
        return ERR_CAPACITY;
      }
      fbuf[flen++] = '/';
      nbuf[nlen++] = '/';
      if (sub.ptr[seg_start] == ':') {
        Slice pname = {sub.ptr + seg_start + 1, seg_len - 1};
        if (!is_ident(pname)) return ERR_BAD_PATH;
        for (int k = 0; k < pcnt; k++) {
          if (params[k].len == pname.len && memcmp(params[k].ptr, pname.ptr, pname.len) == 0) {
            return ERR_DUPLICATE;
          }
        }
        if (pcnt >= 32) return ERR_CAPACITY;
        params[pcnt++] = pname;
        memcpy(fbuf + flen, sub.ptr + seg_start, seg_len);
        flen += seg_len;
        nbuf[nlen++] = ':';
        nbuf[nlen++] = '*';
      } else {
        for (size_t k = 0; k < seg_len; k++) {
          uint8_t c = sub.ptr[seg_start + k];
          if (!((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') ||
                c == '_' || c == '-')) {
            return ERR_BAD_PATH;
          }
          fbuf[flen++] = (char)c;
          nbuf[nlen++] = (char)c;
        }
      }
      i++;
    }
  }

  char *fcopy = (char *)malloc(flen + 1);
  char *ncopy = (char *)malloc(nlen + 1);
  if (!fcopy || !ncopy) {
    free(fcopy);
    free(ncopy);
    return ERR_CAPACITY;
  }
  memcpy(fcopy, fbuf, flen);
  fcopy[flen] = '\0';
  memcpy(ncopy, nbuf, nlen);
  ncopy[nlen] = '\0';
  *out_full = fcopy;
  *out_full_len = flen;
  *out_norm = ncopy;
  *out_norm_len = nlen;
  return 0;
}

/* ------------------------------------------------------------------------- */
/* Deterministic qsort comparators                                           */
/* ------------------------------------------------------------------------- */

static int cmp_svc_idx(const void *pa, const void *pb) {
  int a = *(const int *)pa, b = *(const int *)pb;
  int r = cmp_bytes(g_services[a].name.ptr, g_services[a].name.len, g_services[b].name.ptr,
                    g_services[b].name.len);
  return r != 0 ? r : (a - b);
}

static int cmp_sym_idx(const void *pa, const void *pb) {
  int a = *(const int *)pa, b = *(const int *)pb;
  int r = cmp_bytes((const uint8_t *)g_symbols[a].qname, g_symbols[a].qname_len,
                    (const uint8_t *)g_symbols[b].qname, g_symbols[b].qname_len);
  return r != 0 ? r : (a - b);
}

static int cmp_var_idx(const void *pa, const void *pb) {
  int a = *(const int *)pa, b = *(const int *)pb;
  int r = cmp_bytes(g_variants[a].ptr, g_variants[a].len, g_variants[b].ptr, g_variants[b].len);
  return r != 0 ? r : (a - b);
}

static int cmp_fld_idx(const void *pa, const void *pb) {
  int a = *(const int *)pa, b = *(const int *)pb;
  int r = cmp_bytes(g_fields[a].name.ptr, g_fields[a].name.len, g_fields[b].name.ptr,
                    g_fields[b].name.len);
  return r != 0 ? r : (a - b);
}

static int cmp_rte_handler_idx(const void *pa, const void *pb) {
  int a = *(const int *)pa, b = *(const int *)pb;
  if (g_routes[a].svc_idx != g_routes[b].svc_idx) return g_routes[a].svc_idx - g_routes[b].svc_idx;
  int r = cmp_bytes(g_routes[a].handler.ptr, g_routes[a].handler.len, g_routes[b].handler.ptr,
                    g_routes[b].handler.len);
  return r != 0 ? r : (a - b);
}

static int cmp_rte_norm_idx(const void *pa, const void *pb) {
  int a = *(const int *)pa, b = *(const int *)pb;
  int r = cmp_bytes((const uint8_t *)g_routes[a].norm_path, g_routes[a].norm_len,
                    (const uint8_t *)g_routes[b].norm_path, g_routes[b].norm_len);
  if (r != 0) return r;
  r = cmp_bytes(g_routes[a].method.ptr, g_routes[a].method.len, g_routes[b].method.ptr,
                g_routes[b].method.len);
  return r != 0 ? r : (a - b);
}

static int cmp_rte_full_idx(const void *pa, const void *pb) {
  int a = *(const int *)pa, b = *(const int *)pb;
  int r = cmp_bytes((const uint8_t *)g_routes[a].full_path, g_routes[a].full_len,
                    (const uint8_t *)g_routes[b].full_path, g_routes[b].full_len);
  if (r != 0) return r;
  r = cmp_bytes(g_routes[a].method.ptr, g_routes[a].method.len, g_routes[b].method.ptr,
                g_routes[b].method.len);
  return r != 0 ? r : (a - b);
}

static int find_symbol(const uint8_t *qptr, size_t qlen) {
  int lo = 0, hi = g_sym_cnt;
  while (lo < hi) {
    int mid = lo + ((hi - lo) >> 1);
    int idx = g_sort_sym[mid];
    int c = cmp_bytes((const uint8_t *)g_symbols[idx].qname, g_symbols[idx].qname_len, qptr, qlen);
    if (c == 0) return idx;
    if (c < 0) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  return -1;
}

static int resolve_type_ref(int svc_idx, Slice raw, int allow_prim, int *out_kind,
                            const char **out_qname, size_t *out_qlen) {
  if (allow_prim) {
    static const char *PRIMS[] = {"u32", "u64", "i32", "i64", "bool", "string", "bytes"};
    for (size_t i = 0; i < sizeof(PRIMS) / sizeof(PRIMS[0]); i++) {
      if (eq_cstr(raw, PRIMS[i])) {
        *out_kind = 0;
        *out_qname = (const char *)raw.ptr;
        *out_qlen = raw.len;
        return 0;
      }
    }
  }

  int has_dot = 0;
  for (size_t i = 0; i < raw.len; i++) {
    if (raw.ptr[i] == '.') {
      has_dot = 1;
      break;
    }
  }

  int sym_idx = -1;
  if (has_dot) {
    sym_idx = find_symbol(raw.ptr, raw.len);
  } else {
    Slice sname = g_services[svc_idx].name;
    if (sname.len + 1 + raw.len > 250) return ERR_UNRESOLVED_TYPE;
    uint8_t qbuf[256];
    memcpy(qbuf, sname.ptr, sname.len);
    qbuf[sname.len] = '.';
    memcpy(qbuf + sname.len + 1, raw.ptr, raw.len);
    sym_idx = find_symbol(qbuf, sname.len + 1 + raw.len);
  }

  if (sym_idx < 0) return ERR_UNRESOLVED_TYPE;
  *out_kind = g_symbols[sym_idx].kind;
  *out_qname = g_symbols[sym_idx].qname;
  *out_qlen = g_symbols[sym_idx].qname_len;
  return 0;
}

/* ------------------------------------------------------------------------- */
/* Line tokenizer & file parser                                              */
/* ------------------------------------------------------------------------- */

static int tokenize_line(const uint8_t *line, size_t len, Slice toks[24]) {
  size_t pos = 0;
  int cnt = 0;
  while (1) {
    while (pos < len && (line[pos] == ' ' || line[pos] == '\t')) pos++;
    if (pos >= len) break;
    if (cnt == 0 && line[pos] == '#') break;
    if (cnt >= 24) return -1;
    size_t start = pos;
    while (pos < len && line[pos] != ' ' && line[pos] != '\t') pos++;
    toks[cnt].ptr = line + start;
    toks[cnt].len = pos - start;
    cnt++;
  }
  return cnt;
}

static char *make_qname(Slice svc, Slice name, size_t *out_len) {
  size_t n = svc.len + 1 + name.len;
  char *buf = (char *)malloc(n + 1);
  if (!buf) return NULL;
  memcpy(buf, svc.ptr, svc.len);
  buf[svc.len] = '.';
  memcpy(buf + svc.len + 1, name.ptr, name.len);
  buf[n] = '\0';
  *out_len = n;
  return buf;
}

static int parse_file(Slice src_path, Slice content) {
  int cur_svc = -1;
  int cur_type = -1;
  size_t pos = 0;
  Slice toks[24];

  while (pos < content.len) {
    size_t line_start = pos;
    while (pos < content.len && content.ptr[pos] != '\n') pos++;
    size_t line_len = pos - line_start;
    if (pos < content.len) pos++;
    if (line_len > 0 && content.ptr[line_start + line_len - 1] == '\r') line_len--;

    int tcnt = tokenize_line(content.ptr + line_start, line_len, toks);
    if (tcnt < 0) return ERR_BAD_DIRECTIVE;
    if (tcnt == 0) continue;

    if (eq_cstr(toks[0], "service")) {
      if (tcnt != 4) return ERR_BAD_DIRECTIVE;
      uint32_t ver = 0;
      if (!is_ident(toks[1]) || !parse_u32_slice(toks[2], &ver)) return ERR_BAD_TOKEN;
      if (!validate_prefix(toks[3])) return ERR_BAD_PATH;
      if (g_svc_cnt >= MAX_SERVICES) return ERR_CAPACITY;
      if (cur_svc >= 0) {
        g_services[cur_svc].block.len =
            (size_t)((content.ptr + line_start) - g_services[cur_svc].block.ptr);
      }
      cur_svc = g_svc_cnt++;
      cur_type = -1;
      g_services[cur_svc].name = toks[1];
      g_services[cur_svc].version = ver;
      g_services[cur_svc].prefix = toks[3];
      g_services[cur_svc].source = src_path;
      g_services[cur_svc].block.ptr = content.ptr + line_start;
      g_services[cur_svc].block.len = 0;
    } else if (eq_cstr(toks[0], "enum")) {
      if (cur_svc < 0) return ERR_OUT_OF_CONTEXT;
      if (tcnt < 3 || tcnt > 18) return ERR_BAD_DIRECTIVE;
      if (!is_ident(toks[1])) return ERR_BAD_TOKEN;
      if (g_sym_cnt >= MAX_SYMBOLS || g_var_cnt + (tcnt - 2) > MAX_VARIANTS) return ERR_CAPACITY;
      cur_type = -1;
      size_t qlen = 0;
      char *qname = make_qname(g_services[cur_svc].name, toks[1], &qlen);
      if (!qname) return ERR_CAPACITY;
      Symbol *sym = &g_symbols[g_sym_cnt++];
      sym->kind = 1;
      sym->svc_idx = cur_svc;
      sym->name = toks[1];
      sym->qname = qname;
      sym->qname_len = qlen;
      sym->child_start = g_var_cnt;
      sym->child_count = tcnt - 2;
      g_enum_cnt++;
      for (int k = 2; k < tcnt; k++) {
        if (!is_ident(toks[k])) return ERR_BAD_TOKEN;
        g_variants[g_var_cnt++] = toks[k];
      }
    } else if (eq_cstr(toks[0], "type")) {
      if (cur_svc < 0) return ERR_OUT_OF_CONTEXT;
      if (tcnt != 2) return ERR_BAD_DIRECTIVE;
      if (!is_ident(toks[1])) return ERR_BAD_TOKEN;
      if (g_sym_cnt >= MAX_SYMBOLS) return ERR_CAPACITY;
      size_t qlen = 0;
      char *qname = make_qname(g_services[cur_svc].name, toks[1], &qlen);
      if (!qname) return ERR_CAPACITY;
      cur_type = g_sym_cnt++;
      Symbol *sym = &g_symbols[cur_type];
      sym->kind = 2;
      sym->svc_idx = cur_svc;
      sym->name = toks[1];
      sym->qname = qname;
      sym->qname_len = qlen;
      sym->child_start = g_fld_cnt;
      sym->child_count = 0;
      g_type_cnt++;
    } else if (eq_cstr(toks[0], "field")) {
      if (cur_type < 0) return ERR_OUT_OF_CONTEXT;
      if (tcnt != 4) return ERR_BAD_DIRECTIVE;
      if (!is_ident(toks[1])) return ERR_BAD_TOKEN;
      int req = -1;
      if (eq_cstr(toks[3], "required")) {
        req = 1;
      } else if (eq_cstr(toks[3], "optional")) {
        req = 0;
      } else {
        return ERR_BAD_TOKEN;
      }
      if (g_fld_cnt >= MAX_FIELDS) return ERR_CAPACITY;
      Field *f = &g_fields[g_fld_cnt++];
      f->name = toks[1];
      f->raw_type = toks[2];
      f->kind = 0;
      f->resolved_qname = NULL;
      f->resolved_qname_len = 0;
      f->required = req;
      g_symbols[cur_type].child_count++;
    } else if (eq_cstr(toks[0], "route")) {
      if (cur_svc < 0) return ERR_OUT_OF_CONTEXT;
      if (tcnt != 8) return ERR_BAD_DIRECTIVE;
      cur_type = -1;
      if (g_rte_cnt >= MAX_ROUTES) return ERR_CAPACITY;
      if (!(eq_cstr(toks[1], "GET") || eq_cstr(toks[1], "POST") || eq_cstr(toks[1], "PUT") ||
            eq_cstr(toks[1], "PATCH") || eq_cstr(toks[1], "DELETE"))) {
        return ERR_BAD_TOKEN;
      }
      if (!is_ident(toks[3])) return ERR_BAD_TOKEN;
      if (!(eq_cstr(toks[6], "none") || eq_cstr(toks[6], "bearer") || eq_cstr(toks[6], "admin"))) {
        return ERR_BAD_TOKEN;
      }
      uint32_t rate = 0;
      if (!parse_u32_slice(toks[7], &rate)) return ERR_BAD_TOKEN;
      char *fpath = NULL, *npath = NULL;
      size_t flen = 0, nlen = 0;
      int prc = build_route_paths(g_services[cur_svc].prefix, toks[2], &fpath, &flen, &npath, &nlen);
      if (prc < 0) return prc;
      Route *r = &g_routes[g_rte_cnt++];
      r->method = toks[1];
      r->full_path = fpath;
      r->full_len = flen;
      r->norm_path = npath;
      r->norm_len = nlen;
      r->svc_idx = cur_svc;
      r->handler = toks[3];
      r->raw_req = toks[4];
      r->raw_resp = toks[5];
      r->req_qname = NULL;
      r->req_qname_len = 0;
      r->resp_qname = NULL;
      r->resp_qname_len = 0;
      r->auth = toks[6];
      r->rate_rpm = rate;
    } else {
      return ERR_BAD_DIRECTIVE;
    }
  }

  if (cur_svc >= 0) {
    g_services[cur_svc].block.len =
        (size_t)((content.ptr + content.len) - g_services[cur_svc].block.ptr);
  }
  return 0;
}

/* ------------------------------------------------------------------------- */
/* Output emission (must match api_contract_codegen.wasm byte-for-byte)      */
/* ------------------------------------------------------------------------- */

static const char RUNTIME_FOOTER_JS[] =
    "\nexport function matchRoute(method, pathname) {\n"
    "  const pathSegs = pathname === \"/\" ? [] : pathname.slice(1).split(\"/\");\n"
    "  for (const route of ROUTES) {\n"
    "    if (route.method !== method) continue;\n"
    "    const routeSegs = route.path === \"/\" ? [] : route.path.slice(1).split(\"/\");\n"
    "    if (routeSegs.length !== pathSegs.length) continue;\n"
    "    const params = Object.create(null);\n"
    "    let ok = true;\n"
    "    for (let i = 0; i < routeSegs.length; i++) {\n"
    "      if (routeSegs[i].startsWith(\":\")) {\n"
    "        if (pathSegs[i].length === 0) {\n"
    "          ok = false;\n"
    "          break;\n"
    "        }\n"
    "        params[routeSegs[i].slice(1)] = pathSegs[i];\n"
    "      } else if (routeSegs[i] !== pathSegs[i]) {\n"
    "        ok = false;\n"
    "        break;\n"
    "      }\n"
    "    }\n"
    "    if (ok) return { route, params };\n"
    "  }\n"
    "  return null;\n"
    "}\n"
    "\n"
    "export function validateValue(typeName, value) {\n"
    "  if (ENUMS[typeName]) {\n"
    "    return typeof value === \"string\" && ENUMS[typeName].includes(value);\n"
    "  }\n"
    "  const spec = TYPES[typeName];\n"
    "  if (!spec || typeof value !== \"object\" || value === null || Array.isArray(value)) {\n"
    "    return false;\n"
    "  }\n"
    "  for (const [fname, fspec] of Object.entries(spec.fields)) {\n"
    "    if (!(fname in value) || value[fname] === undefined) {\n"
    "      if (fspec.required) return false;\n"
    "      continue;\n"
    "    }\n"
    "    const v = value[fname];\n"
    "    if (fspec.kind === \"primitive\") {\n"
    "      if (fspec.type === \"string\" || fspec.type === \"bytes\") {\n"
    "        if (typeof v !== \"string\") return false;\n"
    "      } else if (fspec.type === \"bool\") {\n"
    "        if (typeof v !== \"boolean\") return false;\n"
    "      } else if (fspec.type === \"u32\" || fspec.type === \"u64\") {\n"
    "        if (!Number.isInteger(v) || v < 0) return false;\n"
    "      } else if (fspec.type === \"i32\" || fspec.type === \"i64\") {\n"
    "        if (!Number.isInteger(v)) return false;\n"
    "      } else {\n"
    "        return false;\n"
    "      }\n"
    "    } else if (!validateValue(fspec.type, v)) {\n"
    "      return false;\n"
    "    }\n"
    "  }\n"
    "  return true;\n"
    "}\n";

static void emit_output(void) {
  out_str("// Generated by Anneal restricted API contract compiler (api_contract_codegen v1)\n"
          "// Deterministically compiled from canonical input frame bytes.\n"
          "export const CONTRACT_ABI_VERSION = 1;\n"
          "export const INPUT_SHA256 = \"");
  out_bytes(g_input_sha256, 64);
  out_str("\";\nexport const STATS = Object.freeze({\n  files: ");
  out_u32(g_file_cnt);
  out_str(",\n  services: ");
  out_u32((uint32_t)g_svc_cnt);
  out_str(",\n  enums: ");
  out_u32((uint32_t)g_enum_cnt);
  out_str(",\n  types: ");
  out_u32((uint32_t)g_type_cnt);
  out_str(",\n  fields: ");
  out_u32((uint32_t)g_fld_cnt);
  out_str(",\n  routes: ");
  out_u32((uint32_t)g_rte_cnt);
  out_str(",\n});\n\nexport const SERVICES = Object.freeze({\n");

  for (int i = 0; i < g_svc_cnt; i++) {
    const Service *s = &g_services[g_sort_svc[i]];
    out_str("  \"");
    out_bytes(s->name.ptr, s->name.len);
    out_str("\": Object.freeze({ version: ");
    out_u32(s->version);
    out_str(", prefix: \"");
    out_bytes(s->prefix.ptr, s->prefix.len);
    out_str("\", source: \"");
    out_bytes(s->source.ptr, s->source.len);
    out_str("\", digest: \"");
    out_bytes(s->digest, 64);
    out_str("\" }),\n");
  }

  out_str("});\n\nexport const ENUMS = Object.freeze({\n");
  for (int i = 0; i < g_sym_cnt; i++) {
    const Symbol *sym = &g_symbols[g_sort_sym[i]];
    if (sym->kind != 1) continue;
    out_str("  \"");
    out_bytes(sym->qname, sym->qname_len);
    out_str("\": Object.freeze([");
    for (int j = 0; j < sym->child_count; j++) g_sort_child[j] = sym->child_start + j;
    qsort(g_sort_child, (size_t)sym->child_count, sizeof(int), cmp_var_idx);
    for (int j = 0; j < sym->child_count; j++) {
      if (j > 0) out_str(", ");
      const Slice *v = &g_variants[g_sort_child[j]];
      out_str("\"");
      out_bytes(v->ptr, v->len);
      out_str("\"");
    }
    out_str("]),\n");
  }

  out_str("});\n\nexport const TYPES = Object.freeze({\n");
  for (int i = 0; i < g_sym_cnt; i++) {
    const Symbol *sym = &g_symbols[g_sort_sym[i]];
    if (sym->kind != 2) continue;
    const Service *svc = &g_services[sym->svc_idx];
    out_str("  \"");
    out_bytes(sym->qname, sym->qname_len);
    out_str("\": Object.freeze({\n    service: \"");
    out_bytes(svc->name.ptr, svc->name.len);
    out_str("\",\n    name: \"");
    out_bytes(sym->name.ptr, sym->name.len);
    out_str("\",\n    fields: Object.freeze({\n");
    for (int j = 0; j < sym->child_count; j++) g_sort_child[j] = sym->child_start + j;
    qsort(g_sort_child, (size_t)sym->child_count, sizeof(int), cmp_fld_idx);
    for (int j = 0; j < sym->child_count; j++) {
      const Field *f = &g_fields[g_sort_child[j]];
      out_str("      \"");
      out_bytes(f->name.ptr, f->name.len);
      out_str("\": Object.freeze({ type: \"");
      out_bytes(f->resolved_qname, f->resolved_qname_len);
      out_str("\", kind: \"");
      out_str(f->kind == 0 ? "primitive" : (f->kind == 1 ? "enum" : "type"));
      out_str("\", required: ");
      out_str(f->required ? "true }),\n" : "false }),\n");
    }
    out_str("    }),\n  }),\n");
  }

  out_str("});\n\nexport const ROUTES = Object.freeze([\n");
  for (int i = 0; i < g_rte_cnt; i++) {
    const Route *r = &g_routes[g_sort_rte[i]];
    const Service *svc = &g_services[r->svc_idx];
    out_str("  Object.freeze({\n    method: \"");
    out_bytes(r->method.ptr, r->method.len);
    out_str("\",\n    path: \"");
    out_bytes(r->full_path, r->full_len);
    out_str("\",\n    pattern: \"");
    out_bytes(r->norm_path, r->norm_len);
    out_str("\",\n    params: Object.freeze([");
    int pcnt = 0;
    size_t k = 1;
    while (k < r->full_len) {
      size_t seg_start = k;
      while (k < r->full_len && r->full_path[k] != '/') k++;
      size_t seg_len = k - seg_start;
      if (seg_len > 1 && r->full_path[seg_start] == ':') {
        if (pcnt > 0) out_str(", ");
        out_str("\"");
        out_bytes(r->full_path + seg_start + 1, seg_len - 1);
        out_str("\"");
        pcnt++;
      }
      k++;
    }
    out_str("]),\n    service: \"");
    out_bytes(svc->name.ptr, svc->name.len);
    out_str("\",\n    handler: \"");
    out_bytes(r->handler.ptr, r->handler.len);
    out_str("\",\n    request: ");
    if (r->req_qname_len == 0) {
      out_str("null");
    } else {
      out_str("\"");
      out_bytes(r->req_qname, r->req_qname_len);
      out_str("\"");
    }
    out_str(",\n    response: ");
    if (r->resp_qname_len == 0) {
      out_str("null");
    } else {
      out_str("\"");
      out_bytes(r->resp_qname, r->resp_qname_len);
      out_str("\"");
    }
    out_str(",\n    auth: \"");
    out_bytes(r->auth.ptr, r->auth.len);
    out_str("\",\n    rateRpm: ");
    out_u32(r->rate_rpm);
    out_str(",\n  }),\n");
  }
  out_str("]);\n");
  out_str(RUNTIME_FOOTER_JS);
}

/* ------------------------------------------------------------------------- */
/* Core compilation entry point (matches anneal_generate(input_len))         */
/* ------------------------------------------------------------------------- */

static int compile_frame(const uint8_t *frame, size_t in_len) {
  static const uint8_t MAGIC[16] = {'A', 'N', 'N', 'E', 'A', 'L', '_', 'W',
                                    'A', 'S', 'M', '_', 'I', 'N', 0x00, 0x01};
  if (in_len < 20 || memcmp(frame, MAGIC, 16) != 0) return ERR_BAD_MAGIC;

  sha256_hex(frame, in_len, g_input_sha256);

  g_file_cnt = read_u32_le(frame + 16);
  size_t pos = 20;
  for (uint32_t i = 0; i < g_file_cnt; i++) {
    if (pos + 4 > in_len) return ERR_BAD_FRAME;
    uint32_t plen = read_u32_le(frame + pos);
    pos += 4;
    if (pos + plen + 4 > in_len) return ERR_BAD_FRAME;
    Slice spath = {frame + pos, plen};
    pos += plen;
    uint32_t clen = read_u32_le(frame + pos);
    pos += 4;
    if (pos + clen > in_len) return ERR_BAD_FRAME;
    Slice scontent = {frame + pos, clen};
    pos += clen;
    int rc = parse_file(spath, scontent);
    if (rc < 0) return rc;
  }
  if (pos != in_len) return ERR_BAD_FRAME;

  /* 4. Per-service digests + sort services + duplicate service check */
  for (int i = 0; i < g_svc_cnt; i++) {
    g_sort_svc[i] = i;
    sha256_hex(g_services[i].block.ptr, g_services[i].block.len, g_services[i].digest);
  }
  qsort(g_sort_svc, (size_t)g_svc_cnt, sizeof(int), cmp_svc_idx);
  for (int i = 1; i < g_svc_cnt; i++) {
    const Service *a = &g_services[g_sort_svc[i - 1]];
    const Service *b = &g_services[g_sort_svc[i]];
    if (cmp_bytes(a->name.ptr, a->name.len, b->name.ptr, b->name.len) == 0) return ERR_DUPLICATE;
  }

  /* 5. Sort symbols + duplicate symbol check */
  for (int i = 0; i < g_sym_cnt; i++) g_sort_sym[i] = i;
  qsort(g_sort_sym, (size_t)g_sym_cnt, sizeof(int), cmp_sym_idx);
  for (int i = 1; i < g_sym_cnt; i++) {
    const Symbol *a = &g_symbols[g_sort_sym[i - 1]];
    const Symbol *b = &g_symbols[g_sort_sym[i]];
    if (cmp_bytes((const uint8_t *)a->qname, a->qname_len, (const uint8_t *)b->qname,
                  b->qname_len) == 0) {
      return ERR_DUPLICATE;
    }
  }

  /* 6. Duplicate variants/fields + resolve field types */
  for (int i = 0; i < g_sym_cnt; i++) {
    const Symbol *sym = &g_symbols[i];
    if (sym->child_count > 512) return ERR_CAPACITY;
    for (int j = 0; j < sym->child_count; j++) g_sort_child[j] = sym->child_start + j;
    if (sym->kind == 1) {
      qsort(g_sort_child, (size_t)sym->child_count, sizeof(int), cmp_var_idx);
      for (int j = 1; j < sym->child_count; j++) {
        Slice a = g_variants[g_sort_child[j - 1]];
        Slice b = g_variants[g_sort_child[j]];
        if (cmp_bytes(a.ptr, a.len, b.ptr, b.len) == 0) return ERR_DUPLICATE;
      }
    } else {
      qsort(g_sort_child, (size_t)sym->child_count, sizeof(int), cmp_fld_idx);
      for (int j = 1; j < sym->child_count; j++) {
        Slice a = g_fields[g_sort_child[j - 1]].name;
        Slice b = g_fields[g_sort_child[j]].name;
        if (cmp_bytes(a.ptr, a.len, b.ptr, b.len) == 0) return ERR_DUPLICATE;
      }
      for (int j = 0; j < sym->child_count; j++) {
        Field *f = &g_fields[sym->child_start + j];
        int rc = resolve_type_ref(sym->svc_idx, f->raw_type, 1, &f->kind, &f->resolved_qname,
                                  &f->resolved_qname_len);
        if (rc < 0) return rc;
      }
    }
  }

  /* 7. Resolve route types, check duplicate handlers & structural route collisions, sort routes */
  for (int i = 0; i < g_rte_cnt; i++) {
    g_sort_rte[i] = i;
    g_sort_rte_aux[i] = i;
    Route *r = &g_routes[i];
    if (!eq_cstr(r->raw_req, "none")) {
      int k = 0;
      int rc = resolve_type_ref(r->svc_idx, r->raw_req, 0, &k, &r->req_qname, &r->req_qname_len);
      if (rc < 0) return rc;
    }
    if (!eq_cstr(r->raw_resp, "none")) {
      int k = 0;
      int rc = resolve_type_ref(r->svc_idx, r->raw_resp, 0, &k, &r->resp_qname, &r->resp_qname_len);
      if (rc < 0) return rc;
    }
  }

  qsort(g_sort_rte_aux, (size_t)g_rte_cnt, sizeof(int), cmp_rte_handler_idx);
  for (int i = 1; i < g_rte_cnt; i++) {
    const Route *a = &g_routes[g_sort_rte_aux[i - 1]];
    const Route *b = &g_routes[g_sort_rte_aux[i]];
    if (a->svc_idx == b->svc_idx &&
        cmp_bytes(a->handler.ptr, a->handler.len, b->handler.ptr, b->handler.len) == 0) {
      return ERR_DUPLICATE;
    }
  }

  qsort(g_sort_rte_aux, (size_t)g_rte_cnt, sizeof(int), cmp_rte_norm_idx);
  for (int i = 1; i < g_rte_cnt; i++) {
    const Route *a = &g_routes[g_sort_rte_aux[i - 1]];
    const Route *b = &g_routes[g_sort_rte_aux[i]];
    if (cmp_bytes((const uint8_t *)a->norm_path, a->norm_len, (const uint8_t *)b->norm_path,
                  b->norm_len) == 0 &&
        cmp_bytes(a->method.ptr, a->method.len, b->method.ptr, b->method.len) == 0) {
      return ERR_ROUTE_COLLISION;
    }
  }

  qsort(g_sort_rte, (size_t)g_rte_cnt, sizeof(int), cmp_rte_full_idx);

  /* 8. Emit deterministic JS output */
  emit_output();
  if (g_out_ovf) return ERR_CAPACITY;
  return (int)g_out_pos;
}

/* ------------------------------------------------------------------------- */
/* Canonical input file framing + CLI driver                                 */
/* ------------------------------------------------------------------------- */

typedef struct {
  char *logical_path;
  uint8_t *bytes;
  size_t len;
} InputEntry;

static int cmp_input_entry(const void *pa, const void *pb) {
  const InputEntry *a = (const InputEntry *)pa;
  const InputEntry *b = (const InputEntry *)pb;
  return cmp_bytes((const uint8_t *)a->logical_path, strlen(a->logical_path),
                   (const uint8_t *)b->logical_path, strlen(b->logical_path));
}

static uint8_t *read_entire_file(const char *path, size_t *out_len) {
  FILE *fp = fopen(path, "rb");
  if (!fp) return NULL;
  if (fseek(fp, 0, SEEK_END) != 0) {
    fclose(fp);
    return NULL;
  }
  long sz = ftell(fp);
  if (sz < 0 || (size_t)sz > INPUT_CAP) {
    fclose(fp);
    return NULL;
  }
  rewind(fp);
  uint8_t *buf = (uint8_t *)malloc((size_t)sz + 1);
  if (!buf) {
    fclose(fp);
    return NULL;
  }
  if (sz > 0 && fread(buf, 1, (size_t)sz, fp) != (size_t)sz) {
    free(buf);
    fclose(fp);
    return NULL;
  }
  fclose(fp);
  *out_len = (size_t)sz;
  return buf;
}

static int validate_logical_path(const char *p) {
  size_t n = strlen(p);
  if (n == 0 || p[0] == '/') return 0;
  for (size_t i = 0; i < n; i++) {
    unsigned char c = (unsigned char)p[i];
    if (c < 0x20 || c == 0x7f) return 0;
  }
  size_t i = 0;
  while (i < n) {
    size_t start = i;
    while (i < n && p[i] != '/') i++;
    size_t seg = i - start;
    if (seg == 0) return 0;
    if ((seg == 1 && p[start] == '.') || (seg == 2 && p[start] == '.' && p[start + 1] == '.')) {
      return 0;
    }
    if (i < n) {
      i++;
      if (i == n) return 0; /* trailing slash */
    }
  }
  return 1;
}

int main(int argc, char **argv) {
  const char *raw_input_path = NULL;
  const char *out_path = NULL;
  const char *receipt_path = NULL;
  const char *input_specs[MAX_INPUT_FILES];
  int input_cnt = 0;

  for (int i = 1; i < argc; i++) {
    if (strcmp(argv[i], "--input") == 0 && i + 1 < argc) {
      if (input_cnt >= MAX_INPUT_FILES) {
        fprintf(stderr, "[CLI_ERROR] too many --input files\n");
        return 2;
      }
      input_specs[input_cnt++] = argv[++i];
    } else if (strcmp(argv[i], "--raw-input") == 0 && i + 1 < argc) {
      raw_input_path = argv[++i];
    } else if (strcmp(argv[i], "--out") == 0 && i + 1 < argc) {
      out_path = argv[++i];
    } else if (strcmp(argv[i], "--receipt") == 0 && i + 1 < argc) {
      receipt_path = argv[++i];
    } else {
      fprintf(stderr,
              "Usage: api_contract_codegen --out <file> [--input <path>...] [--raw-input <bin>] "
              "[--receipt <json>]\n");
      return 2;
    }
  }

  if (!out_path || (raw_input_path && input_cnt > 0)) {
    fprintf(stderr, "[CLI_ERROR] specify --out and either --input or --raw-input\n");
    return 2;
  }

  uint8_t *frame = NULL;
  size_t frame_len = 0;

  if (raw_input_path) {
    frame = read_entire_file(raw_input_path, &frame_len);
    if (!frame) {
      fprintf(stderr, "[CLI_ERROR] failed to read --raw-input %s\n", raw_input_path);
      return 2;
    }
  } else {
    InputEntry entries[MAX_INPUT_FILES];
    size_t total = 16 + 4;
    for (int i = 0; i < input_cnt; i++) {
      const char *spec = input_specs[i];
      const char *eq = strchr(spec, '=');
      const char *disk_path = spec;
      size_t lplen = strlen(spec);
      if (eq && eq > spec) {
        lplen = (size_t)(eq - spec);
        disk_path = eq + 1;
      }
      char *lp = (char *)malloc(lplen + 1);
      if (!lp) return 2;
      for (size_t k = 0; k < lplen; k++) lp[k] = spec[k] == '\\' ? '/' : spec[k];
      lp[lplen] = '\0';
      if (!validate_logical_path(lp)) {
        fprintf(stderr, "[INVALID_INPUT_PATH] invalid logical path: %s\n", lp);
        return 2;
      }
      size_t blen = 0;
      uint8_t *bytes = read_entire_file(disk_path, &blen);
      if (!bytes) {
        fprintf(stderr, "[CLI_ERROR] failed to read input %s\n", disk_path);
        return 2;
      }
      entries[i].logical_path = lp;
      entries[i].bytes = bytes;
      entries[i].len = blen;
      total += 4 + lplen + 4 + blen;
      if (total > INPUT_CAP) {
        fprintf(stderr, "[INPUT_LIMIT_EXCEEDED] input frame exceeds %u bytes\n", INPUT_CAP);
        return 2;
      }
    }
    qsort(entries, (size_t)input_cnt, sizeof(InputEntry), cmp_input_entry);
    for (int i = 1; i < input_cnt; i++) {
      if (strcmp(entries[i - 1].logical_path, entries[i].logical_path) == 0) {
        fprintf(stderr, "[DUPLICATE_INPUT_PATH] duplicate path %s\n", entries[i].logical_path);
        return 2;
      }
    }
    frame = (uint8_t *)malloc(total);
    if (!frame) return 2;
    static const uint8_t MAGIC[16] = {'A', 'N', 'N', 'E', 'A', 'L', '_', 'W',
                                      'A', 'S', 'M', '_', 'I', 'N', 0x00, 0x01};
    memcpy(frame, MAGIC, 16);
    write_u32_le(frame + 16, (uint32_t)input_cnt);
    size_t pos = 20;
    for (int i = 0; i < input_cnt; i++) {
      uint32_t lplen = (uint32_t)strlen(entries[i].logical_path);
      write_u32_le(frame + pos, lplen);
      pos += 4;
      memcpy(frame + pos, entries[i].logical_path, lplen);
      pos += lplen;
      write_u32_le(frame + pos, (uint32_t)entries[i].len);
      pos += 4;
      if (entries[i].len > 0) memcpy(frame + pos, entries[i].bytes, entries[i].len);
      pos += entries[i].len;
      free(entries[i].logical_path);
      free(entries[i].bytes);
    }
    frame_len = pos;
  }

  int rc = compile_frame(frame, frame_len);
  free(frame);

  if (rc < 0) {
    fprintf(stderr, "[GUEST_ERROR] native reference returned error code %d\n", rc);
    return 100 + (-rc);
  }

  FILE *out_fp = fopen(out_path, "wb");
  if (!out_fp) {
    fprintf(stderr, "[CLI_ERROR] failed to open output %s\n", out_path);
    return 2;
  }
  if ((size_t)rc > 0 && fwrite(g_output, 1, (size_t)rc, out_fp) != (size_t)rc) {
    fclose(out_fp);
    fprintf(stderr, "[CLI_ERROR] failed writing output %s\n", out_path);
    return 2;
  }
  fclose(out_fp);

  if (receipt_path) {
    char out_sha[65];
    sha256_hex(g_output, (size_t)rc, out_sha);
    FILE *rfp = fopen(receipt_path, "wb");
    if (!rfp) {
      fprintf(stderr, "[CLI_ERROR] failed to open receipt %s\n", receipt_path);
      return 2;
    }
    fprintf(rfp,
            "{\n"
            "  \"schema\": \"anneal.native_reference.receipt.v1\",\n"
            "  \"implementation\": \"c99_native_reference\",\n"
            "  \"input_sha256\": \"%s\",\n"
            "  \"input_bytes\": %zu,\n"
            "  \"output_sha256\": \"%s\",\n"
            "  \"output_bytes\": %d,\n"
            "  \"files\": %u,\n"
            "  \"services\": %d,\n"
            "  \"enums\": %d,\n"
            "  \"types\": %d,\n"
            "  \"fields\": %d,\n"
            "  \"routes\": %d\n"
            "}\n",
            g_input_sha256, frame_len, out_sha, rc, g_file_cnt, g_svc_cnt, g_enum_cnt, g_type_cnt,
            g_fld_cnt, g_rte_cnt);
    fclose(rfp);
  }

  for (int i = 0; i < g_sym_cnt; i++) free(g_symbols[i].qname);
  for (int i = 0; i < g_rte_cnt; i++) {
    free(g_routes[i].full_path);
    free(g_routes[i].norm_path);
  }
  return 0;
}
