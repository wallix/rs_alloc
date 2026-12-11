/* mi_malloc/mi_free pairs (8 live, 16..72 B), for bench/tls-models.sh:
 * instructions per pair of one allocator linked several ways.
 * usage: tls-pair <pairs> */
#include <stdio.h>
#include <stdlib.h>
void *mi_malloc(size_t);
void mi_free(void *);
int main(int argc, char **argv) {
    long n = argc > 1 ? atol(argv[1]) : 10000000;
    void *keep[8] = {0};
    for (long i = 0; i < n; i++) {
        void *p = mi_malloc(16 + (i & 7) * 8);
        mi_free(keep[i & 7]);
        keep[i & 7] = p;
        __asm__ volatile("" ::"r"(p) : "memory");
    }
    printf("%d\n", keep[0] != 0);
    return 0;
}
