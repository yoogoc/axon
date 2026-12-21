// Secondary CPU trampoline. Entered from PSCI CPU_ON with MMU off, at EL1.
//
// x0 = physical address of SecondaryData struct (passed as PSCI context_id).
//
// SecondaryData layout (all fields are 8-byte aligned, little-endian):
//   offset  0: ttbr1       (kernel page table root, with ASID tag)
//   offset  8: tcr         (TCR_EL1 value)
//   offset 16: mair        (MAIR_EL1 value)
//   offset 24: sctlr       (SCTLR_EL1 value with MMU enable bit set)
//   offset 32: sp          (virtual stack pointer for this AP)
//   offset 40: entry       (virtual address of Rust secondary_main)
//   offset 48: cpu_entry   (virtual address of this CPU's Entry struct)
//   offset 56: vbar        (virtual address of __exception_vectors)
//   offset 64: id_ttbr0    (physical address of identity-map L1 page table)
//
// The trampoline must be in a section that is both identity-mapped (PA == VA via
// TTBR0) during the transition and also reachable at its kernel VA after.

    .section .text.smp_trampoline, "ax"
    .balign 4096
    .global __smp_trampoline
    .global __smp_trampoline_end

__smp_trampoline:
    // x0 = phys address of SecondaryData
    // Mask all exceptions during setup
    msr daifset, #0xf

    // Load boot parameters from SecondaryData
    ldp x1, x2, [x0, #0]       // x1 = ttbr1, x2 = tcr
    ldp x3, x4, [x0, #16]      // x3 = mair, x4 = sctlr
    ldp x5, x6, [x0, #32]      // x5 = sp, x6 = entry (virtual)
    ldp x7, x8, [x0, #48]      // x7 = cpu_entry, x8 = vbar
    ldr x9, [x0, #64]          // x9 = id_ttbr0

    // Set up page tables: TTBR1 for kernel, TTBR0 for identity map
    msr ttbr1_el1, x1
    msr ttbr0_el1, x9
    msr mair_el1, x3
    msr tcr_el1, x2
    isb

    // Enable MMU (write SCTLR_EL1 with M bit set)
    msr sctlr_el1, x4
    isb

    // Now running with MMU on. The identity map in TTBR0 covers this
    // trampoline's physical address, so the PC is still valid.
    // Flush TLB to pick up the new tables.
    tlbi vmalle1
    dsb ish
    isb

    // Set up TPIDR_EL1 for this CPU's entry struct (virtual address)
    msr tpidr_el1, x7

    // Clear user TLS registers
    msr tpidr_el0, xzr
    msr tpidrro_el0, xzr

    // Install exception vectors
    msr vbar_el1, x8
    isb

    // Set stack pointer (virtual address in kernel space)
    mov sp, x5

    // Clear frame pointer and link register for clean backtraces
    mov x29, xzr
    mov x30, xzr

    // Branch to the Rust secondary_main (virtual address).
    // x0 still holds the SecondaryData physical address (for reference).
    br x6

__smp_trampoline_end:
