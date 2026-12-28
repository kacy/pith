// C functions with the shapes of calls that no common library has all of. the check
// links the program next to this file against them, so both sides of each call agree
// on where the arguments go or the output differs.

#include <stdbool.h>
#include <stdint.h>

float half(float x) { return x / 2.0f; }

double mix(float a, double b, int32_t c, float d) { return a + b * c - d; }

// more floats than there are registers for them
float ten_floats(float a, float b, float c, float d, float e, float f, float g, float h, float i, float j) {
    return a + 2 * b + 3 * c + 4 * d + 5 * e + 6 * f + 7 * g + 8 * h + 9 * i + 10 * j;
}

// more integers than there are registers for them, narrow ones too
int64_t ten_integers(int8_t a, uint8_t b, int16_t c, uint16_t d, int32_t e, uint32_t f, int64_t g, int64_t h,
                     int8_t i, uint16_t j) {
    return a + 2 * b + 3 * c + 4 * d + 5 * (int64_t)e + 6 * (int64_t)f + 7 * g + 8 * h + 9 * i + 10 * j;
}

bool is_negative(int8_t x) { return x < 0; }

// functions that the program gives

double apply(double (*f)(double, double), double a, double b) { return f(a, b) + 0.5; }

int apply_narrow(int8_t (*f)(int8_t, uint8_t, int16_t, uint16_t, int32_t, uint32_t), int sign) {
    return f((int8_t)(-3 * sign), 250, (int16_t)(-300 * sign), 65000, -70000 * sign, 4000000000u);
}

double apply_mixed(double (*f)(int64_t, double, int32_t, double, void *, bool), void *data) {
    return f(-5, 1.25, -7, 2.5, data, true);
}

bool apply_test(bool (*f)(int64_t), int64_t x) { return !f(x); }

double apply_eight(double (*f)(double, double, double, double, double, double, double, double)) {
    return f(1, 2, 3, 4, 5, 6, 7, 8);
}

void repeat(int times, void (*f)(void *), void *data) {
    for (int i = 0; i < times; i++) {
        f(data);
    }
}
