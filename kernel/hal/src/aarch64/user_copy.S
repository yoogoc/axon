.section .text.user_copy, "ax"
.balign 4
.global axon_copy_from_user
.type axon_copy_from_user, %function
axon_copy_from_user:
    cbz x2, .Lfrom_success
    // A futex comparison must observe one aligned word, not four byte loads.
    cmp x2, #4
    b.ne .Lfrom_loop
    tst x1, #3
    b.ne .Lfrom_loop
.Lword_fault:
    ldtr w3, [x1]
    str w3, [x0]
    b .Lfrom_success
.Lfrom_loop:
.Lfrom_fault:
    ldtrb w3, [x1]
    strb w3, [x0]
    add x0, x0, #1
    add x1, x1, #1
    subs x2, x2, #1
    b.ne .Lfrom_loop
.Lfrom_success:
    mov x0, xzr
    ret
.Lfrom_resume:
    mov x0, #1
    ret
.size axon_copy_from_user, . - axon_copy_from_user

.balign 4
.global axon_copy_to_user
.type axon_copy_to_user, %function
axon_copy_to_user:
    cbz x2, .Lto_success
.Lto_loop:
    ldrb w3, [x1]
.Lto_fault:
    sttrb w3, [x0]
    add x0, x0, #1
    add x1, x1, #1
    subs x2, x2, #1
    b.ne .Lto_loop
.Lto_success:
    mov x0, xzr
    ret
.Lto_resume:
    mov x0, #1
    ret
.size axon_copy_to_user, . - axon_copy_to_user

.section .user_fixups, "a"
.balign 8
.quad .Lword_fault, .Lfrom_resume, 0
.quad .Lfrom_fault, .Lfrom_resume, 0
.quad .Lto_fault, .Lto_resume, 1
