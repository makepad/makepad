/* MakepadOS kernel, arm64: linked in the higher half, loaded anywhere (4 KiB aligned) as an
 * arm64 Linux `Image`. The 64-byte image header is the first thing in `.text`, so a flat copy
 * of the loadable segments from `__kernel_start` on is a valid `Image` (text_offset 0).
 * Three segments: code (R+X), constants (R), data and BSS (R+W). */
ENTRY(_head)

PHDRS {
    text   PT_LOAD FLAGS(5); /* R | X */
    rodata PT_LOAD FLAGS(4); /* R */
    data   PT_LOAD FLAGS(6); /* R | W */
}

SECTIONS {
    . = 0xFFFFFFFF80000000;
    __kernel_start = .;

    .text : {
        KEEP(*(.head.text))
        KEEP(*(.text._start))
        *(.text .text.*)
    } :text
    . = ALIGN(16384);
    __text_end = .;

    .rodata : ALIGN(16384) {
        *(.rodata .rodata.*)
        *(.data.rel.ro .data.rel.ro.*)
    } :rodata
    . = ALIGN(16384);
    __rodata_end = .;

    .data : ALIGN(16384) {
        *(.data .data.*)
        *(.got .got.*)
    } :data

    .bss : ALIGN(16384) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    } :data

    __kernel_end = ALIGN(16384);
    /* The image header's image_size: everything the loader must leave room for, BSS included. */
    __image_size = __kernel_end - __kernel_start;

    /DISCARD/ : {
        *(.eh_frame*)
        *(.note*)
        *(.comment*)
    }
}

/* The early page tables map the kernel with 4 KiB pages through 8 level-3 tables (16 MiB). */
ASSERT(__image_size <= 16 * 1024 * 1024, "kernel image larger than the 16 MiB the boot page tables map")
ASSERT(_head == __kernel_start, "the Image header must be the first bytes of the kernel")
