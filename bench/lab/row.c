/* Lab only: what copying a picture row by row costs with each routine, by row length and alignment. row SECONDS */
#include <immintrin.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
typedef void copy(unsigned char *, const unsigned char *, size_t);
static void words(unsigned char *d, const unsigned char *s, size_t n) { /* the C library's way */
    size_t w = n >> 3, b = n & 7;
    __asm__ volatile("rep movsq" : "+D"(d), "+S"(s), "+c"(w) : : "memory");
    __asm__ volatile("rep movsb" : "+D"(d), "+S"(s), "+c"(b) : : "memory");
}
static void bytes(unsigned char *d, const unsigned char *s, size_t n) {
    __asm__ volatile("rep movsb" : "+D"(d), "+S"(s), "+c"(n) : : "memory");
}
static void sse2(unsigned char *d, const unsigned char *s, size_t n) {
    unsigned char *e = d + n - 64;
    __m128i t0 = _mm_loadu_si128((void *)(s + n - 64)), t1 = _mm_loadu_si128((void *)(s + n - 48)), t2 = _mm_loadu_si128((void *)(s + n - 32)), t3 = _mm_loadu_si128((void *)(s + n - 16));
    unsigned char *p = d;
    do {
        __m128i a = _mm_loadu_si128((void *)s), b = _mm_loadu_si128((void *)(s + 16)), c = _mm_loadu_si128((void *)(s + 32)), f = _mm_loadu_si128((void *)(s + 48));
        _mm_storeu_si128((void *)p, a); _mm_storeu_si128((void *)(p + 16), b); _mm_storeu_si128((void *)(p + 32), c); _mm_storeu_si128((void *)(p + 48), f);
        p += 64; s += 64;
    } while (p < e);
    _mm_storeu_si128((void *)e, t0); _mm_storeu_si128((void *)(e + 16), t1); _mm_storeu_si128((void *)(e + 32), t2); _mm_storeu_si128((void *)(e + 48), t3);
}
__attribute__((target("avx2"))) static void avx2(unsigned char *d, const unsigned char *s, size_t n) {
    unsigned char *e = d + n - 64;
    __m256i t0 = _mm256_loadu_si256((void *)(s + n - 64)), t1 = _mm256_loadu_si256((void *)(s + n - 32));
    unsigned char *p = d;
    do {
        __m256i a = _mm256_loadu_si256((void *)s), b = _mm256_loadu_si256((void *)(s + 32));
        _mm256_storeu_si256((void *)p, a); _mm256_storeu_si256((void *)(p + 32), b);
        p += 64; s += 64;
    } while (p < e);
    _mm256_storeu_si256((void *)e, t0); _mm256_storeu_si256((void *)(e + 32), t1);
}
static void headed(unsigned char *d, const unsigned char *s, size_t n) { /* string words after an aligned start */
    __m128i a = _mm_loadu_si128((void *)s), b = _mm_loadu_si128((void *)(s + 16)), c = _mm_loadu_si128((void *)(s + 32)), f = _mm_loadu_si128((void *)(s + 48));
    __m128i z = _mm_loadu_si128((void *)(s + n - 16));
    size_t skip = 64 - ((uintptr_t)d & 63), w = (n - skip) >> 3;
    unsigned char *to = d + skip; const unsigned char *from = s + skip;
    __asm__ volatile("rep movsq" : "+D"(to), "+S"(from), "+c"(w) : : "memory");
    _mm_storeu_si128((void *)d, a); _mm_storeu_si128((void *)(d + 16), b); _mm_storeu_si128((void *)(d + 32), c); _mm_storeu_si128((void *)(d + 48), f);
    _mm_storeu_si128((void *)(d + n - 16), z);
}
static copy *const F[] = {words, sse2, avx2, bytes, headed};
static const char *const N[] = {"words", "sse2", "avx2", "bytes", "headed"};
static double now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec + t.tv_nsec * 1e-9; }
int main(int c, char **v) {
    double each = c > 1 ? atof(v[1]) : .02;
    enum { FRAME = 3 << 20, RING = 10 };
    static const size_t rows[] = {128, 184, 256, 320, 512, 640, 768, 960, 1280, 1920, 3840, 16384, 65536, 1 << 20};
    static const int at[][2] = {{0, 0}, {32, 32}, {16, 16}, {0, 16}, {16, 0}, {8, 8}, {0, 1}, {5, 0}, {3, 9}};
    unsigned char *from = aligned_alloc(4096, (size_t)FRAME * RING + 4096), *to = aligned_alloc(4096, (size_t)FRAME * RING + 4096);
    memset(from, 3, (size_t)FRAME * RING + 4096); memset(to, 5, (size_t)FRAME * RING + 4096);
    for (int ring = 0; ring < 2; ring++) for (size_t r = 0; r < sizeof rows / sizeof *rows; r++) for (size_t k = 0; k < sizeof at / sizeof *at; k++) {
        size_t n = rows[r], total = ring ? (size_t)FRAME * RING : n * (16384 / n + 1), step = ring ? (n + 63) & ~(size_t)63 : n, count = ring ? FRAME / step - 1 : 16384 / n + 1;
        double best[5]; for (int f = 0; f < 5; f++) best[f] = 1e9;
        for (int again = 0; again < 9; again++) for (int f = 0; f < 5; f++) {
            size_t done = 0; double start = now(), end; int frame = 0;
            do {
                for (int turn = 0; turn < (ring ? 1 : 32); turn++) {
                    size_t o = ring ? (size_t)frame * FRAME : 0;
                    for (size_t y = 0; y < count; y++) F[f](to + o + y * step + at[k][0], from + o + y * step + at[k][1], n);
                    done += count * n; frame = (frame + 1) % RING;
                }
                end = now();
            } while (end - start < each / 9);
            double t = (end - start) / done * 1e9; if (t < best[f]) best[f] = t;
        }
        printf("%s %zu %d %d", ring ? "picture" : "cached", n, at[k][0], at[k][1]);
        for (int f = 0; f < 5; f++) printf(" %s %.4f", N[f], best[f]);
        printf("\n"); (void)total;
    }
}
