// The LD_PRELOAD smoke test of a packaged override (`task test:preload`):
// the aligned and resizing entry points, cross-thread free, blocks that
// outlive their thread with the thread slot reused, and fork with a busy
// thread. Run with the .so in LD_PRELOAD; the first check refuses any other
// malloc.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <malloc.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(c)                                                             \
    do {                                                                     \
        if (!(c)) {                                                          \
            fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, \
                    #c);                                                     \
            abort();                                                         \
        }                                                                    \
    } while (0)

static void fill(unsigned char *p, size_t n, unsigned seed) {
    for (size_t i = 0; i < n; i++) p[i] = (unsigned char)(seed + i * 31);
}
static int same(const unsigned char *p, size_t n, unsigned seed) {
    for (size_t i = 0; i < n; i++)
        if (p[i] != (unsigned char)(seed + i * 31)) return 0;
    return 1;
}
static size_t size_of(unsigned i) { return 8 + (i * 2654435761u) % 3000; }

static void check_ours(void) {
    Dl_info info;
    CHECK(dladdr((void *)malloc, &info) != 0 && info.dli_fname != NULL);
    const char *preload = getenv("LD_PRELOAD");
    CHECK(preload != NULL && strstr(preload, info.dli_fname) != NULL);
    CHECK(dlsym(RTLD_DEFAULT, "mi_version") != NULL);
}

// --- Aligned and resizing entry points ------------------------------------

static void aligned_and_realloc(void) {
    for (size_t align = sizeof(void *); align <= (1u << 22); align <<= 1) {
        for (size_t n = 1; n < (1u << 20); n = n * 3 + 1) {
            void *p = NULL;
            CHECK(posix_memalign(&p, align, n) == 0 && p != NULL);
            CHECK(((uintptr_t)p & (align - 1)) == 0);
            CHECK(malloc_usable_size(p) >= n);
            memset(p, 0xA5, n);
            free(p);
        }
        void *p = aligned_alloc(align, align * 3);
        CHECK(p != NULL && ((uintptr_t)p & (align - 1)) == 0);
        free(p);
        p = memalign(align, 17);
        CHECK(p != NULL && ((uintptr_t)p & (align - 1)) == 0);
        free(p);
    }
    void *p = NULL;
    CHECK(posix_memalign(&p, 3 * sizeof(void *), 8) != 0);
    CHECK(posix_memalign(&p, sizeof(void *), SIZE_MAX / 2) != 0);

    unsigned char *q = calloc(1000, 17);
    CHECK(q != NULL);
    for (size_t i = 0; i < 17000; i++) CHECK(q[i] == 0);
    free(q);
    volatile size_t huge = SIZE_MAX / 8;  // opaque to the overflow warning
    CHECK(calloc(huge, 16) == NULL);

    // Grow through the small, large and huge classes, then shrink.
    size_t n = 1;
    q = malloc(n);
    CHECK(q != NULL);
    fill(q, n, 7);
    while (n < (64u << 20)) {
        size_t m = n * 2 + 13;
        q = realloc(q, m);
        CHECK(q != NULL && same(q, n, 7));
        fill(q, m, 7);
        n = m;
    }
    while (n > 1) {
        n /= 3;
        q = realloc(q, n);
        CHECK(q != NULL && same(q, n, 7));
    }
    free(q);
    q = realloc(NULL, 100);
    CHECK(q != NULL);
    free(q);
}

// --- Cross-thread free: producers allocate, consumers free ----------------

#define RING 4096
#define PRODUCERS 4
#define PER_PRODUCER 200000
static void *_Atomic ring[RING];
static atomic_uint consumed;

static void *producer(void *arg) {
    unsigned id = (unsigned)(uintptr_t)arg;
    for (unsigned i = 0; i < PER_PRODUCER; i++) {
        size_t n = size_of(i + id * PER_PRODUCER);
        unsigned char *p = malloc(n);
        CHECK(p != NULL);
        fill(p, n, i);
        unsigned slot = (i * 7 + id * 977) % RING;
        void *empty = NULL;
        while (!atomic_compare_exchange_weak(&ring[slot], &empty, p)) {
            empty = NULL;
            slot = (slot + 1) % RING;
        }
    }
    return NULL;
}

static void *consumer(void *arg) {
    (void)arg;
    unsigned slot = 0;
    while (atomic_load(&consumed) < PRODUCERS * PER_PRODUCER) {
        void *p = atomic_exchange(&ring[slot], NULL);
        if (p != NULL) {
            free(p);
            atomic_fetch_add(&consumed, 1);
        }
        slot = (slot + 1) % RING;
    }
    return NULL;
}

static void cross_thread_free(void) {
    pthread_t t[PRODUCERS + 2];
    for (unsigned i = 0; i < PRODUCERS; i++)
        CHECK(pthread_create(&t[i], NULL, producer, (void *)(uintptr_t)i) == 0);
    for (unsigned i = 0; i < 2; i++)
        CHECK(pthread_create(&t[PRODUCERS + i], NULL, consumer, NULL) == 0);
    for (unsigned i = 0; i < PRODUCERS + 2; i++) CHECK(pthread_join(t[i], NULL) == 0);
    CHECK(atomic_load(&consumed) == PRODUCERS * PER_PRODUCER);
}

// --- Thread exit and reuse: blocks outlive their thread -------------------

#define KEEP 512
#define SCRATCH 64
struct handoff {
    void *keep[KEEP];
    void *leftover[SCRATCH / 2];
};

static void *short_lived(void *arg) {
    struct handoff *h = arg;
    void *scratch[SCRATCH];
    for (unsigned i = 0; i < SCRATCH; i++) CHECK((scratch[i] = malloc(size_of(i))) != NULL);
    for (unsigned i = 0; i < KEEP; i++) {
        size_t n = size_of(i);
        CHECK((h->keep[i] = malloc(n)) != NULL);
        fill(h->keep[i], n, i);
    }
    for (unsigned i = 0; i < SCRATCH; i += 2) free(scratch[i]);
    for (unsigned i = 1; i < SCRATCH; i += 2) h->leftover[i / 2] = scratch[i];
    return NULL;
}

static void thread_exit_reuse(void) {
    static struct handoff h;
    for (unsigned round = 0; round < 200; round++) {
        pthread_t t;
        CHECK(pthread_create(&t, NULL, short_lived, &h) == 0);
        CHECK(pthread_join(t, NULL) == 0);
        for (unsigned i = 0; i < KEEP; i++) {
            CHECK(same(h.keep[i], size_of(i), i));
            free(h.keep[i]);
        }
        for (unsigned i = 0; i < SCRATCH / 2; i++) free(h.leftover[i]);
    }
}

// --- fork with another thread allocating ----------------------------------

static atomic_int stop;
static void *churn(void *arg) {
    (void)arg;
    unsigned i = 0;
    while (!atomic_load(&stop)) {
        void *p = malloc(size_of(i++));
        CHECK(p != NULL);
        free(p);
    }
    return NULL;
}

static void *child_thread(void *arg) {
    void *p = malloc(100);
    CHECK(p != NULL);
    free(arg);  // a block of the forked parent's heap, from a new thread
    return p;
}

static void fork_with_busy_thread(void) {
    pthread_t t;
    CHECK(pthread_create(&t, NULL, churn, NULL) == 0);
    for (unsigned round = 0; round < 50; round++) {
        unsigned char *pre = malloc(1000);
        CHECK(pre != NULL);
        fill(pre, 1000, round);
        pid_t pid = fork();
        CHECK(pid >= 0);
        if (pid == 0) {
            CHECK(same(pre, 1000, round));
            void *v[256];
            for (unsigned i = 0; i < 256; i++) CHECK((v[i] = malloc(size_of(i))) != NULL);
            for (unsigned i = 0; i < 256; i++) free(v[i]);
            pthread_t c;
            void *r;
            CHECK(pthread_create(&c, NULL, child_thread, malloc(64)) == 0);
            CHECK(pthread_join(c, &r) == 0);
            free(r);
            free(pre);
            _exit(0);
        }
        int st;
        CHECK(waitpid(pid, &st, 0) == pid);
        CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0);
        free(pre);
    }
    atomic_store(&stop, 1);
    CHECK(pthread_join(t, NULL) == 0);
}

int main(void) {
    check_ours();
    aligned_and_realloc();
    puts("aligned and realloc: ok");
    cross_thread_free();
    puts("cross-thread free: ok");
    thread_exit_reuse();
    puts("thread exit and reuse: ok");
    fork_with_busy_thread();
    puts("fork with a busy thread: ok");
    return 0;
}
