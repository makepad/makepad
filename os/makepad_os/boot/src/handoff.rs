//! The jump from the loader (Win64 calling convention, firmware page tables) into the kernel
//! (SysV64, the kernel's page tables).

use core::arch::asm;

/// Never returns. In order:
/// 1. interrupts off;
/// 2. `EFER.NXE` on, before the new tables are loaded (they use the NX bit);
/// 3. the PAT the kernel's page-table encoder assumes (PAT1 = write-combining);
/// 4. `CR0.WP` on, so ring 0 honours read-only pages from the first instruction;
/// 5. `CR4.PGE` off, then the new CR3: with global pages on, the load would keep the
///    firmware's global translations alive under the kernel's addresses. The kernel turns
///    global pages back on for its own tables. From here the identity map is read+execute
///    only, so nothing is written until the stack pointer is on the kernel's boot stack;
/// 6. `rsp` = boot stack top, `rbp` = 0, one push for the ABI's stack alignment at entry;
/// 7. `rdi` = `BootInfo` (direct-map address), jump.
///
/// # Safety
/// Boot services must have been exited, and the tables at `pml4_phys` must map this code at
/// its own address, the boot stack and the kernel.
pub unsafe fn jump_to_kernel(pml4_phys: u64, stack_top: u64, boot_info_va: u64, entry_va: u64) -> ! {
    asm!(
        "cli",
        "mov ecx, 0xC0000080",
        "rdmsr",
        "or eax, 0x800",
        "wrmsr",
        "mov ecx, 0x277",
        "mov eax, 0x00070106",
        "mov edx, 0x00070106",
        "wrmsr",
        "mov rax, cr0",
        "or rax, 0x10000",
        "mov cr0, rax",
        "mov rax, cr4",
        "and rax, -129", // clear bit 7, PGE
        "mov cr4, rax",
        "mov cr3, r8",
        "mov rsp, r9",
        "xor ebp, ebp",
        "push 0",
        "mov rdi, r10",
        "jmp r11",
        in("r8") pml4_phys,
        in("r9") stack_top,
        in("r10") boot_info_va,
        in("r11") entry_va,
        options(noreturn)
    )
}
