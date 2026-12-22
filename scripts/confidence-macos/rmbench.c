// Does deleting APFS clone trees scale with threads? Builds one template
// tree, then for each rep clones it N times and removes the clones with
// 1, 2 or 4 threads (each thread removes whole clones, as a reclaimer
// worker would). Prints JSON lines with wall and process CPU time.
//
//   clang -O2 -o rmbench rmbench.c
//   rmbench <scratch-dir> <files> <clones> <reps>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <removefile.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/clonefile.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

static double now_ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1e3 + t.tv_nsec / 1e6;
}
static double cpu_ms(void) {
  struct rusage r;
  getrusage(RUSAGE_SELF, &r);
  return (r.ru_utime.tv_sec + r.ru_stime.tv_sec) * 1e3 + (r.ru_utime.tv_usec + r.ru_stime.tv_usec) / 1e3;
}

static char **paths;
static int npaths, nthreads;

static void *worker(void *arg) {
  long id = (long)arg;
  for (int i = (int)id; i < npaths; i += nthreads) {
    removefile_state_t s = removefile_state_alloc();
    if (removefile(paths[i], s, REMOVEFILE_RECURSIVE)) { perror("removefile"); exit(1); }
    removefile_state_free(s);
  }
  return NULL;
}

int main(int argc, char **argv) {
  if (argc < 5) { fprintf(stderr, "usage: rmbench <dir> <files> <clones> <reps>\n"); return 2; }
  const char *dir = argv[1];
  int files = atoi(argv[2]), clones = atoi(argv[3]), reps = atoi(argv[4]);
  char tpl[4096];
  snprintf(tpl, sizeof tpl, "%s/template", dir);
  mkdir(dir, 0755);
  mkdir(tpl, 0755);
  for (int i = 0; i < files; i++) {
    char p[4096];
    snprintf(p, sizeof p, "%s/d%d", tpl, i / 10);
    mkdir(p, 0755);
    snprintf(p, sizeof p, "%s/d%d/f%d", tpl, i / 10, i);
    int fd = open(p, O_CREAT | O_WRONLY | O_TRUNC, 0444);
    dprintf(fd, "file %d\n", i);
    close(fd);
  }
  paths = calloc(clones, sizeof *paths);
  npaths = clones;
  int modes[] = {1, 2, 4};
  for (int r = 0; r < reps; r++) {
    for (int m = 0; m < 3; m++) {
      nthreads = modes[(m + r) % 3];
      for (int c = 0; c < clones; c++) {
        paths[c] = malloc(4096);
        snprintf(paths[c], 4096, "%s/clone%d", dir, c);
        if (clonefile(tpl, paths[c], CLONE_NOFOLLOW)) { perror("clonefile"); return 1; }
      }
      sync();
      double w = now_ms(), cpu = cpu_ms();
      pthread_t t[8];
      for (long i = 0; i < nthreads; i++) pthread_create(&t[i], NULL, worker, (void *)i);
      for (int i = 0; i < nthreads; i++) pthread_join(t[i], NULL);
      w = now_ms() - w;
      cpu = cpu_ms() - cpu;
      double load[1];
      getloadavg(load, 1);
      printf("{\"kind\":\"rm-scaling\",\"rep\":%d,\"threads\":%d,\"clones\":%d,\"files_per_clone\":%d,"
             "\"wall_ms\":%.1f,\"cpu_ms\":%.1f,\"loadavg_1m\":%.1f}\n",
             r, nthreads, clones, files, w, cpu, load[0]);
      fflush(stdout);
      for (int c = 0; c < clones; c++) free(paths[c]);
    }
  }
  removefile_state_t s = removefile_state_alloc();
  removefile(tpl, s, REMOVEFILE_RECURSIVE);
  removefile_state_free(s);
  rmdir(dir);
  return 0;
}
