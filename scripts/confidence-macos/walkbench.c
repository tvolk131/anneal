// Compare the two ways to read every entry's metadata under a pinned APFS
// directory: readdir + fstatat (what template.rs does today) and
// getattrlistbulk (one call returns names and attributes for a batch).
//
//   clang -O2 -o walkbench walkbench.c
//   walkbench <tree> <reps>
//
// Prints one JSON line per rep and method, with wall and CPU time in ms and
// the number of entries and an order-independent checksum of
// (path, ino, mode, nlink, flags, mtime, ctime, size) so both methods are
// checked to read the same metadata.
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/attr.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/vnode.h>
#include <time.h>
#include <unistd.h>

static uint64_t entries, sum;

static uint64_t fnv(const char *p, size_t n, uint64_t h) {
  for (size_t i = 0; i < n; i++) h = (h ^ (unsigned char)p[i]) * 1099511628211ULL;
  return h;
}

static void fold(const char *path, uint64_t ino, uint32_t mode, uint32_t nlink,
                 uint32_t flags, struct timespec m, struct timespec c, uint64_t size) {
  uint64_t h = fnv(path, strlen(path), 1469598103934665603ULL);
  uint64_t v[] = {ino, mode, nlink, flags, (uint64_t)m.tv_sec, (uint64_t)m.tv_nsec,
                  (uint64_t)c.tv_sec, (uint64_t)c.tv_nsec, size};
  h = fnv((const char *)v, sizeof v, h);
  sum += h;  // order-independent
  if (getenv("WALK_DEBUG"))
    printf("%s ino=%llu mode=%o nlink=%u flags=%x m=%ld.%ld c=%ld.%ld size=%llu\n", path,
           (unsigned long long)ino, mode, nlink, flags, m.tv_sec, m.tv_nsec, c.tv_sec, c.tv_nsec,
           (unsigned long long)size);
  entries++;
}

static int cmp(const void *a, const void *b) { return strcmp(*(char *const *)a, *(char *const *)b); }

// --- readdir + fstatat, sorted, like template.rs `walk` ---
static int direct;  // 1: read entries through the descriptor itself (rustix Dir::new)

static void walk_stat(int fd, const char *prefix) {
  DIR *d;
  int owned = -1;
  if (direct) {
    // The root needs its own open description (a dup would share the offset).
    owned = *prefix ? fd : openat(fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    d = fdopendir(owned);
    fd = dirfd(d);
  } else {
    // rustix Dir::read_from: fcntl(F_GETFL), then an independent openat(".").
    (void)fcntl(fd, F_GETFL);
    d = fdopendir(openat(fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC));
  }
  size_t cap = 64, n = 0;
  char **names = malloc(cap * sizeof *names);
  struct dirent *e;
  while ((e = readdir(d))) {
    if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
    if (n == cap) names = realloc(names, (cap *= 2) * sizeof *names);
    names[n++] = strdup(e->d_name);
  }
  qsort(names, n, sizeof *names, cmp);
  for (size_t i = 0; i < n; i++) {
    char path[4096];
    snprintf(path, sizeof path, "%s%s%s", prefix, *prefix ? "/" : "", names[i]);
    struct stat st;
    if (fstatat(fd, names[i], &st, AT_SYMLINK_NOFOLLOW)) { perror("fstatat"); exit(1); }
    // APFS reports a directory's st_nlink as 2 + its entry count, while
    // ATTR_DIR_LINKCOUNT is the real hard link count. Entry counts are
    // compared separately, so directory link counts are left out here.
    fold(path, st.st_ino, st.st_mode, S_ISDIR(st.st_mode) ? 0 : st.st_nlink, st.st_flags, st.st_mtimespec,
         st.st_ctimespec, S_ISDIR(st.st_mode) ? 0 : (uint64_t)st.st_size);
    if (S_ISDIR(st.st_mode)) {
      int sub = openat(fd, names[i], O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
      struct stat o;
      fstat(sub, &o);
      if (o.st_ino != st.st_ino) { fprintf(stderr, "swap\n"); exit(1); }
      walk_stat(sub, path);
      if (!direct) close(sub);
    }
    free(names[i]);
  }
  free(names);
  closedir(d);
}

// --- getattrlistbulk ---
struct ent {
  char *name;
  uint64_t ino, size;
  uint32_t mode, nlink, flags, type;
  struct timespec m, c;
};
static int cmpent(const void *a, const void *b) {
  return strcmp(((const struct ent *)a)->name, ((const struct ent *)b)->name);
}

static void walk_bulk(int fd, const char *prefix) {
  struct attrlist al = {0};
  al.bitmapcount = ATTR_BIT_MAP_COUNT;
  al.commonattr = ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_NAME | ATTR_CMN_OBJTYPE | ATTR_CMN_MODTIME |
                  ATTR_CMN_CHGTIME | ATTR_CMN_ACCESSMASK | ATTR_CMN_FLAGS | ATTR_CMN_FILEID;
  al.fileattr = ATTR_FILE_LINKCOUNT | ATTR_FILE_DATALENGTH;
  al.dirattr = ATTR_DIR_LINKCOUNT;
  static char buf[256 * 1024];
  size_t cap = 64, n = 0;
  struct ent *v = malloc(cap * sizeof *v);
  // A fresh open description: getattrlistbulk advances the directory offset.
  int dfd = openat(fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
  for (;;) {
    int got = getattrlistbulk(dfd, &al, buf, sizeof buf, 0);
    if (got < 0) { perror("getattrlistbulk"); exit(1); }
    if (got == 0) break;
    char *p = buf;
    for (int i = 0; i < got; i++) {
      char *start = p;
      uint32_t len = *(uint32_t *)p;
      p += 4;
      attribute_set_t ret = *(attribute_set_t *)p;
      p += sizeof(attribute_set_t);
      struct ent e = {0};
      attrreference_t nref = *(attrreference_t *)p;
      e.name = strdup((char *)p + nref.attr_dataoffset);
      p += sizeof(attrreference_t);
      e.type = *(uint32_t *)p; p += 4;
      e.m = *(struct timespec *)p; p += sizeof(struct timespec);
      e.c = *(struct timespec *)p; p += sizeof(struct timespec);
      e.mode = *(uint32_t *)p; p += 4;
      e.flags = *(uint32_t *)p; p += 4;
      e.ino = *(uint64_t *)p; p += 8;
      if (e.type == VDIR) {
        if (ret.dirattr & ATTR_DIR_LINKCOUNT) { e.nlink = *(uint32_t *)p; p += 4; }
      } else {
        if (ret.fileattr & ATTR_FILE_LINKCOUNT) { e.nlink = *(uint32_t *)p; p += 4; }
        if (ret.fileattr & ATTR_FILE_DATALENGTH) { e.size = *(uint64_t *)p; p += 8; }
      }
      if (n == cap) v = realloc(v, (cap *= 2) * sizeof *v);
      v[n++] = e;
      p = start + len;
    }
  }
  close(dfd);
  qsort(v, n, sizeof *v, cmpent);
  for (size_t i = 0; i < n; i++) {
    char path[4096];
    snprintf(path, sizeof path, "%s%s%s", prefix, *prefix ? "/" : "", v[i].name);
    uint32_t fmt = v[i].type == VDIR ? S_IFDIR : v[i].type == VLNK ? S_IFLNK : S_IFREG;
    fold(path, v[i].ino, fmt | (v[i].mode & 07777), v[i].type == VDIR ? 0 : v[i].nlink, v[i].flags, v[i].m, v[i].c,
         v[i].type == VDIR ? 0 : v[i].size);
    if (v[i].type == VDIR) {
      int sub = openat(fd, v[i].name, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
      struct stat o;
      fstat(sub, &o);
      if (o.st_ino != v[i].ino) { fprintf(stderr, "swap\n"); exit(1); }
      walk_bulk(sub, path);
      close(sub);
    }
    free(v[i].name);
  }
  free(v);
}

static double now_ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1e3 + t.tv_nsec / 1e6;
}
static double cpu_ms(void) {
  struct rusage r;
  getrusage(RUSAGE_SELF, &r);
  return (r.ru_utime.tv_sec + r.ru_stime.tv_sec) * 1e3 +
         (r.ru_utime.tv_usec + r.ru_stime.tv_usec) / 1e3;
}

int main(int argc, char **argv) {
  if (argc < 3) { fprintf(stderr, "usage: walkbench <tree> <reps>\n"); return 2; }
  int reps = atoi(argv[2]);
  int root = open(argv[1], O_RDONLY | O_DIRECTORY | O_CLOEXEC);
  if (root < 0) { perror("open"); return 1; }
  uint64_t check[3] = {0, 0, 0};
  for (int r = 0; r < reps; r++) {
    for (int m = 0; m < 3; m++) {
      int which = (r + m) % 3;  // rotate order
      direct = which == 2;
      entries = sum = 0;
      double w = now_ms(), c = cpu_ms();
      if (which == 1) walk_bulk(root, ""); else walk_stat(root, "");
      w = now_ms() - w; c = cpu_ms() - c;
      if (check[which] && check[which] != sum) { fprintf(stderr, "unstable %d %llx %llx\n", which, check[which], sum); return 1; }
      check[which] = sum;
      printf("{\"rep\":%d,\"method\":\"%s\",\"entries\":%llu,\"wall_ms\":%.2f,\"cpu_ms\":%.2f}\n", r,
             which == 1 ? "bulk" : which == 2 ? "stat-direct" : "stat", (unsigned long long)entries, w, c);
    }
  }
  if (check[0] != check[1] || check[0] != check[2]) { fprintf(stderr, "methods disagree\n"); return 1; }
  fprintf(stderr, "methods agree on %llu entries\n", (unsigned long long)entries);
  return 0;
}
