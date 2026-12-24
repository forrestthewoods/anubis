#include "builtins.h"

#if defined(__linux__) && defined(__x86_64__)
#include <math.h>
#include <string.h>
#include <sys/stat.h>

int check_builtins(void) {
    int failed = 0;

    // __divti3, __modti3
    volatile __int128 a = ((__int128)1 << 100) + 12345;
    volatile __int128 b = 1000003;
    __int128 q = a / b, r = a % b;
    if (q * b + r != a || r < 0 || r >= b) failed |= 1;

    // __truncsfhf2, __extendhfsf2 (no F16C at -mavx)
    volatile float f = 1.5f;
    _Float16 h = (_Float16)f;
    if ((float)h != 1.5f) failed |= 2;

    // __float128: __multf3, __divtf3, __addtf3, __trunctfdf2
    volatile __float128 x = 2.0;
    double y = (double)(x * x + x / 3);
    if (!(y > 4.666 && y < 4.667)) failed |= 4;

    // #337: libm comes from glibc, not from the builtins archive. glibc's
    // sqrt of a negative number is -nan (sign bit set).
    volatile double neg = -1.8;
    double s = sqrt(neg);
    unsigned long long bits;
    memcpy(&bits, &s, sizeof bits);
    if (!isnan(s) || !(bits >> 63)) failed |= 8;
    volatile double e = 2.718281828459045;
    if (!(fabs(log(e) - 1.0) <= 1e-15)) failed |= 16;

    // _Float16 <-> __int128 (__floattihf, __floatuntihf, __fixhfti,
    // __fixunshfti): not in compiler-rt, see toolchains/anubis_builtins.
    volatile __int128 si = -2049;
    volatile unsigned __int128 ui = 65519;
    volatile _Float16 hv = -11.5;
    if ((float)(_Float16)si != -2048.0f || (float)(_Float16)ui != 65504.0f) failed |= 32;
    if ((__int128)hv != -11 || (unsigned __int128)(_Float16)(-hv) != 11) failed |= 32;

    // stat: before glibc 2.33 a wrapper in libc_nonshared.a.
    struct stat st;
    if (stat("/", &st) != 0 || !S_ISDIR(st.st_mode)) failed |= 64;

    return failed;
}
#else
int check_builtins(void) { return 0; }
#endif
