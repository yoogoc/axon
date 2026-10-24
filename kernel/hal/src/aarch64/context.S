.section .text.context, "ax"
.balign 16
.global __context_switch
__context_switch:
    stp x19, x20, [x0, #0]
    stp x21, x22, [x0, #16]
    stp x23, x24, [x0, #32]
    stp x25, x26, [x0, #48]
    stp x27, x28, [x0, #64]
    stp x29, x30, [x0, #80]
    mov x2, sp
    str x2, [x0, #96]
    mrs x2, tpidr_el0
    mrs x3, tpidrro_el0
    stp x2, x3, [x0, #104]
    ldp x2, x3, [x1, #104]
    mrs x4, tpidr_el1
    str x3, [x4, #{tpidrro}]
    msr tpidr_el0, x2
    msr tpidrro_el0, x3
    ldp x19, x20, [x1, #0]
    ldp x21, x22, [x1, #16]
    ldp x23, x24, [x1, #32]
    ldp x25, x26, [x1, #48]
    ldp x27, x28, [x1, #64]
    ldp x29, x30, [x1, #80]
    ldr x2, [x1, #96]
    mov sp, x2
    ret

.global __context_stack_overflow_probe
__context_stack_overflow_probe:
    sub sp, sp, #512
    str xzr, [sp]
    b __context_stack_overflow_probe

// Exercise every callee-saved GPR across an arbitrary callback, including one
// that switches stacks. Restore the caller's original values before returning.
.global __context_register_probe
__context_register_probe:
    stp x19, x20, [sp, #-96]!
    stp x21, x22, [sp, #16]
    stp x23, x24, [sp, #32]
    stp x25, x26, [sp, #48]
    stp x27, x28, [sp, #64]
    stp x29, x30, [sp, #80]
    .irp n,19,20,21,22,23,24,25,26,27,28,29
        mov x\n, #\n
    .endr
    blr x0
    mov x0, #1
    .irp n,19,20,21,22,23,24,25,26,27,28,29
        cmp x\n, #\n
        csel x0, x0, xzr, eq
    .endr
    ldp x21, x22, [sp, #16]
    ldp x23, x24, [sp, #32]
    ldp x25, x26, [sp, #48]
    ldp x27, x28, [sp, #64]
    ldp x29, x30, [sp, #80]
    ldp x19, x20, [sp], #96
    ret
