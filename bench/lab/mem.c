/* Lab only: memcpy, memmove and memset from vector moves, linked into the musl build in place of the C library's. */
#include <immintrin.h>
#include <stddef.h>
#include <stdint.h>
#ifdef __AVX2__
typedef __m256i V;
#define W 32
#define LD(p) _mm256_loadu_si256((const V *)(p))
#define ST(p, v) _mm256_storeu_si256((V *)(p), v)
#define SET(c) _mm256_set1_epi8((char)(c))
#else
typedef __m128i V;
#define W 16
#define LD(p) _mm_loadu_si128((const V *)(p))
#define ST(p, v) _mm_storeu_si128((V *)(p), v)
#define SET(c) _mm_set1_epi8((char)(c))
#endif
typedef uint64_t __attribute__((may_alias, aligned(1))) u8b;
typedef uint32_t __attribute__((may_alias, aligned(1))) u4b;
typedef uint16_t __attribute__((may_alias, aligned(1))) u2b;

static inline void small(unsigned char *d, const unsigned char *s, size_t n) {
    if (n >= 16) {
        __m128i a = _mm_loadu_si128((const __m128i *)s), b = _mm_loadu_si128((const __m128i *)(s + n - 16));
        _mm_storeu_si128((__m128i *)d, a);
        _mm_storeu_si128((__m128i *)(d + n - 16), b);
    } else if (n >= 8) {
        uint64_t a = *(const u8b *)s, b = *(const u8b *)(s + n - 8);
        *(u8b *)d = a;
        *(u8b *)(d + n - 8) = b;
    } else if (n >= 4) {
        uint32_t a = *(const u4b *)s, b = *(const u4b *)(s + n - 4);
        *(u4b *)d = a;
        *(u4b *)(d + n - 4) = b;
    } else if (n >= 2) {
        uint16_t a = *(const u2b *)s, b = *(const u2b *)(s + n - 2);
        *(u2b *)d = a;
        *(u2b *)(d + n - 2) = b;
    } else if (n) {
        *d = *s;
    }
}

#ifndef ONLY_SET
void *memmove(void *dst, const void *src, size_t n) {
    unsigned char *d = dst;
    const unsigned char *s = src;
    if (n < W || n <= 32) {
        small(d, s, n);
        return dst;
    }
    if (n <= 2 * W) {
        V a = LD(s), b = LD(s + n - W);
        ST(d, a);
        ST(d + n - W, b);
        return dst;
    }
    if (n <= 4 * W) {
        V a = LD(s), b = LD(s + W), c = LD(s + n - 2 * W), e = LD(s + n - W);
        ST(d, a);
        ST(d + W, b);
        ST(d + n - 2 * W, c);
        ST(d + n - W, e);
        return dst;
    }
    if ((size_t)(d - s) >= n) {
#ifdef STR
        if (n >= STR && (size_t)(s - d) >= n && (((uintptr_t)d ^ (uintptr_t)s) & 15) == 0) {
            void *to = d;
            size_t words = n >> 3, rest = n & 7;
            __asm__ volatile("rep movsq" : "+D"(to), "+S"(s), "+c"(words) : : "memory");
            __asm__ volatile("rep movsb" : "+D"(to), "+S"(s), "+c"(rest) : : "memory");
            return dst;
        }
#endif
#ifdef BIG
        if (n >= BIG && (size_t)(s - d) >= n) {
            V first = LD(s), last = LD(s + n - W);
            size_t skip = W - ((uintptr_t)d & (W - 1)), words = (n - skip) >> 3;
            const unsigned char *from = s + skip;
            unsigned char *to = d + skip;
            __asm__ volatile("rep movsq" : "+D"(to), "+S"(from), "+c"(words) : : "memory");
            ST(d, first);
            ST(d + n - W, last);
            return dst;
        }
#endif
        V t0 = LD(s + n - 4 * W), t1 = LD(s + n - 3 * W), t2 = LD(s + n - 2 * W), t3 = LD(s + n - W);
        unsigned char *end = d + n - 4 * W;
        unsigned char *p = d;
        do {
            V a = LD(s), b = LD(s + W), c = LD(s + 2 * W), e = LD(s + 3 * W);
            ST(p, a);
            ST(p + W, b);
            ST(p + 2 * W, c);
            ST(p + 3 * W, e);
            p += 4 * W;
            s += 4 * W;
        } while (p < end);
        ST(end, t0);
        ST(end + W, t1);
        ST(end + 2 * W, t2);
        ST(end + 3 * W, t3);
    } else {
        V t0 = LD(s), t1 = LD(s + W), t2 = LD(s + 2 * W), t3 = LD(s + 3 * W);
        size_t k = n;
        do {
            V a = LD(s + k - W), b = LD(s + k - 2 * W), c = LD(s + k - 3 * W), e = LD(s + k - 4 * W);
            ST(d + k - W, a);
            ST(d + k - 2 * W, b);
            ST(d + k - 3 * W, c);
            ST(d + k - 4 * W, e);
            k -= 4 * W;
        } while (k > 4 * W);
        ST(d, t0);
        ST(d + W, t1);
        ST(d + 2 * W, t2);
        ST(d + 3 * W, t3);
    }
    return dst;
}

void *memcpy(void *dst, const void *src, size_t n) __attribute__((alias("memmove")));
#endif

#ifndef ONLY_COPY
void *memset(void *dst, int c, size_t n) {
    unsigned char *d = dst;
    if (n < 16) {
        uint64_t v = 0x0101010101010101ull * (unsigned char)c;
        if (n >= 8) {
            *(u8b *)d = v;
            *(u8b *)(d + n - 8) = v;
        } else if (n >= 4) {
            *(u4b *)d = (uint32_t)v;
            *(u4b *)(d + n - 4) = (uint32_t)v;
        } else if (n >= 2) {
            *(u2b *)d = (uint16_t)v;
            *(u2b *)(d + n - 2) = (uint16_t)v;
        } else if (n) {
            *d = (unsigned char)c;
        }
        return dst;
    }
    if (n <= 32) {
        __m128i v = _mm_set1_epi8((char)c);
        _mm_storeu_si128((__m128i *)d, v);
        _mm_storeu_si128((__m128i *)(d + n - 16), v);
        return dst;
    }
    V v = SET(c);
    size_t i = 0;
#ifdef STR
    if (n >= STR) {
        uint64_t word = 0x0101010101010101ull * (unsigned char)c;
        size_t words = n >> 3;
        void *to = d;
        __asm__ volatile("rep stosq" : "+D"(to), "+c"(words) : "a"(word) : "memory");
        ST(d + n - W, v);
        return dst;
    }
#endif
#ifdef BIG
    if (n >= BIG) {
        uint64_t word = 0x0101010101010101ull * (unsigned char)c;
        size_t skip = W - ((uintptr_t)d & (W - 1)), words = (n - skip) >> 3;
        unsigned char *to = d + skip;
        ST(d, v);
        __asm__ volatile("rep stosq" : "+D"(to), "+c"(words) : "a"(word) : "memory");
        ST(d + n - W, v);
        return dst;
    }
#endif
    for (; i + W < n; i += W)
        ST(d + i, v);
    ST(d + n - W, v);
    return dst;
}
#endif
