/* MakepadOS resident JIT image, x86_64: a static executable at 1 GiB (inside the small code
   model), three page-aligned PT_LOADs (RX, R, RW), its thread-local template and its unwind
   table. The kernel maps each segment with exactly its flags. */
ENTRY(_start)

PHDRS {
    text    PT_LOAD FLAGS(5); /* R | X */
    rodata  PT_LOAD FLAGS(4); /* R */
    data    PT_LOAD FLAGS(6); /* R | W */
    tls     PT_TLS FLAGS(4);
    ehframe PT_GNU_EH_FRAME FLAGS(4);
    stack   PT_GNU_STACK FLAGS(6);
}

SECTIONS {
    . = 0x40000000;
    __jit_image_start = .;

    .text ALIGN(4096) : {
        KEEP(*(.text._start))
        *(.text .text.*)
    } :text

    mkp_jit_symbols ALIGN(4096) : {
        KEEP(*(mkp_jit_symbols))
    } :rodata
    .rodata : {
        *(.rodata .rodata.*)
    } :rodata
    mkp_jit_id ALIGN(8) : { KEEP(*(mkp_jit_id mkp_jit_id.*)) } :rodata
    mkp_jit_compat : { KEEP(*(mkp_jit_compat)) } :rodata
    relax_api_meta ALIGN(8) : { KEEP(*(relax_api_meta relax_api_meta.*)) } :rodata
    .eh_frame_hdr : { *(.eh_frame_hdr) } :rodata :ehframe
    .eh_frame : { KEEP(*(.eh_frame)) } :rodata
    .gcc_except_table : { *(.gcc_except_table .gcc_except_table.*) } :rodata

    . = ALIGN(4096);
    __data_start = .;
    .tdata : { *(.tdata .tdata.*) } :data :tls
    .tbss : { *(.tbss .tbss.*) *(.tcommon) } :data :tls

    .init_array : {
        __init_array_start = .;
        KEEP(*(SORT_BY_INIT_PRIORITY(.init_array.*)))
        KEEP(*(.init_array))
        __init_array_end = .;
    } :data
    .fini_array : { KEEP(*(.fini_array .fini_array.*)) } :data
    .data.rel.ro : { *(.data.rel.ro .data.rel.ro.*) } :data
    relax_api ALIGN(8) : {
        __start_relax_api = .;
        KEEP(*(relax_api relax_api.*))
        __stop_relax_api = .;
    } :data
    .got : { *(.got .got.*) } :data
    .data : { *(.data .data.*) } :data
    .bss : {
        *(.bss .bss.*)
        *(COMMON)
    } :data

    _end = .;
    __jit_image_end = ALIGN(4096);

    /DISCARD/ : {
        *(.note .note.*)
        *(.comment*)
    }
}
