// _Float16 <-> __int128 conversions, which clang calls but LLVM's
// compiler-rt doesn't define (libgcc does).
//
// Going through float is exact: a float holds every integer up to 2^24, and
// any __int128 at or beyond 65520 is infinity as a _Float16 either way, so
// int -> float -> _Float16 rounds once, correctly. Every _Float16 is exactly
// a float, and __fixsfti / __fixunssfti handle NaN and overflow.
//
// The empty asm keeps the optimizer from folding the two conversions back
// into the one being defined (which would call itself).

static inline float opaque(float f) {
    __asm__("" : "+x"(f));
    return f;
}

#define FP16_INT128(name, ret, arg) \
    __attribute__((visibility("hidden"))) ret name(arg x) { return (ret)opaque((float)x); }

FP16_INT128(__floattihf, _Float16, __int128)
FP16_INT128(__floatuntihf, _Float16, unsigned __int128)
FP16_INT128(__fixhfti, __int128, _Float16)
FP16_INT128(__fixunshfti, unsigned __int128, _Float16)
