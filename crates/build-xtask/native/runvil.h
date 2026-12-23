#if defined(__aarch64__) && defined(__ARM_FEATURE_FP16_VECTOR_ARITHMETIC)
#include "runvil-neon.h"
#else
#include <immintrin.h>

#if defined(_MSC_VER) && !defined(__clang__)
#include <intrin.h>
// The AVX-512F entry point lives in a separate object. Keep this file at AVX2.
static bool runvil_has_avx512(void) {
    int regs[4];
    __cpuid(regs, 0);
    if (regs[0] < 7) return false;
    __cpuidex(regs, 1, 0);
    if (!(regs[2] & (1 << 27))) return false; // OSXSAVE
    if ((_xgetbv(0) & 0xe6) != 0xe6) return false; // XMM, YMM, opmask and ZMM state
    __cpuidex(regs, 7, 0);
    return (regs[1] & (1 << 16)) != 0; // AVX-512F
}
#else
#define RUNVIL_WIDE __attribute__((target("avx512f")))
static bool runvil_has_avx512(void) {
    return __builtin_cpu_supports("avx512f");
}
#endif

// Written once under ggml_cpu_init's lock before launching workers.
static bool runvil_use_avx512;
static void runvil_init_x86(void) {
    const char *cap = getenv("RUNVIL_WHISPER_DISABLE_AVX512");
    runvil_use_avx512 = runvil_has_avx512() && !(cap && strcmp(cap, "1") == 0);
}

#if defined(_MSC_VER) && !defined(__clang__)
static inline float runvil_fold(__m256 sum) {
    __m128 t = _mm_add_ps(_mm256_castps256_ps128(sum), _mm256_extractf128_ps(sum, 1));
    t = _mm_hadd_ps(t, t);
    return _mm_cvtss_f32(_mm_hadd_ps(t, t));
}
#endif

static inline __m256 runvil_load8(const char *src) {
    return _mm256_cvtph_ps(_mm_loadu_si128((const __m128i *)src));
}

#if defined(_MSC_VER) && !defined(__clang__)
// MSVC spills all 16 accumulators of the 2x2 loop on every iteration.
// Process one of the four independent AVX2 vectors per pass. The eight
// sums for a 4x2 tile fit alongside the six inputs in 16 YMM registers.
static void runvil_tile_avx2(const char *x, size_t dx, const char *y, size_t dy,
                              float *out, size_t dz, size_t n) {
    __m256 sums[4][4][2];
    for (size_t i = 0; i < 4; ++i) {
        __m256 s00 = _mm256_setzero_ps(), s01 = _mm256_setzero_ps();
        __m256 s10 = _mm256_setzero_ps(), s11 = _mm256_setzero_ps();
        __m256 s20 = _mm256_setzero_ps(), s21 = _mm256_setzero_ps();
        __m256 s30 = _mm256_setzero_ps(), s31 = _mm256_setzero_ps();
        for (size_t k = 16*i; k < n * 2; k += 64) {
            const __m256 b0 = runvil_load8(y + k);
            const __m256 b1 = runvil_load8(y + dy + k);
            const __m256 a0 = runvil_load8(x + k);
            const __m256 a1 = runvil_load8(x + dx + k);
            const __m256 a2 = runvil_load8(x + 2*dx + k);
            const __m256 a3 = runvil_load8(x + 3*dx + k);
            s00 = _mm256_fmadd_ps(a0, b0, s00);
            s01 = _mm256_fmadd_ps(a0, b1, s01);
            s10 = _mm256_fmadd_ps(a1, b0, s10);
            s11 = _mm256_fmadd_ps(a1, b1, s11);
            s20 = _mm256_fmadd_ps(a2, b0, s20);
            s21 = _mm256_fmadd_ps(a2, b1, s21);
            s30 = _mm256_fmadd_ps(a3, b0, s30);
            s31 = _mm256_fmadd_ps(a3, b1, s31);
        }
        sums[i][0][0] = s00;
        sums[i][0][1] = s01;
        sums[i][1][0] = s10;
        sums[i][1][1] = s11;
        sums[i][2][0] = s20;
        sums[i][2][1] = s21;
        sums[i][3][0] = s30;
        sums[i][3][1] = s31;
    }
    for (int c = 0; c < 2; ++c) {
        float *dst = (float *)((char *)out + c*dz);
        for (int r = 0; r < 4; ++r) {
            dst[r] = runvil_fold(_mm256_add_ps(
                _mm256_add_ps(sums[0][r][c], sums[2][r][c]),
                _mm256_add_ps(sums[1][r][c], sums[3][r][c])));
        }
    }
}

// See runvil-avx512.asm for the Windows x64 calling convention and register map.
extern void runvil_tile_avx512(const char *x, size_t dx, const char *y, size_t dy,
                               float *out, size_t dz, size_t n);
#else
static inline __m128 runvil_halves(__m256 sum) {
    return _mm_add_ps(_mm256_castps256_ps128(sum), _mm256_extractf128_ps(sum, 1));
}

// The two horizontal adds reduce adjacent pairs in the same order as
// b4938. Combining independent rows saves shuffles and scalar stores.
static inline __m128 runvil_rows(__m128 a, __m128 b, __m128 c, __m128 d) {
    return _mm_hadd_ps(_mm_hadd_ps(a, b), _mm_hadd_ps(c, d));
}

// Eight independent sums leave room for all six inputs in the 16 YMM
// registers. Each pass visits one quarter of each 32-element group.
// Limit the six input streams to 9 KiB to leave L1 space for a
// second worker on the same physical core.
static void runvil_tile_avx2(const char *x, size_t dx, const char *y, size_t dy,
                             float *out, size_t dz, size_t n) {
    __m256 sums[4][4][2];
    const size_t block = 768 * sizeof(ggml_fp16_t);
    for (size_t start = 0; start < n * 2; start += block) {
        const size_t end = MIN(start + block, n * 2);
        for (int i = 0; i < 4; ++i) {
            __m256 acc[4][2];
            for (int r = 0; r < 4; ++r) {
                acc[r][0] = start ? sums[i][r][0] : _mm256_setzero_ps();
                acc[r][1] = start ? sums[i][r][1] : _mm256_setzero_ps();
            }
            for (size_t k = start + 16*i; k < end; k += 64) {
                const __m256 b0 = runvil_load8(y + k);
                const __m256 b1 = runvil_load8(y + dy + k);
                const __m256 a[4] = {
                    runvil_load8(x + k), runvil_load8(x + dx + k),
                    runvil_load8(x + 2*dx + k), runvil_load8(x + 3*dx + k),
                };
                for (int r = 0; r < 4; ++r) {
                    acc[r][0] = _mm256_fmadd_ps(a[r], b0, acc[r][0]);
                    acc[r][1] = _mm256_fmadd_ps(a[r], b1, acc[r][1]);
                }
            }
            memcpy(sums[i], acc, sizeof(acc));
        }
    }
    // Keep the original (0 + 2) + (1 + 3) order for each dot product.
    for (int c = 0; c < 2; ++c) {
        __m128 rows[4];
        for (int r = 0; r < 4; ++r) {
            rows[r] = runvil_halves(_mm256_add_ps(
                _mm256_add_ps(sums[0][r][c], sums[2][r][c]),
                _mm256_add_ps(sums[1][r][c], sums[3][r][c])));
        }
        float *dst = (float *)((char *)out + c*dz);
        _mm_storeu_ps(dst, runvil_rows(rows[0], rows[1], rows[2], rows[3]));
    }
}

// Keep b4938's AVX2 FMA lanes and reduction order. Each ZMM holds two
// adjacent AVX2 vectors. Combine vectors (0+2) and (1+3) before folding.
RUNVIL_WIDE
static inline __m128 runvil_reduce(__m512 a, __m512 b) {
    const __m512 pair = _mm512_add_ps(a, b);
    const __m256 high = _mm256_castpd_ps(_mm512_extractf64x4_pd(_mm512_castps_pd(pair), 1));
    const __m256 sum = _mm256_add_ps(_mm512_castps512_ps256(pair), high);
    return runvil_halves(sum);
}

// Keep the 16 sums in four separate groups. GCC materializes a single
// 1 KiB accumulator array on the stack before the horizontal reduction.
typedef struct { __m512 rows[4]; } runvil_column;

RUNVIL_WIDE
static inline __m512 runvil_load16(const char *src) {
    return _mm512_cvtph_ps(_mm256_loadu_si256((const __m256i *)src));
}

RUNVIL_WIDE
static inline void runvil_accumulate(const char *x, size_t dx, const char *y, size_t dy,
                                     runvil_column *left, runvil_column *right) {
    const __m512 b0 = runvil_load16(y);
    const __m512 b1 = runvil_load16(y + dy);
    for (int r = 0; r < 4; ++r) {
        const __m512 a = runvil_load16(x + r*dx);
        left->rows[r] = _mm512_fmadd_ps(a, b0, left->rows[r]);
        right->rows[r] = _mm512_fmadd_ps(a, b1, right->rows[r]);
    }
}

RUNVIL_WIDE
static inline __m128 runvil_finish(const runvil_column *lo, const runvil_column *hi) {
    // Constant indices keep GCC from spilling the columns to index them.
    return runvil_rows(runvil_reduce(lo->rows[0], hi->rows[0]),
                       runvil_reduce(lo->rows[1], hi->rows[1]),
                       runvil_reduce(lo->rows[2], hi->rows[2]),
                       runvil_reduce(lo->rows[3], hi->rows[3]));
}

RUNVIL_WIDE
static void runvil_tile_avx512(const char *x, size_t dx, const char *y, size_t dy,
                              float *out, size_t dz, size_t n) {
    runvil_column lo0 = {0}, lo1 = {0}, hi0 = {0}, hi1 = {0};
    for (size_t k = 0; k < n * 2; k += 64) {
        runvil_accumulate(x + k, dx, y + k, dy, &lo0, &lo1);
        runvil_accumulate(x + k + 32, dx, y + k + 32, dy, &hi0, &hi1);
    }
    _mm_storeu_ps(out, runvil_finish(&lo0, &hi0));
    _mm_storeu_ps((float *)((char *)out + dz), runvil_finish(&lo1, &hi1));
}
#endif

#define runvil_tile (runvil_use_avx512 ? runvil_tile_avx512 : runvil_tile_avx2)
#endif
