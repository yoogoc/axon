// Position-independent FP acceptance program, copied into owned user RX RAM.
.section .rodata.fpsimd_payload, "a"
.arch_extension fp
.arch_extension simd
.balign 4
.global __fpsimd_payload_start
__fpsimd_payload_start:
.global __fpsimd_payload_read
__fpsimd_payload_read:
    stp q0, q1, [x0, #0]
    stp q2, q3, [x0, #32]
    stp q4, q5, [x0, #64]
    stp q6, q7, [x0, #96]
    stp q8, q9, [x0, #128]
    stp q10, q11, [x0, #160]
    stp q12, q13, [x0, #192]
    stp q14, q15, [x0, #224]
    stp q16, q17, [x0, #256]
    stp q18, q19, [x0, #288]
    stp q20, q21, [x0, #320]
    stp q22, q23, [x0, #352]
    stp q24, q25, [x0, #384]
    stp q26, q27, [x0, #416]
    stp q28, q29, [x0, #448]
    stp q30, q31, [x0, #480]
    mrs x1, fpcr
    mrs x2, fpsr
    str w1, [x0, #512]
    str w2, [x0, #516]
    svc #0x601
    b .
.global __fpsimd_payload_write
__fpsimd_payload_write:
    ldp q0, q1, [x0, #0]
    ldp q2, q3, [x0, #32]
    ldp q4, q5, [x0, #64]
    ldp q6, q7, [x0, #96]
    ldp q8, q9, [x0, #128]
    ldp q10, q11, [x0, #160]
    ldp q12, q13, [x0, #192]
    ldp q14, q15, [x0, #224]
    ldp q16, q17, [x0, #256]
    ldp q18, q19, [x0, #288]
    ldp q20, q21, [x0, #320]
    ldp q22, q23, [x0, #352]
    ldp q24, q25, [x0, #384]
    ldp q26, q27, [x0, #416]
    ldp q28, q29, [x0, #448]
    ldp q30, q31, [x0, #480]
    ldr w1, [x0, #512]
    ldr w2, [x0, #516]
    msr fpcr, x1
    msr fpsr, x2
    svc #0x602
    b .
.global __fpsimd_payload_math
__fpsimd_payload_math:
    fmov d0, #1.0
    fmov d1, #2.0
    fadd d2, d0, d1
    svc #0x603
    b .
.global __fpsimd_payload_integer
__fpsimd_payload_integer:
    add x0, x0, #1
    svc #0x604
    b .
.global __fpsimd_payload_end
__fpsimd_payload_end:
.arch_extension nosimd
.arch_extension nofp
