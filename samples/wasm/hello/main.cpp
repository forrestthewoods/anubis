// An Emscripten program: C++ built to WebAssembly, hosted by JavaScript that
// the link generates. Runs under node (`anubis run -m //mode:web_dev -t
// //samples/wasm/hello:main`).
#include <emscripten.h>

#include <cstdio>
#include <stdexcept>
#include <string>

static int checked_divide(int a, int b) {
    if (b == 0) {
        throw std::runtime_error("division by zero");
    }
    return a / b;
}

int main(int argc, char** argv) {
    // C++ exceptions are WebAssembly exceptions here (-fwasm-exceptions).
    try {
        checked_divide(1, 0);
        return 1;
    } catch (const std::exception& e) {
        std::printf("caught: %s\n", e.what());
    }

    // Inline JavaScript: the link pulls it out of the object file.
    const int answer = EM_ASM_INT({ return $0 * $1; }, 6, 7);
    std::printf("JavaScript says %d\n", answer);

    // Set by pre.js (`--pre-js` in the target's linker_flags) before main.
    const int greeted = EM_ASM_INT({ return Module["anubisGreeting"] === "hello from pre.js" ? 1 : 0; });
    std::printf("pre.js ran: %s\n", greeted ? "yes" : "no");

    for (int i = 1; i < argc; i++) {
        std::printf("arg: %s\n", argv[i]);
    }
    return answer == 42 && greeted ? 0 : 1;
}
