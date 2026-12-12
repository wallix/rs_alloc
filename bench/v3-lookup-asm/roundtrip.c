// `n` small round trips (`mi_malloc(size)` then `mi_free`) on upstream v3,
// built in (`src/static.c`); the twin of `src/bin/v3_roundtrip.rs`.
#include <stdlib.h>
#include "mimalloc.h"

int main(int argc, char** argv) {
  size_t n = (argc > 1 ? strtoull(argv[1], NULL, 10) : 1000);
  size_t size = (argc > 2 ? strtoull(argv[2], NULL, 10) : 32);
  mi_free(mi_malloc(size));
  for (size_t i = 0; i < n; i++) {
    size_t s = size;
    __asm__ volatile("" : "+r"(s));
#ifdef ROUNDTRIP_ZEROED
    void* p = mi_zalloc(s);
#else
    void* p = mi_malloc(s);
#endif
#ifdef ROUNDTRIP_GROW
    __asm__ volatile("" : "+r"(p));
    p = mi_realloc(p, 2 * s);
#endif
    __asm__ volatile("" : "+r"(p));
    mi_free(p);
  }
  return 0;
}
