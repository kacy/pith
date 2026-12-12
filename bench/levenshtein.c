// levenshtein: c counterpart of bench/levenshtein.pith.
//
// builds the exact same deterministic byte corpus from a 31-bit LCG and runs
// the same 1-row Wagner-Fischer edit distance kernel with a reused row buffer.
//
// build: cc -O2 -o bench/levenshtein_c bench/levenshtein.c
// run:   ./bench/levenshtein_c 80 350 650
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

typedef struct {
    unsigned char *data;
    size_t len;
} Word;

static int64_t lcg_next(int64_t state) {
    return (state * 1103515245LL + 12345LL) & 0x7fffffffLL;
}

static int64_t min2(int64_t a, int64_t b) {
    return a < b ? a : b;
}

static int64_t levenshtein(const unsigned char *s1, size_t m,
                           const unsigned char *s2, size_t n,
                           int64_t *row) {
    if (m < n) {
        const unsigned char *ts = s1; s1 = s2; s2 = ts;
        size_t tl = m; m = n; n = tl;
    }
    for (size_t j = 0; j <= n; j++) {
        row[j] = (int64_t)j;
    }
    for (size_t i = 1; i <= m; i++) {
        unsigned char c1 = s1[i - 1];
        int64_t prev_diag = (int64_t)(i - 1);
        int64_t left = (int64_t)i;
        row[0] = left;
        for (size_t j = 1; j <= n; j++) {
            int64_t up = row[j];
            int64_t cost = (c1 == s2[j - 1]) ? 0 : 1;
            int64_t sub = prev_diag + cost;
            int64_t best = min2(min2(up + 1, sub), left + 1);
            prev_diag = up;
            left = best;
            row[j] = best;
        }
    }
    return row[n];
}

int main(int argc, char **argv) {
    size_t count = (argc > 1 && atol(argv[1]) > 0) ? (size_t)atol(argv[1]) : 80;
    size_t min_len = (argc > 2 && atol(argv[2]) > 0) ? (size_t)atol(argv[2]) : 350;
    size_t max_len = (argc > 3 && atol(argv[3]) > 0) ? (size_t)atol(argv[3]) : 650;
    if (max_len < min_len) max_len = min_len;

    Word *words = (Word *)malloc(count * sizeof(Word));
    int64_t *row = (int64_t *)malloc((max_len + 1) * sizeof(int64_t));
    if (!words || !row) return 1;

    int64_t state = 42;
    int64_t span = (int64_t)(max_len - min_len + 1);
    for (size_t k = 0; k < count; k++) {
        state = lcg_next(state);
        size_t wlen = min_len + (size_t)(state % span);
        unsigned char *buf = (unsigned char *)malloc(wlen);
        if (!buf) return 1;
        for (size_t i = 0; i < wlen; i++) {
            state = lcg_next(state);
            int64_t ch = state % 27;
            buf[i] = (unsigned char)(ch == 26 ? 32 : 97 + ch);
        }
        words[k].data = buf;
        words[k].len = wlen;
    }

    int64_t total = 0;
    int64_t min_d = 1000000000LL;
    size_t pairs = 0;
    for (size_t i = 0; i < count; i++) {
        for (size_t j = 0; j < count; j++) {
            if (i == j) continue;
            int64_t d = levenshtein(words[i].data, words[i].len,
                                    words[j].data, words[j].len, row);
            if (d < min_d) min_d = d;
            total += d;
            pairs++;
        }
    }
    printf("checksum=%lld pairs=%zu min=%lld\n",
           (long long)total, pairs, (long long)min_d);

    for (size_t k = 0; k < count; k++) free(words[k].data);
    free(words);
    free(row);
    return 0;
}
