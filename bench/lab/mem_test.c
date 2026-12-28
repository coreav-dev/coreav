#include <stdio.h>
#include <stdlib.h>
#include <stddef.h>
void *memmove(void *, const void *, size_t);
void *memcpy(void *, const void *, size_t);
void *memset(void *, int, size_t);
static unsigned char a[4096], b[4096];
int main(void) {
    for (int n = 0; n < 700; n++)
        for (int so = 1000; so < 1033; so += 7)
            for (int d = -300; d <= 300; d += (d > -70 && d < 70) ? 1 : 23) {
                for (int i = 0; i < 4096; i++) a[i] = b[i] = (unsigned char)(i * 31 + (i >> 8) * 7);
                static unsigned char t[4096];
                for (int i = 0; i < n; i++) t[i] = b[so + i];
                for (int i = 0; i < n; i++) b[so + d + i] = t[i];
                if (memmove(a + so + d, a + so, n) != a + so + d) return 1;
                for (int i = 0; i < 4096; i++) if (a[i] != b[i]) { printf("move n=%d d=%d at %d\n", n, d, i); return 1; }
            }
    for (int n = 0; n < 900; n++)
        for (int o = 0; o < 40; o++) {
            for (int i = 0; i < 4096; i++) a[i] = b[i] = (unsigned char)i;
            memset(a + 100 + o, 0x1a7, n);
            memcpy(a + 2000 + o, a + 1000, n);
            for (int i = 0; i < n; i++) b[100 + o + i] = 0xa7;
            for (int i = 0; i < n; i++) b[2000 + o + i] = b[1000 + i];
            for (int i = 0; i < 4096; i++) if (a[i] != b[i]) { printf("set/copy n=%d at %d\n", n, i); return 1; }
        }
    puts("mem ok");
    return 0;
}
