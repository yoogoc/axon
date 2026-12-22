// Position-independent, bounded EL0 acceptance programs. Copied to owned RX RAM;
// these bytes are never executed through the kernel's read-only image mapping.
.section .rodata.user_payload, "a"
.balign 4
.global __user_payload_start
__user_payload_start:
    svc #0x1234
    mrs x9, tpidr_el0
    mrs x10, tpidrro_el0
    add x9, x9, #1
    msr tpidr_el0, x9
    add x0, x0, #1
    str x0, [sp, #-16]!
    ldr x11, [sp], #16
    svc #0x5678
    add x0, x0, #2
    svc #0x9abc
    b .
.global __user_payload_load
__user_payload_load:
    ldr x0, [x2]
    svc #1
    b .
.global __user_payload_store
__user_payload_store:
    str x0, [x2]
    svc #2
    b .
.global __user_payload_undefined
__user_payload_undefined:
    .inst 0
    b .
.global __user_payload_privileged
__user_payload_privileged:
    mrs x0, currentel
    svc #3
    b .
.global __user_payload_bad_sp
__user_payload_bad_sp:
    mov x0, #0
    mov sp, x0
    svc #4
    b .
.global __user_payload_fp
__user_payload_fp:
    .arch_extension fp
    fmov d0, x0
    .arch_extension nofp
    svc #5
    b .
.global __user_payload_spin
__user_payload_spin:
    b .
.global __user_payload_end
__user_payload_end:
