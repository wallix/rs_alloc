/* Upstream v3's page lookups (`include/mimalloc/heap/page-map.h`) as
   exported symbols, for `bench/v3-lookup-asm.sh`. */
#include "mimalloc.h"
#include "mimalloc/internal.h"
#include "mimalloc/heap/page-map.h"

mi_page_t* c_v3_ptr_page(const void* p) { return mi_ptr_page(p); }
mi_page_t* c_v3_checked_ptr_page(const void* p) { return mi_checked_ptr_page(p); }
