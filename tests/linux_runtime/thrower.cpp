#include "thrower.h"

void thrower_throw(int value) { throw ThrowerError{value}; }
