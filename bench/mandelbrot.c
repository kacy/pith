/* mandelbrot: n x n Mandelbrot set as a binary PBM on stdout, 50 iterations.
 * Plain single-threaded reference. usage: mandelbrot <n> */
#include <stdio.h>
#include <stdlib.h>

int main(int argc, char **argv) {
    int n = argc > 1 ? atoi(argv[1]) : 200;
    size_t row = (n + 7) / 8, len = 0;
    unsigned char *out = malloc(row * n);
    for (int y = 0; y < n; y++) {
        double ci = 2.0 * y / n - 1.0;
        int bits = 0;
        for (int x = 0; x < n; x++) {
            double cr = 2.0 * x / n - 1.5;
            double zr = 0.0, zi = 0.0, tr = 0.0, ti = 0.0;
            int i = 0;
            while (i < 50 && tr + ti <= 4.0) {
                zi = 2.0 * zr * zi + ci;
                zr = tr - ti + cr;
                tr = zr * zr;
                ti = zi * zi;
                i++;
            }
            bits = bits * 2 + (tr + ti <= 4.0 ? 1 : 0);
            if (x % 8 == 7) {
                out[len++] = bits;
                bits = 0;
            }
        }
        if (n % 8 != 0) out[len++] = bits << (8 - n % 8);
    }
    printf("P4\n%d %d\n", n, n);
    fwrite(out, 1, len, stdout);
    free(out);
    return 0;
}
