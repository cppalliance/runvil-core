; Windows x64 leaf function. Only volatile registers are used.
; RCX = first row, RDX = row stride, R8 = first column, R9 = column stride.
; Stack arguments at entry: output (+40), output column stride (+48), n (+56).
; Inputs are FP16, output is FP32, strides are bytes. n is a multiple of 32.
;
; Keep the instruction set within AVX-512F plus the AVX2 baseline. Each
; register holds two of the original four AVX2 FMA chains. ZMM16-23 are
; elements 0-15 of each group, ZMM24-31 are elements 16-31. Within each
; bank, the first four sums belong to column 0 and the rest to column 1.

accumulate MACRO offsetBytes, a0, a1, a2, a3, b0, b1, b2, b3
    vcvtph2ps zmm0, YMMWORD PTR [r8+offsetBytes]
    vcvtph2ps zmm1, YMMWORD PTR [r8+r9+offsetBytes]
    vcvtph2ps zmm2, YMMWORD PTR [rcx+offsetBytes]
    vcvtph2ps zmm3, YMMWORD PTR [rcx+rdx+offsetBytes]
    vcvtph2ps zmm4, YMMWORD PTR [rcx+rdx*2+offsetBytes]
    vcvtph2ps zmm5, YMMWORD PTR [rcx+r10+offsetBytes]
    vfmadd231ps a0, zmm2, zmm0
    vfmadd231ps b0, zmm2, zmm1
    vfmadd231ps a1, zmm3, zmm0
    vfmadd231ps b1, zmm3, zmm1
    vfmadd231ps a2, zmm4, zmm0
    vfmadd231ps b2, zmm4, zmm1
    vfmadd231ps a3, zmm5, zmm0
    vfmadd231ps b3, zmm5, zmm1
ENDM

; Preserve the b4938 reduction tree: (0+2)+(1+3), then high and low
; halves, then adjacent pairs. Fold four independent rows together.
foldRow MACRO lo, hi, dest
    vaddps zmm4, lo, hi
    vextractf64x4 ymm5, zmm4, 1
    vaddps ymm4, ymm4, ymm5
    vextractf128 xmm5, ymm4, 1
    vaddps dest, xmm4, xmm5
ENDM

storeColumn MACRO lo0, lo1, lo2, lo3, hi0, hi1, hi2, hi3
    foldRow lo0, hi0, xmm0
    foldRow lo1, hi1, xmm1
    foldRow lo2, hi2, xmm2
    foldRow lo3, hi3, xmm3
    vhaddps xmm0, xmm0, xmm1
    vhaddps xmm2, xmm2, xmm3
    vhaddps xmm0, xmm0, xmm2
    vmovups XMMWORD PTR [rax], xmm0
ENDM

.code
runvil_tile_avx512 PROC
    lea r10, [rdx+rdx*2]
    mov r11, QWORD PTR [rsp+56]
    FOR regName, <zmm16,zmm17,zmm18,zmm19,zmm20,zmm21,zmm22,zmm23,zmm24,zmm25,zmm26,zmm27,zmm28,zmm29,zmm30,zmm31>
        vpxord regName, regName, regName
    ENDM
    test r11, r11
    jz finish
    ALIGN 16
nextGroup:
    accumulate 0, zmm16,zmm17,zmm18,zmm19, zmm20,zmm21,zmm22,zmm23
    accumulate 32, zmm24,zmm25,zmm26,zmm27, zmm28,zmm29,zmm30,zmm31
    add rcx, 64
    add r8, 64
    sub r11, 32
    jnz nextGroup
finish:
    mov rax, QWORD PTR [rsp+40]
    storeColumn zmm16,zmm17,zmm18,zmm19, zmm24,zmm25,zmm26,zmm27
    add rax, QWORD PTR [rsp+48]
    storeColumn zmm20,zmm21,zmm22,zmm23, zmm28,zmm29,zmm30,zmm31
    vzeroupper
    ret
runvil_tile_avx512 ENDP
END
