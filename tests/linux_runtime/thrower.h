#pragma once

#if defined(_WIN32)
#if defined(THROWER_BUILDING)
#define THROWER_API __declspec(dllexport)
#else
#define THROWER_API __declspec(dllimport)
#endif
#else
#define THROWER_API __attribute__((visibility("default")))
#endif

struct ThrowerError {
    int value;
};

THROWER_API void thrower_throw(int value);
