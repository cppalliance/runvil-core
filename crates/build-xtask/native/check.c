// Compare the complete threaded mul_mat graph with b4938's unmodified
// per-output dot product, including odd tails and broadcast boundaries.
#include "ggml-cpu.h"
#include <stdio.h>
#include <string.h>
#include <time.h>

// On a busy host, process CPU time excludes scheduling delays. Keep
// the default build on the same wall clock across platforms.
static int64_t benchmark_us(void) {
#ifdef RUNVIL_BENCH_PROCESS_CPU
    struct timespec ts;
    if (clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &ts) != 0) {
        perror("clock_gettime");
        return -1;
    }
    return ts.tv_sec * INT64_C(1000000) + ts.tv_nsec / 1000;
#else
    return ggml_time_us();
#endif
}

static void fill(struct ggml_tensor *t, uint32_t seed) {
    ggml_fp16_t *p = t->data;
    for (int64_t i = 0; i < ggml_nelements(t); ++i) {
        seed = 1664525u * seed + 1013904223u;
        // Mixed signs and scales, including subnormals, excluding NaNs and infinities.
        p[i] = (seed >> 16) & 0xbfff;
    }
}

static int measure(int n, int rows, int cols, int threads, int repeats, bool padded) {
    struct ggml_context *ctx = ggml_init((struct ggml_init_params){.mem_size = 16 << 20});
    // Different, unaligned byte strides expose swapped row and column
    // arguments that would be indistinguishable on contiguous inputs.
    const int dx = n + (padded ? 1 : 0);
    const int dy = n + (padded ? 3 : 0);
    struct ggml_tensor *a = ggml_new_tensor_2d(ctx, GGML_TYPE_F16, dx, rows);
    struct ggml_tensor *b = ggml_new_tensor_3d(ctx, GGML_TYPE_F16, dy, cols, 3);
    fill(a, 1);
    fill(b, 7);
    if (padded) {
        a = ggml_view_2d(ctx, a, n, rows, a->nb[1], 0);
        b = ggml_view_3d(ctx, b, n, cols, 3, b->nb[1], b->nb[2], 0);
    }
    struct ggml_tensor *out = ggml_mul_mat(ctx, a, b);
    struct ggml_cgraph *graph = ggml_new_graph(ctx);
    ggml_build_forward_expand(graph, out);
    if (ggml_graph_compute_with_ctx(ctx, graph, threads) != GGML_STATUS_SUCCESS) {
        return 1;
    }

    // Time only warmed graph execution. Keep the reference check outside it.
    if (repeats) {
        const int64_t start = benchmark_us();
        if (start < 0) {
            return 1;
        }
        for (int i = 0; i < repeats; ++i) {
            if (ggml_graph_compute_with_ctx(ctx, graph, threads) != GGML_STATUS_SUCCESS) {
                return 1;
            }
        }
        const int64_t end = benchmark_us();
        if (end < start) {
            return 1;
        }
        const int64_t elapsed = end - start;
        printf("%d,%.3f\n", n, 1000.0 * elapsed / (repeats * ggml_nelements(out)));
    }

    // Windows exports the type traits but not the underlying dot product.
    const ggml_vec_dot_t dot = ggml_get_type_traits_cpu(GGML_TYPE_F16)->vec_dot;
    for (int c = 0; c < cols * 3; ++c) {
        for (int r = 0; r < rows; ++r) {
            float ref;
            dot(n, &ref, 0, (ggml_fp16_t *)a->data + r*dx, 0,
                (ggml_fp16_t *)b->data + c*dy, 0, 1);
            const float *got = (float *)out->data + c*rows + r;
            if (memcmp(&ref, got, sizeof(ref)) != 0) {
                fprintf(stderr, "width %d, row %d, column %d: expected %a, got %a\n",
                        n, r, c, ref, *got);
                return 1;
            }
        }
    }
    ggml_free(ctx);
    return 0;
}

static int check(int n, int rows, int cols, int threads) {
    return measure(n, rows, cols, threads, 0, false) ||
           measure(n, rows, cols, threads, 0, true);
}

int main(int argc, char **argv) {
    ggml_time_init();
    ggml_cpu_init();
    if (argc == 2 && strcmp(argv[1], "--bench") == 0) {
        // One thread isolates the matrix kernel from worker scheduling.
        puts("width,ns_per_output");
        return measure(384, 384, 32, 1, 64, false) || measure(512, 384, 32, 1, 48, false) ||
               measure(768, 384, 32, 1, 32, false) || measure(1536, 384, 32, 1, 16, false) ||
               measure(3072, 384, 32, 1, 8, false);
    }
    if (argc != 1) {
        fprintf(stderr, "Usage: check [--bench]\n");
        return 1;
    }
    // Exercise one and several 32-element groups, full encoder tiles,
    // odd row/column tails, broadcast boundaries and the scalar fallback.
    return check(32, 4, 2, 1) || check(96, 8, 5, 1) || check(384, 64, 17, 3) ||
           check(512, 32, 16, 1) || check(512, 33, 31, 4) || check(768, 32, 16, 4) ||
           // Check both sides of the AVX2 block boundary, including a
           // final block with just one group and a single leftover column.
           check(1504, 8, 5, 2) || check(1536, 16, 16, 1) || check(1568, 8, 5, 2) ||
           check(3072, 16, 8, 2) || check(5120, 8, 4, 1) ||
           check(65, 17, 3, 1);
}
