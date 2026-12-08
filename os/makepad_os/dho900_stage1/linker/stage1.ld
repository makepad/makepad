ENTRY(_head)
PHDRS {
    text   PT_LOAD FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data   PT_LOAD FLAGS(6);
}
SECTIONS {
    . = 0xFFFFFFFF80000000;
    __kernel_start = .;
    .text : {
        KEEP(*(.head.text))
        KEEP(*(.text._start))
        KEEP(*(.text.stage1_trampoline))
        *(.text .text.*)
    } :text
    __text_end = ALIGN(4096);
    .rodata : ALIGN(4096) {
        *(.rodata .rodata.*)
        *(.data.rel.ro .data.rel.ro.*)
    } :rodata
    __rodata_end = ALIGN(4096);
    .data : ALIGN(4096) {
        *(.data .data.*)
        *(.got .got.*)
    } :data
    .bss (NOLOAD) : ALIGN(4096) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(4096);
        __bss_end = .;
    } :data
    __kernel_end = ALIGN(4096);
    __image_size = __kernel_end - __kernel_start;
    /DISCARD/ : { *(.eh_frame*) *(.note*) *(.comment*) }
}
ASSERT(__image_size <= 2 * 1024 * 1024, "stage1 exceeds 2 MiB early TTBR1 map")
ASSERT(_head == __kernel_start, "Image header must be at offset 0")
