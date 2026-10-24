ENTRY(kmain)
PHDRS {
    text PT_LOAD FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    requests PT_LOAD FLAGS(6);
    data PT_LOAD FLAGS(6);
}
SECTIONS {
    . = 0xffffffff80000000;
    __kernel_start = .;
    __text_start = .;
    .text : ALIGN(4096) { KEEP(*(.text.boot)) *(.text .text.*) } :text
    . = ALIGN(4096);
    __text_end = .;
    __rodata_start = .;
    .rodata : { *(.rodata .rodata.*) } :rodata
    .ktests : ALIGN(8) {
        __ktests_start = .;
        KEEP(*(.ktests))
        __ktests_end = .;
    } :rodata
    .user_fixups : ALIGN(8) {
        __user_fixups_start = .;
        KEEP(*(.user_fixups))
        __user_fixups_end = .;
    } :rodata
    . = ALIGN(4096);
    __rodata_end = .;
    /* Limine writes responses here; the kernel later makes this read-only. */
    __requests_start = .;
    .requests : {
        KEEP(*(.requests_start_marker))
        KEEP(*(.requests))
        KEEP(*(.requests_end_marker))
    } :requests
    . = ALIGN(4096);
    __requests_end = .;
    __data_start = .;
    .data : { *(.data .data.*) *(.got .got.*) } :data
    .bss (NOLOAD) : ALIGN(4096) {
        __bss_start = .;
        *(.bss .bss.*) *(COMMON)
        . = ALIGN(16);
        __boot_stack_bottom = .;
        . += 64K;
        __boot_stack_top = .;
        __emergency_stack_bottom = .;
        . += 64K;
        __emergency_stack_top = .;
        __bss_end = .;
    } :data
    . = ALIGN(4096);
    __data_end = .;
    __kernel_end = .;
    /DISCARD/ : { *(.eh_frame*) *(.note*) }
}
ASSERT((__kernel_start & 4095) == 0, "kernel must be page aligned")
ASSERT((__boot_stack_top & 15) == 0, "boot stack must be 16-byte aligned")
ASSERT(((__user_fixups_end - __user_fixups_start) % 24) == 0, "invalid user fixup records")
