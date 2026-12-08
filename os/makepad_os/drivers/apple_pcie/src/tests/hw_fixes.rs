//! Real-hardware invariants from the slice 1 review: RW1C-safe PCI Express control writes (also
//! through a `&` accessor), ADT `ranges` as LE `u64` numbers, the 32-bit window below 4 GiB, MSI
//! and MSI-X exclusion with unused MSI-X entries masked, the doorbell guard, and a port whose
//! APPCLK never comes ready closed for config access.

use super::*;
use crate::ecam::OutboundAllocator;

/// A 16-bit control write through any accessor, as a generic driver would make it.
fn write_ctl(c: impl ConfigAccess, at: u16, v: u16) {
    c.write16(at, v)
}

#[test]
fn pcie_cap_rw1c_ranges_le_u64_and_mem32_below_4g() {
    let mut rig = Rig::new(&[(0, Link::PreTrained)]);
    let r0 = rig.root(0);
    let ep = rig.ecam.add(asm3142(r0));
    let pcie = rig.probe();
    let cfg = pcie.config(PciAddr::new(0, 1, 0, 0));
    // The ASM3142's PCI Express capability sits at 0x90: DEVCTL 0x98, LNKCTL 0xA0, SLTCTL 0xA8,
    // LNKCTL2 0xC0, each with RW1C status bits pending in the upper half.
    for (n, dword) in [0x98u16, 0xA0, 0xA8, 0xC0].into_iter().enumerate() {
        rig.ecam.set_cfg(ep, dword, 0x000F_0000 | 0x10);
        let value = 0x2850 + n as u16;
        if n % 2 == 0 {
            cfg.write16(dword, value);
        } else {
            write_ctl(&cfg, dword, value);
        }
        let last = *rig.w.of(ECAM).last().unwrap();
        assert_eq!((last.write, last.off, last.val), (true, ecam_off(1, 0, dword), u32::from(value)), "{dword:#x}: the status half is written as zeros (by value and through &)");
    }
    // A plain register outside those dwords keeps its upper half (read-modify-write).
    rig.ecam.set_cfg(ep, 0x9C, 0x1234_0000);
    cfg.write16(0x9C, 0x5);
    assert_eq!(rig.w.of(ECAM).last().unwrap().val, 0x1234_0005, "DEVCAP2-like dword: an ordinary merge");
    // Writing the status half itself still clears what is written.
    rig.ecam.set_cfg(ep, 0x98, 0x0003_2850);
    cfg.write16(0x9A, 0x1);
    assert_eq!(rig.w.of(ECAM).last().unwrap().val, 0x0001_2850, "a deliberate DEVSTS write keeps DEVCTL");

    // ADT ranges: a window whose CPU address and size need the upper cell.
    let mut adt = Vec::new();
    adt.extend(0x0300_0000u32.to_le_bytes());
    for v in [0x6_0000_0000u64, 0x7_0000_0000, 0x1_0000_0000] {
        adt.extend(v.to_le_bytes());
    }
    let mut out = [None; 1];
    assert_eq!(PcieRange::parse_adt_ranges(&adt, &mut out), 1);
    let r = out[0].unwrap();
    assert_eq!((r.pci_base, r.cpu_base, r.size, r.is_64bit), (0x6_0000_0000, 0x7_0000_0000, 0x1_0000_0000, true), "LE u64: low cell first");

    // The 32-bit window must lie wholly below 4 GiB of bus space; none here means no 32-bit BARs.
    let high = PcieRange { pci_base: 0x1_0000_0000, cpu_base: 0x6_0000_0000, size: 0x1000_0000, is_64bit: true, prefetchable: false };
    let straddle = PcieRange { pci_base: 0xF000_0000, cpu_base: 0x6_0000_0000, size: 0x2000_0000, is_64bit: false, prefetchable: false };
    for ranges in [[high], [straddle]] {
        assert_eq!(OutboundAllocator::new(&ranges).alloc_bar(0x4000, false, false), Err(HalError::NotFound), "{ranges:?}: no window that can hold a 32-bit BAR");
    }
}

#[test]
fn msi_msix_exclusive_unused_masked_doorbell_guarded_and_appclk_timeout_disables() {
    let mut rig = Rig::new(&[(0, Link::PreTrained)]);
    let r0 = rig.root(0);
    let xhci = rig.ecam.add(asm3142(r0));
    // iBoot left plain MSI on.
    let msi = rig.ecam.cfg(xhci, 0x50);
    rig.ecam.set_cfg(xhci, 0x50, msi | u32::from(MSI_CTRL_ENABLE) << 16);
    let mut pcie = rig.probe();
    let msix = Blk::new(&rig.w, MSIX);
    let ep = pcie.find_by_id(PCI_VENDOR_ASMEDIA, PCI_DEV_ASM3142).unwrap();
    pcie.enable_msi(ep, Some(&msix)).unwrap();
    assert_eq!((rig.ecam.cfg(xhci, 0x50) >> 16) & u32::from(MSI_CTRL_ENABLE), 0, "MSI goes off before MSI-X comes on");
    for i in 1..8u32 {
        assert_eq!(msix.get(0x2000 + i * 16 + MSIX_ENTRY_VECTOR_CTRL) & MSIX_ENTRY_CTRL_MASKED, MSIX_ENTRY_CTRL_MASKED, "unused MSI-X entry {i} masked");
    }
    assert_eq!(msix.get(0x2000 + MSIX_ENTRY_VECTOR_CTRL) & MSIX_ENTRY_CTRL_MASKED, 0, "entry 0 carries the vector");
    // And the other way: with MSI-X left on, plain MSI switches it off first.
    pcie.enable_msi(ep, None::<&Blk>).unwrap();
    assert_eq!((rig.ecam.cfg(xhci, 0x70) >> 16) & u32::from(MSIX_CTRL_ENABLE), 0, "MSI-X goes off before MSI comes on");
    assert_eq!((rig.ecam.cfg(xhci, 0x50) >> 16) & u32::from(MSI_CTRL_ENABLE), u32::from(MSI_CTRL_ENABLE));

    // The doorbell must be a dword in the guard band below 4 GiB; a polled set-up needs none.
    for (doorbell, ok) in [(0xFFFF_F000u64, true), (0x1_0000_0000, false), (0xFFFF_F002, false), (0x8000_0000, false)] {
        let mut r = Rig::new(&[(0, Link::PreTrained)]);
        let got = r.probe_with(PcieConfig { msi_doorbell: doorbell, ..PcieConfig::default() }, &mac_mini_ranges());
        assert_eq!(got.is_ok(), ok, "doorbell {doorbell:#x}");
        let mut r = Rig::new(&[(0, Link::PreTrained)]);
        assert!(r.probe_with(PcieConfig { msi_doorbell: doorbell, msi_count: 0, ..PcieConfig::default() }, &[]).is_ok());
    }

    // A port whose APPCLK never reports ready: clocks back off and its root port closed.
    let mut rig = Rig::new(&[(0, Link::PreTrained), (1, Link::Empty)]);
    let dead = Blk::new(&rig.w, 1);
    rig.ports[1].1 = dead.clone();
    let pcie = rig.probe();
    assert_eq!(pcie.port_state(1), PortState::Disabled, "APPCLK timeout: Disabled, not NoLink");
    assert_eq!(dead.get(port::APPCLK) & (port::APPCLK_EN | port::APPCLK_CGDIS), 0, "APPCLK and its gating override off again");
    assert!(rig.w.of(1).iter().all(|e| !(e.write && [port::REFCLK, port::PERST, port::LTSSMCTL].contains(&e.off))), "nothing past APPCLK is touched");
    let before = rig.w.of(ECAM).len();
    assert_eq!(pcie.config(PciAddr::new(0, 0, 1, 0)).read32(0), u32::MAX);
    assert_eq!(rig.w.of(ECAM).len(), before, "the clock-gated root port is never accessed");
    assert_ne!(pcie.port_state(0), PortState::Disabled, "the other port is unaffected");
}
