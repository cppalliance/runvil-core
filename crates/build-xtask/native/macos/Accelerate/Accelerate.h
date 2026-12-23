// Declarations for the Accelerate functions referenced by b4938 on arm64.
// The cross build links these against the release's existing vDSP imports.
#pragma once
#ifdef __cplusplus
extern "C" {
#endif

typedef long vDSP_Stride;
typedef unsigned long vDSP_Length;

typedef void runvil_binary_op(const float *, vDSP_Stride, const float *, vDSP_Stride,
                       float *, vDSP_Stride, vDSP_Length);
extern runvil_binary_op vDSP_vadd, vDSP_vsub, vDSP_vmul, vDSP_vdiv;
typedef void runvil_scalar_op(const float *, vDSP_Stride, const float *, float *, vDSP_Stride, vDSP_Length);
extern runvil_scalar_op vDSP_vsmul, vDSP_vsadd;
typedef void runvil_reduce_op(const float *, vDSP_Stride, float *, vDSP_Length);
extern runvil_reduce_op vDSP_sve, vDSP_measqv, vDSP_maxv;
void vDSP_vsmsa(const float *, vDSP_Stride, const float *, const float *,
                float *, vDSP_Stride, vDSP_Length);

#ifdef __cplusplus
}
#endif
