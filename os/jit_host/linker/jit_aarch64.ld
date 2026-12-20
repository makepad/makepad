/* MakepadOS resident JIT image, aarch64: a static executable at 1 GiB (inside the small code
   model), a contiguous startup prefix (RX, R, RW) and demand-paged compiler and
   unwind tables (RX, R). The OS-specific PF_MAKEPAD_HOT bit selects whole segments
   for authenticated sequential preload and does not change page permissions. */
ENTRY(_start)

PHDRS {
    text    PT_LOAD FLAGS(0x100005);
    rodata  PT_LOAD FLAGS(0x100004);
    data    PT_LOAD FLAGS(0x100006);
    compiler PT_LOAD FLAGS(5);
    tables  PT_LOAD FLAGS(4);
    tls     PT_TLS FLAGS(4);
    ehframe PT_GNU_EH_FRAME FLAGS(4);
    stack   PT_GNU_STACK FLAGS(6);
}

SECTIONS {
    . = 0x40000000;
    __jit_image_start = .;

    .text ALIGN(16384) : {
        KEEP(*(.text._start))
        /* The compiler also owns the live pool linker. Match module families
           within that crate before deferring the rest of the front end. */
        *librelax_compiler-*(.text.*jit* .text.*pool* .text.*cache* .text.*pack*
                             .text.*owner* .text.*domain* .text.*postframe* .text.*store*
                             .text.*provided* .text.*boot* .text.*zone_alloc* .text.*syms*
                             .text.*run_threads*)
        *(EXCLUDE_FILE(*librelax_compiler-* *librelax_front-* *librelax_types-* *librelax_backend-*
                       *librelax_codegen-* *librelax_asm-* *librelax_lex-* *librelax_base-*
                       *librelax_session-* *librelax_native_macros-* *libmakepad_devhub-*
                       *libmakepad_shader-* *libmakepad_script_compute-*
                       *libmakepad_os_vmm-* *libmakepad_os_nv-*) .text*)
    } :text

    mkp_jit_symbols ALIGN(65536) : {
        KEEP(*(.rodata.*HOST_SYMBOLS* .data.rel.ro.*HOST_SYMBOLS*))
    } :rodata
    .rodata : {
        *(EXCLUDE_FILE(*librelax_front-* *librelax_types-* *librelax_backend-*
                       *librelax_codegen-* *librelax_asm-* *librelax_lex-* *librelax_base-*
                       *librelax_session-* *librelax_native_macros-* *libmakepad_devhub-*
                       *libmakepad_shader-* *libmakepad_script_compute-*
                       *libmakepad_os_vmm-* *libmakepad_os_nv-*) .rodata*)
    } :rodata
    mkp_jit_id ALIGN(8) : { KEEP(*(mkp_jit_id mkp_jit_id.*)) } :rodata
    relax_api_meta ALIGN(8) : { KEEP(*(relax_api_meta relax_api_meta.*)) } :rodata
    relax_host ALIGN(8) : { KEEP(*(relax_host relax_host.*)) } :rodata

    . = ALIGN(65536);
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
    .got.plt : { *(.got.plt .got.plt.*) } :data
    .data : { *(.data .data.*) } :data
    .bss : {
        *(.bss .bss.*)
        *(COMMON)
    } :data

    .text.cold ALIGN(65536) : { *(.text .text.*) } :compiler
    .rodata.cold ALIGN(65536) : { *(.rodata .rodata.*) } :tables
    .eh_frame_hdr : { *(.eh_frame_hdr) } :tables :ehframe
    .eh_frame : { KEEP(*(.eh_frame)) } :tables
    .gcc_except_table : { *(.gcc_except_table .gcc_except_table.*) } :tables

    _end = .;
    __jit_image_end = ALIGN(16384);

    /DISCARD/ : {
        *(.note .note.*)
        *(.comment*)
    }
}
