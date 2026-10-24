.section .text.fault_probes, "ax"
.global axon_probe_store
.global axon_probe_store_fault
.global axon_probe_store_resume
axon_probe_store:
axon_probe_store_fault:
    str x1, [x0]
    mov x0, #0
    ret
axon_probe_store_resume:
    mov x0, #1
    ret

.global axon_probe_user_store
.global axon_probe_user_store_fault
.global axon_probe_user_store_resume
axon_probe_user_store:
axon_probe_user_store_fault:
    sttrb w1, [x0]
    mov x0, #0
    ret
axon_probe_user_store_resume:
    mov x0, #1
    ret

.global axon_probe_execute
.global axon_probe_execute_resume
axon_probe_execute:
    stp x29, x30, [sp, #-16]!
    mov x29, sp
    blr x0
    mov x0, #0
    b 1f
axon_probe_execute_resume:
    mov x0, #1
1:  ldp x29, x30, [sp], #16
    ret
