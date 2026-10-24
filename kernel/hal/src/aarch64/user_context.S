.section .text.user_context, "ax"
.balign 16
.global __user_run
.type __user_run, %function
__user_run:
    sub sp, sp, #144
    stp x19, x20, [sp]
    stp x21, x22, [sp, #16]
    stp x23, x24, [sp, #32]
    stp x25, x26, [sp, #48]
    stp x27, x28, [sp, #64]
    stp x29, x30, [sp, #80]
    mrs x4, tpidr_el0
    mrs x5, tpidrro_el0
    stp x4, x5, [sp, #96]
    stp x0, x1, [sp, #112]
    mrs x4, sp_el0
    stp x2, x4, [sp, #128]
    mrs x4, tpidr_el1
    mov x5, sp
    str x5, [x4, #{user_return}]
    ldp x5, x6, [x0, #272]
    str x6, [x4, #{tpidrro}]
    msr tpidr_el0, x5
    msr tpidrro_el0, x6
    ldp x5, x6, [x0, #248]
    msr sp_el0, x5
    msr elr_el1, x6
    msr spsr_el1, x3
    mov x30, x0
    ldp x0, x1, [x30]
    ldp x2, x3, [x30, #16]
    ldp x4, x5, [x30, #32]
    ldp x6, x7, [x30, #48]
    ldp x8, x9, [x30, #64]
    ldp x10, x11, [x30, #80]
    ldp x12, x13, [x30, #96]
    ldp x14, x15, [x30, #112]
    ldp x16, x17, [x30, #128]
    ldp x18, x19, [x30, #144]
    ldp x20, x21, [x30, #160]
    ldp x22, x23, [x30, #176]
    ldp x24, x25, [x30, #192]
    ldp x26, x27, [x30, #208]
    ldp x28, x29, [x30, #224]
    ldr x30, [x30, #240]
    eret
.global __user_resume_kernel
__user_resume_kernel:
    ldp x4, x5, [sp, #96]
    mrs x6, tpidr_el1
    str x5, [x6, #{tpidrro}]
    msr tpidr_el0, x4
    msr tpidrro_el0, x5
    ldr x4, [sp, #136]
    msr sp_el0, x4
    ldp x19, x20, [sp]
    ldp x21, x22, [sp, #16]
    ldp x23, x24, [sp, #32]
    ldp x25, x26, [sp, #48]
    ldp x27, x28, [sp, #64]
    ldp x29, x30, [sp, #80]
    add sp, sp, #144
    ret
.size __user_run, . - __user_run
