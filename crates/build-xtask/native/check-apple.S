// Test-only Linux AArch64 entry points for the two pinned Mach-O kernels.
// Verify both digests first. These offsets are specific to those binaries.
.text
.global stock
stock:
.incbin "original/libggml-cpu.0.dylib", 0x56264, 0x2fc
#ifdef CHECK_MACHO
.global runvil_tile
runvil_tile:
stp x20,x21,[sp,#-48]!
stp x23,x24,[sp,#16]
str x25,[sp,#32]
// Translate tile arguments to the registers live in the inlined loop.
// x10 and x24 are the row base and stride. x25 and x9 address columns
// zero and one (the latter uses a -48 byte displacement in its loads).
mov x10,x0
mov x24,x1
mov x25,x2
add x9,x2,x3
add x9,x9,#48
mov x12,x4
add x13,x4,x5
lsl x23,x6,#1
mov x14,#0
// Each 2x2 iteration runs the original initialization, FP16 inner loop,
// lane reduction and float stores. Only outer-loop control is supplied here.
loop:
.incbin "build/libggml-cpu.0.dylib", 0x2a04, 0xfc
.incbin "build/libggml-cpu.0.dylib", 0x2980, 0x74
add x14,x14,#2
cmp x14,#4
b.lo loop
ldr x25,[sp,#32]
ldp x23,x24,[sp,#16]
ldp x20,x21,[sp],#48
ret
#endif
