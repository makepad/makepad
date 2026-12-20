/* MakepadOS Apple Silicon EL2 Hypervisor (`apple_hv.Image`) linker script.
 *
 * Emits a 16 KiB-aligned position-independent ARM64 Image (64-byte header at offset 0 with
 * `b _start`, `flags = 0xc`, `image_size = __hv_end - __hv_base`, `"ARM\x64"` at +0x38) so
 * Stage-1 v15 hotloads it directly at EL=2 with `x0 = fdt_pa`.
 */
ENTRY(_hv_image_header)

PHDRS
{
    text PT_LOAD FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data PT_LOAD FLAGS(6);
    dynamic PT_DYNAMIC FLAGS(6);
}

SECTIONS
{
    . = 0;
    __hv_base = .;

    .text : {
        KEEP(*(.text.head))
        . = ALIGN(2048);
        KEEP(*(.text.vectors))
        . = ALIGN(64);
        KEEP(*(.text._start))
        *(.text .text.*)
    } :text

    . = ALIGN(16384);
    .rodata : {
        *(EXCLUDE_FILE(*libcore-*.rlib:*) .rodata EXCLUDE_FILE(*libcore-*.rlib:*) .rodata.*)
    } :rodata
    .dynsym : { *(.dynsym) } :rodata
    .dynstr : { *(.dynstr) } :rodata
    .hash : { *(.hash) } :rodata
    .gnu.hash : { *(.gnu.hash) } :rodata
    .rela.dyn : {
        __rela_start = .;
        *(.rela.dyn) *(.rela .rela.*)
        __rela_end = .;
    } :rodata

    . = ALIGN(16384);
    __data_start = .;
    .data.rel.ro : {
        *(.data.rel.ro .data.rel.ro.*)
        *libcore-*.rlib:*(.rodata .rodata.*)
    } :data
    .dynamic : { *(.dynamic) } :data :dynamic
    .got : { *(.got) *(.got.plt) } :data
    .data : {
        *(.data .data.*)
        *(.sdata .sdata.*)
    } :data

    . = ALIGN(16384);
    __bss_start = .;
    .bss (NOLOAD) : {
        *(.bss .bss.*)
        *(.sbss .sbss.*)
        *(COMMON)
        . = ALIGN(16384);
        __stack_bottom = .;
        . += 0x20000; /* 128 KiB boot-CPU EL2 stack */
        __stack_top = .;
        . = ALIGN(16384);
    } :data
    __bss_end = .;
    __hv_end = .;
    __hv_image_size = __hv_end - __hv_base;

    /DISCARD/ : {
        *(.interp) *(.comment) *(.note .note.*)
        *(.eh_frame .eh_frame_hdr) *(.ARM.exidx .ARM.exidx.*)
    }
}

ASSERT(_hv_image_header == __hv_base, "ARM64 Image header must start at offset 0")
ASSERT(__hv_image_size <= 0x1000000, "apple_hv.Image exceeds 16 MiB Stage-1 kexec limit")
