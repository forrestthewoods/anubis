#include "thrower.h"

void thrower_throw(int value) { throw ThrowerError{value}; }

int thrower_modulo() {
#if defined(__linux__) && defined(__SIZEOF_INT128__)
    volatile __int128 a = ((__int128)1 << 100) + 7;
    volatile __int128 b = 3;
    return (int)(a % b);
#else
    return 2;
#endif
}
