// Compare the NEON tile with b4938's Apple Silicon dot product under QEMU.
// See crates-speech/runvil-speech-assets/native/macos-aarch64-metal/README.md for the reference.
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#ifdef CHECK_MACHO
extern void runvil_tile(const char *, size_t, const char *, size_t, float *, size_t, size_t);
#else
#include "runvil-neon.h"
#endif

extern void stock(int, float *, size_t, const void *, size_t, const void *, size_t, int);

int main(void) {
    const int widths[] = {32, 64, 128, 384, 512, 768, 1024, 1280, 1536, 2048, 3072, 5120};
    uint16_t inputs[6][5121];
    uint32_t seed = 7;
    for (int trial = 0; trial < 32; ++trial) {
        for (int i = 0; i < 6; ++i) {
            for (int j = 0; j < 5121; ++j) {
                seed = 1664525u * seed + 1013904223u;
                inputs[i][j] = (seed >> 16) & 0xbfff;
            }
        }
        for (size_t i = 0; i < sizeof(widths)/sizeof(*widths); ++i) {
            const int n = widths[i];
            float ref[2][5] = {0}, got[2][5] = {0};
            for (int c = 0; c < 2; ++c) {
                for (int r = 0; r < 4; ++r) {
                    stock(n, &ref[c][r], 0, inputs[r], 0, inputs[c + 4], 0, 1);
                }
            }
            runvil_tile((const char *)inputs, sizeof(inputs[0]),
                        (const char *)&inputs[4], sizeof(inputs[0]),
                        &got[0][0], sizeof(got[0]), n);
            if (memcmp(ref, got, sizeof(ref))) {
                fprintf(stderr, "NEON mismatch at width %d, trial %d\n", n, trial);
                return 1;
            }
        }
    }
    return 0;
}
