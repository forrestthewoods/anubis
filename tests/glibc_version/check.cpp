#include <cstdlib>

#include "check.h"

#if defined(__linux__)
#if !__GLIBC_PREREQ(2, 28) || __GLIBC_PREREQ(2, 29)
#error "glibc headers don't say 2.28: is __GLIBC_MINOR__ defined?"
#endif
#endif

extern "C" int check_cpp(void) {
#if defined(__linux__)
    void* p = reallocarray(nullptr, 4, sizeof(int));
    if (!p) return 1;
    std::free(p);
#endif
    return 0;
}
