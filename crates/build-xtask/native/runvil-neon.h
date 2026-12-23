// Apple Silicon b4938 uses four FP16 accumulators per dot. Reuse both
// operands across 2x2 tiles without changing any lane's FMA order.
#include <arm_neon.h>

static inline float runvil_fold_neon(const float16x8_t *s) {
    const float16x8_t sum = vaddq_f16(vaddq_f16(s[0], s[2]), vaddq_f16(s[1], s[3]));
    return vaddvq_f32(vaddq_f32(vcvt_f32_f16(vget_low_f16(sum)),
                                 vcvt_f32_f16(vget_high_f16(sum))));
}

static void runvil_tile(const char *x, size_t dx, const char *y, size_t dy,
                        float *out, size_t dz, size_t n) {
    for (int block = 0; block < 4; block += 2) {
        float16x8_t sums[2][2][4] = {0};
        for (size_t k = 0; k < n * sizeof(float16_t); k += 64) {
            for (int i = 0; i < 4; ++i) {
                const char *col = y + k + 16*i;
                const float16x8_t b0 = vld1q_f16((const float16_t *)col);
                const float16x8_t b1 = vld1q_f16((const float16_t *)(col + dy));
                for (int r = 0; r < 2; ++r) {
                    const char *row = x + (block + r)*dx + k + 16*i;
                    const float16x8_t a = vld1q_f16((const float16_t *)row);
                    sums[r][0][i] = vfmaq_f16(sums[r][0][i], a, b0);
                    sums[r][1][i] = vfmaq_f16(sums[r][1][i], a, b1);
                }
            }
        }
        for (int c = 0; c < 2; ++c) {
            float *dst = (float *)((char *)out + c*dz);
            for (int r = 0; r < 2; ++r) {
                dst[block + r] = runvil_fold_neon(sums[r][c]);
            }
        }
    }
}
