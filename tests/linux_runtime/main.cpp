#include <cstdio>
#include <cstdlib>

#include "builtins.h"
#include "thrower.h"

namespace {

int failed = 0;
bool atexit_ran = false;

// A static destructor runs at exit (glibc's __cxa_atexit), after the atexit
// handler main registers (libc_nonshared's atexit), since that came later.
struct AtExit {
    ~AtExit() { std::printf(failed || !atexit_ran ? "FAILED\n" : "ok\n"); }
} at_exit;

} // namespace

int main() {
    std::atexit([] { atexit_ran = true; });
    if (thrower_modulo() != 2) {
        std::printf("thrower_modulo failed\n");
        failed = 1;
    }
    if (int b = check_builtins()) {
        std::printf("builtins checks failed: 0x%x\n", b);
        failed = 1;
    }
#if defined(__linux__)
    // Across the .so boundary, also with the static runtime (one copy per
    // module): ThrowerError's typeinfo is the program's, not the runtime's.
    try {
        thrower_throw(42);
        failed = 1;
    } catch (const ThrowerError& e) {
        if (e.value != 42) failed = 1;
    }
#endif
    return failed;
}
