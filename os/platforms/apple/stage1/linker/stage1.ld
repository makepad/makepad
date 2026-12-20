/* MakepadOS Apple stage-1 layout: the six SPTM segments kmutil reads from a BootKC Mach-O.
 * The packer (../core/src/apple_macho.rs) checks every rule below; ELF addresses are file offsets.
 *
 *   0x0000      __TEXT (R):  header pad, zero (`b _start` in raw, the 752-byte Mach-O header in macho),
 *               .rodata, the dynamic symbol tables and .rela.dyn
 *   16 KiB al.  __TEXT_EXEC (R|X): mkp_stage1_vectors and stage1_io_vectors (VBAR needs 2 KiB), .text
 *   16 KiB al.  __TEXT_BOOT_EXEC (R|X): one 16 KiB page, _start at its first byte (kcep)
 *   +0x4000     __PRELINK_INFO (R|W): one zero page, not in the ELF (the packer leaves it zero)
 *   +0x4000     __DATA (R|W): .data.rel.ro (with core's .rodata), .dynamic, .got, .data, .bss and the boot stack,
 *               all file-backed (filesz == memsz), so iBoot cannot place boot_args or the ADT over them
 *   end         __LINKEDIT (R): one zero page the packer appends
 */
ENTRY(_start)

PHDRS
{
    ro PT_LOAD FLAGS(4);
    exec PT_LOAD FLAGS(5);
    boot_exec PT_LOAD FLAGS(5);
    data PT_LOAD FLAGS(6);
    dynamic PT_DYNAMIC FLAGS(6);
}

SECTIONS
{
    . = 0;
    __stage1_base = .;
    .stage1.header : { BYTE(0); . = 0x1000; } :ro
    /* The prebuilt core is not PIC: its .rodata holds absolute pointers (jump tables), which a
     * PIE can only relocate in a writable segment. It goes to __DATA with .data.rel.ro. */
    .rodata : { *(EXCLUDE_FILE(*libcore-*.rlib:*) .rodata EXCLUDE_FILE(*libcore-*.rlib:*) .rodata.*) } :ro
    .dynsym : { *(.dynsym) } :ro
    .dynstr : { *(.dynstr) } :ro
    .hash : { *(.hash) } :ro
    .gnu.hash : { *(.gnu.hash) } :ro
    .rela.dyn : {
        __rela_start = .;
        *(.rela.dyn) *(.rela .rela.*)
        __rela_end = .;
    } :ro

    . = ALIGN(16384);
    .text.vectors : { KEEP(*(.text.vectors)) } :exec
    .text.stage1_mmio : { KEEP(*(.text.stage1_mmio)) } :exec
    /* Every text section but .text._start (mangled Rust names start `_ZN` or `_R`). */
    .text : { *(.text .text.[!_]* .text._[!s]* .text._s[!t]*) } :exec

    . = ALIGN(16384);
    __boot_exec_start = .;
    .text.boot : { KEEP(*(.text._start)) . = ALIGN(16384); } :boot_exec
    __boot_exec_end = .;

    . += 0x4000;
    __data_start = .;
    .data.rel.ro : { *(.data.rel.ro .data.rel.ro.*) *libcore-*.rlib:*(.rodata .rodata.*) } :data
    .dynamic : { *(.dynamic) } :data :dynamic
    .got : { *(.got) *(.got.plt) } :data
    /* One PROGBITS output section: .bss and the stack below are written into the file as zeros. */
    .data : {
        QUAD(0);
        *(.data .data.*)
        *(.sdata .sdata.*)
        *(.bss .bss.*) *(.sbss .sbss.*) *(COMMON)
        . = ALIGN(16);
        __stack_bottom = .;
        . += 0x10000;
        __stack_top = .;
        QUAD(0);
        . = ALIGN(16384);
    } :data
    __stage1_end = .;

    /DISCARD/ : {
        *(.interp) *(.comment) *(.note .note.*)
        *(.eh_frame .eh_frame_hdr) *(.ARM.exidx .ARM.exidx.*)
    }
}
ASSERT(_start == __boot_exec_start, "_start must open __TEXT_BOOT_EXEC")
ASSERT(__boot_exec_end - __boot_exec_start == 0x4000, "__TEXT_BOOT_EXEC must be one 16 KiB page")
ASSERT(__stage1_end - _start < 0x100000, "adr from _start must reach the stack and image end")
