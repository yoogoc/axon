.section .text.exceptions, "ax"
.balign 2048
.global __exception_vectors
__exception_vectors:
.macro VECTOR number
    .balign 128
    // M0 reserves TPIDR_EL1 and TPIDRRO_EL0 as entry scratch registers. There
    // is no EL0 or per-CPU TLS yet; M1 must integrate this with its CPU-local
    // entry area. No access to an exhausted stack occurs before this check.
    msr tpidr_el1, x0
    msr tpidrro_el0, x1
    adrp x0, {stack_low}
    ldr x0, [x0, :lo12:{stack_low}]
    cbz x0, 1f
    add x0, x0, #288
    mov x1, sp
    cmp x1, x0
    b.lo stack_overflow_entry
1:  mrs x0, tpidr_el1
    mrs x1, tpidrro_el0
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
    adrp x0, __emergency_stack_top
    add x0, x0, :lo12:__emergency_stack_top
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
