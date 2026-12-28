// C functions with the shapes of calls that no common library has all of. the check
// links the program next to this file against them, so both sides of each call agree
// on where the arguments go or the output differs.

#include <stdbool.h>
#include <stdint.h>
#include <string.h>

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

// structs by value: each function changes what it gets, so a field in the wrong place
// shows in the output

struct pair { int32_t a; int8_t b; };
struct vec2 { float x, y; };
struct vec3 { float x, y, z; };
struct vec4 { double a, b, c, d; };
struct mixed { double x; int32_t n; float y; };
struct tail { int64_t n; float x; };
struct three { int64_t a, b, c; };
struct inner { uint8_t kind; int16_t level; };
struct outer { struct inner first; float weight; struct inner second; bool on; };
struct wide { struct three left; struct vec2 at; uint16_t mark; };
struct one { double x; };

struct pair change_pair(struct pair p) { return (struct pair){p.a + 1, (int8_t)(p.b - 1)}; }
struct vec2 change_vec2(struct vec2 v, float by) { return (struct vec2){v.x + by, v.y - by}; }
struct vec3 change_vec3(float by, struct vec3 v) { return (struct vec3){v.x + by, v.y + 2 * by, v.z + 3 * by}; }
struct vec4 change_vec4(struct vec4 v) { return (struct vec4){v.d, v.c, v.b, v.a}; }
struct mixed change_mixed(struct mixed m) { return (struct mixed){m.y, -m.n, (float)m.x}; }
struct tail change_tail(struct tail t) { return (struct tail){t.n * 2, t.x * 2}; }
struct three change_three(int32_t by, struct three t) { return (struct three){t.a + by, t.b * by, t.c - by}; }
struct outer change_outer(struct outer o) {
    return (struct outer){{(uint8_t)(o.second.kind + 1), o.second.level}, o.weight * 2, {o.first.kind, (int16_t)(o.first.level - 1)}, !o.on};
}
struct wide change_wide(struct wide w) {
    return (struct wide){{w.left.c, w.left.b, w.left.a}, {w.at.y, w.at.x}, (uint16_t)(w.mark + 1)};
}
struct one change_one(struct one o) { return (struct one){o.x / 4}; }

// a struct that doesn't fit in the registers that are left, and what comes after it
double crowded_integers(int64_t a, int64_t b, int64_t c, int64_t d, int64_t e, struct three f, struct pair g, int64_t h,
                        void *unused, struct tail i, int8_t j, struct pair k, int16_t l, struct three m, bool n) {
    return a + 2 * b + 3 * c + 4 * d + 5 * e + 6 * (f.a + 2 * f.b + 3 * f.c) + 7 * (g.a + 2 * g.b) + 8 * h +
           9 * (i.n + 2 * i.x) + 10 * j + 11 * (k.a + 2 * k.b) + 12 * l + 13 * (m.a + 2 * m.b + 3 * m.c) + (n ? 0.5 : 0) + (unused ? 1000 : 0);
}

double crowded_floats(double a, double b, double c, struct vec3 d, struct vec2 e, float f, struct vec4 g, float h, struct vec3 i,
                      float j, struct vec2 k, double l, struct mixed m, struct one n) {
    return a + 2 * b + 3 * c + 4 * (d.x + 2 * d.y + 3 * d.z) + 5 * (e.x + 2 * e.y) + 6 * f + 7 * (g.a + 2 * g.b + 3 * g.c + 4 * g.d) +
           8 * h + 9 * (i.x + 2 * i.y + 3 * i.z) + 10 * j + 11 * (k.x + 2 * k.y) + 12 * l + 13 * (m.x + 2 * m.n + 3 * m.y) + 14 * n.x;
}

// text and bytes next to a struct
int64_t count_from(const char *text, struct pair p, const uint8_t *data) { return (int64_t)strlen(text + p.a) * 100 + data[p.b]; }

// memory that holds structs

int32_t sum_pairs(const struct pair *pairs, int count) {
    int32_t sum = 0;
    for (int i = 0; i < count; i++) {
        sum += pairs[i].a * pairs[i].b;
    }
    return sum;
}

void fill_outer(struct outer *into) { *into = (struct outer){{200, -300}, 0.5f, {7, 32000}, true}; }
int64_t size_of_outer(void) { return sizeof(struct outer); }
int64_t size_of_wide(void) { return sizeof(struct wide); }
