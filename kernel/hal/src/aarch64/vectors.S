.section .text.exceptions, "ax"
.balign 2048
.global __exception_vectors
__exception_vectors:
.macro VECTOR number
    .balign 128
    // TPIDR_EL1 is permanent CPU-local storage. TPIDRRO_EL0 is temporarily
    // borrowed only until its kernel-owned shadow is restored below. No stack
    // memory is touched before the guard check; entry storage is always mapped.
    msr tpidrro_el0, x0
    mrs x0, tpidr_el1
    str x1, [x0, #8]
    mrs x1, tpidrro_el0
    str x1, [x0]
    ldr x1, [x0, #{tpidrro}]
    msr tpidrro_el0, x1
    ldr x0, [x0, #{stack_low}]
    add x0, x0, #288
    mov x1, sp
    cmp x1, x0
    b.lo stack_overflow_entry
    mrs x0, tpidr_el1
    ldr x1, [x0, #8]
    ldr x0, [x0]
    sub sp, sp, #288
    stp x0, x1, [sp]
    mov x0, #\number
    b exception_entry
.endm
.irp number,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15
    VECTOR \number
.endr
.balign 2048

stack_overflow_entry:
    msr daifset, #0xf
    mov x2, x1
    mrs x0, tpidr_el1
    ldr x0, [x0, #{emergency_top}]
    mov sp, x0
    mov x29, xzr
    mov x30, xzr
    mov x0, x2
    b {overflow}

exception_entry:
    stp x2, x3, [sp, #16]
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x9, [sp, #64]
    stp x10, x11, [sp, #80]
    stp x12, x13, [sp, #96]
    stp x14, x15, [sp, #112]
    stp x16, x17, [sp, #128]
    stp x18, x19, [sp, #144]
    stp x20, x21, [sp, #160]
    stp x22, x23, [sp, #176]
    stp x24, x25, [sp, #192]
    stp x26, x27, [sp, #208]
    stp x28, x29, [sp, #224]
    str x30, [sp, #240]
    mrs x2, sp_el0
    str x2, [sp, #248]
    mrs x2, elr_el1
    mrs x3, spsr_el1
    stp x2, x3, [sp, #256]
    mrs x2, esr_el1
    mrs x3, far_el1
    stp x2, x3, [sp, #272]
    mov x1, x0
    mov x0, sp
    bl {handler}
    ldr x2, [sp, #248]
    msr sp_el0, x2
    ldp x2, x3, [sp, #256]
    msr elr_el1, x2
    msr spsr_el1, x3
    ldp x2, x3, [sp, #16]
    ldp x4, x5, [sp, #32]
    ldp x6, x7, [sp, #48]
    ldp x8, x9, [sp, #64]
    ldp x10, x11, [sp, #80]
    ldp x12, x13, [sp, #96]
    ldp x14, x15, [sp, #112]
    ldp x16, x17, [sp, #128]
    ldp x18, x19, [sp, #144]
    ldp x20, x21, [sp, #160]
    ldp x22, x23, [sp, #176]
    ldp x24, x25, [sp, #192]
    ldp x26, x27, [sp, #208]
    ldp x28, x29, [sp, #224]
    ldr x30, [sp, #240]
    ldp x0, x1, [sp]
    add sp, sp, #288
    eret

.balign 16
.global __exception_register_probe
__exception_register_probe:
    sub sp, sp, #112
    stp x19, x20, [sp]
    stp x21, x22, [sp, #16]
    stp x23, x24, [sp, #32]
    stp x25, x26, [sp, #48]
    stp x27, x28, [sp, #64]
    stp x29, x30, [sp, #80]
    str x18, [sp, #96]
    .irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
        mov x\n, #\n
    .endr
    brk #0
    cmp x0, #0
    cset x0, eq
    .irp n,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
        cmp x\n, #\n
        csel x0, x0, xzr, eq
    .endr
    ldp x19, x20, [sp]
    ldp x21, x22, [sp, #16]
    ldp x23, x24, [sp, #32]
    ldp x25, x26, [sp, #48]
    ldp x27, x28, [sp, #64]
    ldp x29, x30, [sp, #80]
    ldr x18, [sp, #96]
    add sp, sp, #112
    ret
