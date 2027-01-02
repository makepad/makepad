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
        /* LLVM shares these helpers across unrelated functions. Keep them
           resident even when their defining module is demand-paged. */
        *(.text.OUTLINED_FUNCTION_* .text.*___rust_alloc* .text.*___rust_realloc*
          .text.*___rust_dealloc* .text.*raw_vec* .text.*5alloc3fmt*
          .text.*drop_glue* .text.*to_vec_in* .text.*box_new_uninit* .text.*5alloc5alloc*
          .text.*5alloc3vec* .text.*5alloc5boxed* .text.*5alloc4sync*drop_slow*
          .text.*9hashbrown3raw* .text.*RandomState*7default* .text.*thread_token*
          .text.*9PartialEq2eq* .text.*9PartialEq2ne* .text.*4core4hash*8hash_one*
          .text.*4core4sync6atomic* .text.*4core5slice*8contains* .text.*3std6thread5local*)
        /* ThinLTO can emit a base routine in a caller's archive. */
        *(.text.*_10relax_base3vfs* .text.*_10relax_base4dirs* .text.*_10relax_base4conc*
          .text.*_10relax_base4pool* .text.*_10relax_base6fxhash* .text.*_10relax_base10zone_alloc*)
        *librelax_compiler-*(.text.*9hashbrown3map* .text.*15relax_api_phase4sync*
                             .text.*5alloc4sync* .text.*8Digest32* .text.*ScopedVfs*
                             .text.*3std4sync* .text.*5alloc11collections* .text.*5cacheNt*1D*)
        /* Pool linking, host registration and the app entry run before the
           first frame. Defer parsing, lowering and code generation. */
        *librelax_compiler-*(.text.*jit* .text.*pack* .text.*pool_bind* .text.*pool_data*
                             .text.*pool_index* .text.*pool_io* .text.*pool_runtime*
                             .text.*pool_reloc* .text.*pool_cert* .text.*pool_symbols*
                             .text.*pool_identity* .text.*pool_capture* .text.*pool_abi*
                             .text.*pool_demand* .text.*pool_link* .text.*pool_layout*
                             .text.*pool_stream* .text.*pool_dag* .text.*pool_live* .text.*cache_epoch*
                             .text.*owner* .text.*domain* .text.*postframe* .text.*store*
                             .text.*provided* .text.*boot* .text.*zone_alloc* .text.*syms*
                             .text.*run_threads* .text.*codegen_id* .text.*pmhost*install*
                             .text.*set_running_unit* .text.*first_frame* .text.*image_workers*
                             .text.*2os* .text.*fxhash* .text.*harness* .text.*aot_opt*
                             .text.*session* .text.*options* .text.*lifeline* .text.*preempt*
                             .text.*query* .text.*waits* .text.*unitgraph* .text.*macro_reg*
                             .text.*register_script_answer* .text.*preload* .text.*std_source*
                             .text.*mainprof* .text.*live* .text.*reload*)
        /* Match the length-prefixed module names so rir_eval stays cold. */
        *librelax_backend-*(.text.*3rir* .text.*5arm64* .text.*4exec* .text.*4cabi*
                            .text.*6leb128* .text.*5stats* .text.*6dbgloc*)
        *librelax_front-*(.text.*macro_reg* .text.*register_script_answer* .text.*Program*new*)
        *librelax_types-*(.text.*Tcx*new*)
        *librelax_lex-*(.text.*register_raw_body*)
        *(EXCLUDE_FILE(*librelax_compiler-* *librelax_front-* *librelax_types-* *librelax_backend-*
                       *librelax_codegen-* *librelax_asm-* *librelax_lex-*
                       *libmakepad_devhub-* *libmakepad_os_vmm-* *libmakepad_os_nv-*) .text*)
    } :text

    mkp_jit_symbols ALIGN(65536) : {
        KEEP(*(mkp_jit_symbols))
    } :rodata
    .rodata : {
        *(EXCLUDE_FILE(*librelax_front-* *librelax_types-*
                       *librelax_codegen-* *librelax_asm-* *librelax_lex-*
                       *libmakepad_devhub-* *libmakepad_os_vmm-* *libmakepad_os_nv-*) .rodata*)
    } :rodata
    mkp_jit_id ALIGN(8) : { KEEP(*(mkp_jit_id mkp_jit_id.*)) } :rodata
    mkp_jit_compat : { KEEP(*(mkp_jit_compat)) } :rodata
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
