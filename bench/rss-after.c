/* RSS while live, at peak, and after everything is freed.
 *
 * T threads each allocate MB megabytes in mixed sizes (16 B .. 1 MiB, log-
 * uniform), half of each set is freed by the next thread (cross-thread), the
 * rest by the owner. Prints, in KiB: VmRSS with everything live, VmHWM,
 * VmRSS right after the frees, after 2 x 200 ms idle in which every thread
 * makes a few small allocations (which let a delayed purge run), and after
 * the threads exit.
 *
 * usage: rss-after <threads> <mb-per-thread>
 */
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static long kib(const char *key) {
    FILE *f = fopen("/proc/self/status", "r");
    char line[256];
    long v = -1;
    size_t n = strlen(key);
    while (f && fgets(line, sizeof line, f))
        if (!strncmp(line, key, n)) { v = atol(line + n + 1); break; }
    if (f) fclose(f);
    return v;
}

static int T;
static size_t BYTES;
static void ***sets;
static size_t *counts;
static pthread_barrier_t bar;

static void *work(void *arg) {
    long id = (long)arg;
    unsigned s = 0x9e3779b9u * (unsigned)(id + 1);
    size_t cap = 1 << 16, n = 0, total = 0;
    void **v = malloc(cap * sizeof *v);
    while (total < BYTES) {
        s = s * 1103515245u + 12345u;
        size_t sz = (size_t)16 << ((s >> 8) % 17); /* 16 B .. 1 MiB */
        sz += (s >> 4) % sz;
        if (n == cap) v = realloc(v, (cap *= 2) * sizeof *v);
        char *p = malloc(sz);
        memset(p, 1, sz);
        v[n++] = p;
        total += sz;
    }
    sets[id] = v;
    counts[id] = n;
    pthread_barrier_wait(&bar); /* all live */
    pthread_barrier_wait(&bar); /* main sampled */
    void **o = sets[(id + 1) % T];
    size_t on = counts[(id + 1) % T];
    for (size_t i = 0; i < on; i += 2) free(o[i]);
    pthread_barrier_wait(&bar);
    for (size_t i = 1; i < n; i += 2) free(v[i]);
    free(v);
    pthread_barrier_wait(&bar); /* all freed */
    pthread_barrier_wait(&bar); /* main sampled */
    usleep(200000);
    for (int i = 0; i < 64; i++) free(malloc(64));
    usleep(200000);
    for (int i = 0; i < 64; i++) free(malloc(64));
    pthread_barrier_wait(&bar); /* idle */
    pthread_barrier_wait(&bar); /* main sampled */
    return 0;
}

int main(int argc, char **argv) {
    T = argc > 1 ? atoi(argv[1]) : 4;
    BYTES = (size_t)(argc > 2 ? atoi(argv[2]) : 64) << 20;
    sets = calloc(T, sizeof *sets);
    counts = calloc(T, sizeof *counts);
    pthread_barrier_init(&bar, 0, T + 1);
    pthread_t *th = malloc(T * sizeof *th);
    for (long i = 0; i < T; i++) pthread_create(&th[i], 0, work, (void *)i);
    pthread_barrier_wait(&bar);
    long live = kib("VmRSS:");
    pthread_barrier_wait(&bar);
    pthread_barrier_wait(&bar);
    pthread_barrier_wait(&bar); /* all freed */
    long after = kib("VmRSS:");
    pthread_barrier_wait(&bar);
    pthread_barrier_wait(&bar); /* idle */
    long idle = kib("VmRSS:");
    pthread_barrier_wait(&bar);
    for (int i = 0; i < T; i++) pthread_join(th[i], 0);
    usleep(200000);
    for (int i = 0; i < 64; i++) free(malloc(64));
    long exited = kib("VmRSS:");
    printf("live %ld peak %ld after_free %ld after_idle %ld after_exit %ld\n", live, kib("VmHWM:"), after, idle, exited);
    return 0;
}
