#include <stdio.h>
#include <stdlib.h>

#include "check.h"

#if defined(__linux__)
#if !__GLIBC_PREREQ(2, 28) || __GLIBC_PREREQ(2, 29)
#error "glibc headers don't say 2.28: is __GLIBC_MINOR__ defined?"
#endif
#endif

int main(void) {
    int failed = check_cpp();
#if defined(__linux__)
    int* p = (int*)reallocarray(NULL, 4, sizeof(int));
    if (!p) failed = 1;
    free(p);
    printf("glibc headers: %d.%d\n", __GLIBC__, __GLIBC_MINOR__);
#endif
    if (failed) {
        printf("FAILED\n");
        return 1;
    }
    printf("ok\n");
    return 0;
}
