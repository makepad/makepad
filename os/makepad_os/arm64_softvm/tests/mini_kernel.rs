#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
extern crate std;

#[allow(dead_code)]
#[path = "../src/test_asm.rs"]
mod test_asm;
#[path = "mini_kernel/asm.rs"]
mod asm;
#[path = "mini_kernel/board.rs"]
mod board;
#[path = "mini_kernel/io.rs"]
mod io;

use crate::test_asm::mrs;
use alloc::{boxed::Box, string::String, vec::Vec};
use asm::*;
use core::{fmt::Write, sync::atomic::AtomicBool};
use makepad_os_arm64_softvm::{
    boot::{DEFAULT_CMDLINE, KERNEL_PA}, bus::TIMER_VIRT_IRQ, compute_image_binding_hash,
    OverlayDiffEntry, SeededEntropy, SessionCheckpoint, SoftVm, SoftVmConfig, StepOutcome, RAM_MIN,
};
use makepad_os_core::{arm64::{branch_to, ImageHeader}, ota::Sha256};

fn mini_kernel() -> Vec<u8> {
    let mut c = Code::new();
    let mut data = Data::default();
    board::discover(&mut c);
    board::mmu_and_el0(&mut c);
    board::timer(&mut c);
    c.emit(mrs(24, (3, 3, 2, 4, 0))); // RNDR through the injected source
    io::devices(&mut c, &mut data);
    let mut image = Vec::new();
    for (addr, section) in [(KERNEL_PA + 64, c.finish(KERNEL_PA + 64)),
        (VECTORS + 0x280, board::irq()), (VECTORS + 0x400, board::lower_sync()), (DATA, data.0)] {
        let start = (addr - KERNEL_PA) as usize;
        assert!(image.len() <= start, "overlapping kernel sections");
        image.resize(start, 0);
        image.extend_from_slice(&section);
    }
    let h = ImageHeader { code0: branch_to(64), text_offset: 0, image_size: image.len() as u64, flags: 2 };
    image[..64].copy_from_slice(&h.encode());
    image
}

fn step(v: &mut SoftVm) -> StepOutcome {
    let outcome = v.run(1_000_000, &AtomicBool::new(false));
    assert!(matches!(outcome, StepOutcome::WaitingForInterrupt { .. } | StepOutcome::Shutdown),
        "{outcome:?}, pc={:#x} el={} elr={:#x} esr={:#x} far={:#x} regs={:x?}",
        v.cpu.pc, v.cpu.el, v.cpu.elr_el1, v.cpu.esr_el1, v.cpu.far_el1, &v.cpu.regs[..32]);
    outcome
}

fn execute(checkpoint: bool) -> [u8; 32] {
    let mut cfg = SoftVmConfig::for_tests(RAM_MIN);
    cfg.rng_seed = [3; 32];
    let mut vm = SoftVm::new(cfg).unwrap();
    let image = mini_kernel();
    let layout = vm.load_linux_image(&image, None).unwrap();
    assert_eq!(vm.cpu.x(0), layout.dtb_pa);
    let binding = compute_image_binding_hash(&image, None, DEFAULT_CMDLINE);
    assert_eq!(vm.image_binding_hash, binding);
    assert!(matches!(step(&mut vm), StepOutcome::WaitingForInterrupt { wake_in_ns: Some(_) }));
    vm.advance_idle_clock_exact(vm.cpu.cntv_cval_el0 - vm.cpu.virtual_ticks);
    assert_eq!(step(&mut vm), StepOutcome::WaitingForInterrupt { wake_in_ns: None });
    assert_eq!(vm.ram.try_read_u64(RECORD).unwrap(), RO_PAGE);
    assert_eq!(vm.ram.try_read_u32(RECORD + 8).unwrap(), TIMER_VIRT_IRQ);
    assert_eq!(vm.ram.try_read_u64(RO_PAGE).unwrap(), 99);
    assert_eq!(vm.cpu.v[0], u128::from_le_bytes([3f32.to_le_bytes(); 4].concat().try_into().unwrap()));
    assert_eq!(vm.cpu.cur_asid, 0x23);
    assert!(vm.bus.virtio_fs.device().is_mounted());
    assert_eq!(vm.bus.virtio_fs.device().open_handles(), 2);

    if checkpoint {
        let key = [0x73; 32];
        let cp = vm.snapshot_checkpoint().unwrap();
        let blob = cp.to_bytes_authenticated(&key).unwrap();
        let cp = SessionCheckpoint::from_bytes_authenticated(&blob, &key, &binding).unwrap();
        vm = SoftVm::from_checkpoint(&cp, vm.into_workspace(), Box::new(SeededEntropy::new([9; 32]))).unwrap();
        assert!(vm.cpu.wfi);
    }
    let uart = vm.bus.uart.drain_tx();
    let hvc0 = vm.bus.virtio_console.drain_tx(0);
    let port1 = vm.bus.virtio_console.drain_tx(1);
    assert_eq!(uart, BANNER);
    assert_eq!(hvc0, HVC0);
    assert_eq!(port1, (0..=255).collect::<Vec<u8>>());
    assert_eq!(vm.bus.virtio_console.push_rx(1, &port1), 256);
    assert_eq!(step(&mut vm), StepOutcome::Shutdown);
    assert_eq!(vm.workspace_vfs().diff().unwrap(), [OverlayDiffEntry::AddedFile {
        path: "done".into(), mode: 0o644, size: CONTENT.len() as u64, sha256: Sha256::digest(CONTENT),
    }]);
    let mut hash = Sha256::new();
    hash.update(&vm.cpu.retired_insns.to_le_bytes());
    for x in &vm.cpu.regs[..33] { hash.update(&x.to_le_bytes()); }
    for q in &vm.cpu.v { hash.update(&q.to_le_bytes()); }
    hash.update(&vm.cpu.fpsr.to_le_bytes());
    for out in [uart, hvc0, port1] {
        hash.update(&(out.len() as u64).to_le_bytes());
        hash.update(&out);
    }
    hash.finalize()
}

#[test]
fn bare_metal_aarch64_mini_kernel_full_system_e2e() {
    execute(true);
}

#[test]
fn determinism_execution_hash_identical() {
    let restored = execute(true);
    assert_eq!(restored, execute(false), "restored and uninterrupted executions");
    let mut hex = String::with_capacity(64);
    for byte in restored {
        write!(&mut hex, "{byte:02x}").unwrap();
    }
    std::println!("mini_kernel_exec_sha256={hex}");
}
