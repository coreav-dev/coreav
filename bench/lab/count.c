/* Counts memcpy, memmove and memset calls by return address and size, and does the work itself. */
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <fcntl.h>
#include <unistd.h>
#define SLOTS (1u << 18)
struct slot { uintptr_t from; uint64_t what, calls; };
static struct slot table[SLOTS];
static volatile int lock;
static uint64_t lost;
static void note(uintptr_t from, uint64_t kind, const void *d, const void *s, uint64_t n) {
    uint64_t what = kind << 56 | ((uintptr_t)s & 63) << 50 | ((uintptr_t)d & 63) << 44 | n;
    uint32_t h = (uint32_t)(((from * 0x9e3779b97f4a7c15ull) ^ (what * 0xc2b2ae3d27d4eb4full)) >> 40);
    while (__atomic_exchange_n(&lock, 1, __ATOMIC_ACQUIRE)) __builtin_ia32_pause();
    for (uint32_t i = 0; ; i++) {
        struct slot *s = &table[(h + i) & (SLOTS - 1)];
        if (i == 4096) { lost++; break; }
        if (s->calls && (s->from != from || s->what != what)) continue;
        s->from = from; s->what = what; s->calls++;
        break;
    }
    __atomic_store_n(&lock, 0, __ATOMIC_RELEASE);
}
static void forward(void *d, const void *s, size_t n) {
    size_t w = n >> 3; n &= 7;
    __asm__ volatile("rep movsq" : "+D"(d), "+S"(s), "+c"(w) : : "memory");
    __asm__ volatile("rep movsb" : "+D"(d), "+S"(s), "+c"(n) : : "memory");
}
__attribute__((noinline)) void *memcpy(void *d, const void *s, size_t n) {
    note((uintptr_t)__builtin_return_address(0), 1, d, s, n);
    forward(d, s, n);
    return d;
}
__attribute__((noinline)) void *memmove(void *d, const void *s, size_t n) {
    note((uintptr_t)__builtin_return_address(0), 2, d, s, n);
    if ((uintptr_t)d - (uintptr_t)s >= n) { forward(d, s, n); return d; }
    unsigned char *a = d; const unsigned char *b = s;
    while (n--) a[n] = b[n];
    return d;
}
__attribute__((noinline)) void *memset(void *d, int v, size_t n) {
    note((uintptr_t)__builtin_return_address(0), 3, d, 0, n);
    void *p = d;
    __asm__ volatile("rep stosb" : "+D"(p), "+c"(n) : "a"(v) : "memory");
    return d;
}
__attribute__((destructor)) static void dump(void) {
    static struct slot kept[SLOTS]; static char b[4096];
    const char *path = getenv("COPY_OUT");
    if (!path) return;
    int f = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644), m = open("/proc/self/maps", O_RDONLY);
    if (f < 0 || m < 0) _exit(9);
    uint64_t n = 0, head[2];
    for (uint32_t i = 0; i < SLOTS; i++) if (table[i].calls) { kept[n].from = table[i].from; kept[n].what = table[i].what; kept[n].calls = table[i].calls; n++; }
    head[0] = n; head[1] = lost;
    if (write(f, head, 16) != 16) _exit(9);
    for (size_t at = 0, all = n * sizeof *kept; at < all; ) { ssize_t w = write(f, (char *)kept + at, all - at); if (w <= 0) _exit(9); at += w; }
    for (ssize_t r; (r = read(m, b, sizeof b)) > 0; ) if (write(f, b, r) != r) _exit(9);
    close(f);
}
