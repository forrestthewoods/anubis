#pragma once

#ifdef __cplusplus
extern "C" {
#endif

// Returns 0 when the C++ side saw the expected glibc version.
int check_cpp(void);

#ifdef __cplusplus
}
#endif
