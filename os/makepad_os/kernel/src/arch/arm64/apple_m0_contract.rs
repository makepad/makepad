//! Hardware contracts shared by the Apple boot path and host tests.
#![forbid(unsafe_code)]

use makepad_os_core::apple_dart::{self as dart, DMA_IOVA_BASE, T8132_USB_VM_BASE};
use makepad_os_core::apple_dwc3::depcmd_regs;
use makepad_os_core::apple_silicon::{AicGen, AicNode};
use makepad_os_core::dtb::{DtbMemRegion, DtbView};

pub const EP_COUNT: usize = 6;
pub const EVENT_OFF: usize = 0;
pub const TRB_OFF: usize = 4096;
pub const TRB_STRIDE: usize = 512;
pub const BUF_OFF: [usize; EP_COUNT] = [8192, 12288, 16384, 32768, 0, 0];
pub const CAPACITY: [usize; EP_COUNT] = [4096, 4096, 16384, 32768, 0, 0];
pub const PING_CAP_REPORTED: u32 = 1 << 4;
pub const PING_CAP_AP_WDT_OK: u32 = 1 << 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsbDartPlan {
    pub dwc3_base: u64,
    pub dwc3_len: u32,
    pub dart_llt_base: u64,
    pub dart_blk_base: Option<u64>,
    pub sid_mask: u32,
    pub iova_base: u64,
}

pub fn resolve_usb_dart_plan(dtb: &DtbView, chip: u16) -> Result<UsbDartPlan, &'static str> {
    let n = dtb.find_node(|n| n.is_enabled() && n.is_compatible("makepad,apple-usb-drd")).ok_or("no USB device port")?;
    let sid = n.prop("apple,dart-sid").and_then(|p| p.as_u32()).ok_or("no USB DART SID")?;
    let sid_mask = match n.prop("apple,dart-sid-mask") {
        Some(p) => p.as_u32().ok_or("invalid USB DART SID mask")?,
        None => 1u32.checked_shl(sid).ok_or("USB DART SID out of range")? | u32::from(chip == 0x8132),
    };
    if sid_mask == 0 { return Err("empty USB DART SID mask"); }
    let dart_len = dart::ttbr((31 - sid_mask.leading_zeros()) as u8) + 4;
    let window = |name, len| {
        let (base, size) = n.reg_by_name(name)?;
        (base != 0 && base & 3 == 0 && size >= u64::from(len) && base.checked_add(size).is_some()).then_some(base)
    };
    let dwc3_len = depcmd_regs((EP_COUNT - 1) as u8)[3] + 4;
    let dwc3_base = window("dwc3", dwc3_len).ok_or("missing or short DWC3 window")?;
    let dart_llt_base = window("dart", dart_len).ok_or("missing or short DART window")?;
    let dart_blk_base = if n.prop("reg-names").is_some_and(|p| p.strings().any(|s| s == "dart-blk")) {
        Some(window("dart-blk", dart_len).ok_or("invalid DARTBLK window")?)
    } else if chip == 0x8132 {
        Some(dart_llt_base.checked_add(0x8_0000).ok_or("DARTBLK overflow")?)
    } else { None };
    let iova_base = match n.prop("apple,dart-vm-base") {
        Some(p) => p.as_u64().ok_or("invalid USB DART VM base")?,
        None if chip == 0x8132 => T8132_USB_VM_BASE,
        None => u64::from(DMA_IOVA_BASE),
    };
    Ok(UsbDartPlan { dwc3_base, dwc3_len, dart_llt_base, dart_blk_base, sid_mask, iova_base })
}

pub fn effective_aic_event(node: AicNode) -> Option<DtbMemRegion> {
    let core = node.registers;
    let offset = match (node.gen, node.event) {
        (AicGen::V1, _) => 0x2004,
        (_, Some(r)) => return (r.base & 3 == 0 && r.size >= 4 && r.base.checked_add(r.size).is_some()).then_some(r),
        (AicGen::V3, None) => 0x40000,
        (AicGen::V2, None) => return None,
    };
    core.base.checked_add(core.size)?;
    (offset + 4 <= core.size).then(|| DtbMemRegion { base: core.base + offset, size: 4 })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BringupPolicy {
    pub smc: bool,
    pub smp: bool,
    pub pcie: bool,
    pub usb_host: bool,
    pub ans_nvme: bool,
}
impl BringupPolicy {
    pub const fn for_chip(chip: u16) -> Self {
        let verified = matches!(chip, 0x8103 | 0x6000..=0x6002 | 0x8112 | 0x6020..=0x6022);
        Self { smc: verified, smp: verified, pcie: verified, usb_host: verified, ans_nvme: verified }
    }
}

pub const WDT_RESET_CHANNELS: [u32; 3] = [0x10, 0, 0x20];
pub const WDT_CLOCK_HZ: u32 = 24_000_000;
pub const WDT_RECOVERY_SECS: u32 = 30;
pub const WDT_RECOVERY_CHANNEL: u32 = WDT_RESET_CHANNELS[0];
pub const WDT_RECOVERY_MAX_SECS: u32 = 170;

/// One six-write group per reset attempt, with a settling delay between groups.
pub fn wdt_reset_writes(bite_ticks: u32) -> impl Iterator<Item = [(u32, u32); 6]> {
    let [wd1, wd0, wd2] = WDT_RESET_CHANNELS;
    [Some((wd1, bite_ticks)), (bite_ticks != 0).then_some((wd1, 0)), Some((wd0, bite_ticks)), Some((wd2, bite_ticks))]
        .into_iter().flatten().map(|(base, bite)| {
            [(base + 12, 0), (base, 0), (base + 4, bite), (base + 8, bite), (base + 12, 4), (base, 0)]
        })
}

/// Six-write sequence arming WD1 (`0x10..0x1c`, 24 MHz) for a bounded recovery reset.
pub fn wdt_recovery_writes(secs: u32) -> [(u32, u32); 6] {
    let bite = secs.clamp(1, WDT_RECOVERY_MAX_SECS).saturating_mul(WDT_CLOCK_HZ);
    let base = WDT_RECOVERY_CHANNEL;
    [(base + 12, 0), (base, 0), (base + 4, bite), (base + 8, bite), (base + 12, 4), (base, 0)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::apple_adt::{synthesize_apple_fdt, AdtView};
    use makepad_os_core::apple_dart::{DartTables, DMA_SLAB_BYTES};
    use makepad_os_core::apple_silicon::AicLayout;

    fn adt_node(name: &str, props: &[(&str, &[u8])], children: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = ((props.len() + 1) as u32).to_le_bytes().to_vec();
        bytes.extend((children.len() as u32).to_le_bytes());
        let name = [name.as_bytes(), &[0]].concat();
        for (key, value) in core::iter::once(("name", name.as_slice())).chain(props.iter().copied()) {
            let mut field = [0; 32];
            field[..key.len()].copy_from_slice(key.as_bytes());
            bytes.extend(field);
            bytes.extend((value.len() as u32).to_le_bytes());
            bytes.extend(value);
            bytes.resize(bytes.len().next_multiple_of(4), 0);
        }
        for child in children { bytes.extend(child); }
        bytes
    }

    #[test]
    fn m0_usb_dart_plan_derives_t8132_defaults_from_v11_fdt() {
        let reg = |base: u64| [base.to_le_bytes(), 0x10000u64.to_le_bytes()].concat();
        let port = adt_node("usb-drd0", &[("reg", &reg(0x4_0228_0000)), ("dart-sid", &1u32.to_le_bytes())], &[]);
        let dart = adt_node("dart-usb0", &[("reg", &reg(0x4_02f0_0000))], &[]);
        let chosen = adt_node("chosen", &[("chip-id", &0x8132u32.to_le_bytes())], &[]);
        let wdt = adt_node("wdt", &[("reg", &reg(0x3_882b_0000))], &[]);
        let io = adt_node("arm-io", &[("ranges", &[])], &[port, dart, wdt]);
        let adt = adt_node("device-tree", &[], &[chosen, io]);
        let mut fdt = [0; 4096];
        let len = synthesize_apple_fdt(&AdtView::parse(&adt).unwrap(), None, 1 << 40, 1 << 30, &[], &mut fdt).unwrap();
        let tree = DtbView::parse(&fdt[..len]).unwrap();
        let wdt = tree.find_by_compatible("apple,wdt").unwrap();
        assert_eq!(wdt.reg(0).unwrap().0, 0x3_882b_0000);
        assert!(wdt.reg_by_name("ap-deadline").is_none() && wdt.reg_by_name("ap-config").is_none());
        let plan = resolve_usb_dart_plan(&tree, 0x8132).unwrap();
        assert_eq!((plan.dwc3_base, plan.dwc3_len), (0x4_0228_0000, 0xc860));
        assert_eq!((plan.dart_llt_base, plan.dart_blk_base), (0x4_02f0_0000, Some(0x4_02f8_0000)));
        assert_eq!((plan.sid_mask, plan.iova_base), (3, 0x100_0000_4000));
        let other = resolve_usb_dart_plan(&tree, 0x8112).unwrap();
        assert_eq!((other.dart_blk_base, other.sid_mask, other.iova_base), (None, 2, 0x4000));
        assert_eq!((PING_CAP_REPORTED, PING_CAP_AP_WDT_OK), (0x10, 0x20));
    }

    #[test]
    fn m0_usb_dart_plan_prefers_explicit_fdt_override_properties() {
        // A v17 FDT with the three named windows and an explicit stream mask and DMA base.
        let mut blob = vec![0u8; 56];
        let mut names = Vec::new();
        fn prop(blob: &mut Vec<u8>, names: &mut Vec<u8>, name: &str, value: &[u8]) {
            for word in [3, value.len() as u32, names.len() as u32] { blob.extend(word.to_be_bytes()); }
            names.extend(name.bytes().chain([0]));
            blob.extend(value);
            blob.resize(blob.len().next_multiple_of(4), 0);
        }
        blob.extend([1u32.to_be_bytes(), [0; 4]].concat());
        prop(&mut blob, &mut names, "#address-cells", &2u32.to_be_bytes());
        prop(&mut blob, &mut names, "#size-cells", &2u32.to_be_bytes());
        blob.extend([1u32.to_be_bytes(), *b"usb\0"].concat());
        let regs: Vec<_> = [0x4_0228_0000u64, 0x10000, 0x4_02f0_0000, 0x10000, 0x4_0310_0000, 0x10000]
            .into_iter().flat_map(u64::to_be_bytes).collect();
        prop(&mut blob, &mut names, "compatible", b"makepad,apple-usb-drd\0");
        prop(&mut blob, &mut names, "reg", &regs);
        prop(&mut blob, &mut names, "reg-names", b"dwc3\0dart\0dart-blk\0");
        prop(&mut blob, &mut names, "apple,dart-sid", &1u32.to_be_bytes());
        prop(&mut blob, &mut names, "apple,dart-sid-mask", &0x82u32.to_be_bytes());
        prop(&mut blob, &mut names, "apple,dart-vm-base", &0x110_0000_8000u64.to_be_bytes());
        blob.extend([2u32, 2, 9].into_iter().flat_map(u32::to_be_bytes));
        let strings = blob.len() as u32;
        blob.extend(&names);
        let header = [0xd00dfeed, blob.len() as u32, 56, strings, 40, 17, 16, 0, names.len() as u32, strings - 56];
        for (dst, word) in blob.chunks_exact_mut(4).zip(header) { dst.copy_from_slice(&word.to_be_bytes()); }
        let p = resolve_usb_dart_plan(&DtbView::parse(&blob).unwrap(), 0x8132).unwrap();
        assert_eq!((p.dart_blk_base, p.sid_mask, p.iova_base), (Some(0x4_0310_0000), 0x82, 0x110_0000_8000));
    }

    #[test]
    fn m0_usb_slab_offsets_disjoint_and_within_64k() {
        let mut tables = DartTables::EMPTY;
        let slab = 0x100_0002_0000;
        tables.map_dma_slab_at(slab - 0x10000, slab, T8132_USB_VM_BASE, 42).unwrap();
        let mut ranges = vec![(EVENT_OFF, 4096), (TRB_OFF, EP_COUNT * TRB_STRIDE)];
        ranges.extend(BUF_OFF.into_iter().zip(CAPACITY).filter(|&(_, len)| len != 0));
        ranges.sort_unstable();
        let mut previous_end = 0;
        for (off, len) in ranges {
            assert!(off >= previous_end && off + len <= DMA_SLAB_BYTES);
            for pos in [off, off + len - 1] {
                let iova = T8132_USB_VM_BASE + pos as u64;
                let entry = u64::from_le(tables.leaves[((iova >> 14) & 0x7ff) as usize]);
                let pa = ((entry & 0x3f_ffff_fc00) << 4) | (iova & 0x3fff);
                assert_eq!(pa, slab + pos as u64);
            }
            previous_end = off + len;
        }
    }

    #[test]
    fn m0_aic3_resolves_default_iack_offset_0x40000() {
        let mut node = AicNode { gen: AicGen::V3, registers: DtbMemRegion { base: 0x3_8100_0000, size: 0x1cc000 }, event: None, die_count: 1 };
        assert_eq!(AicLayout::from_info(node.gen, 64, 64).unwrap().lines, 64);
        assert_eq!(effective_aic_event(node), Some(DtbMemRegion { base: 0x3_8104_0000, size: 4 }));
        node.registers.size = 0x40003;
        assert_eq!(effective_aic_event(node), None);
        node.event = Some(DtbMemRegion { base: 0x4000, size: 4 });
        assert_eq!(effective_aic_event(node), node.event);
    }

    #[test]
    fn m0_bringup_policy_disables_unverified_probes_on_t8132() {
        for chip in [0x8132, 0, 0x8122, 0x8142, 0x6003, 0x6010, 0x8103, 0x6000, 0x6001, 0x6002, 0x8112, 0x6020, 0x6021, 0x6022] {
            let p = BringupPolicy::for_chip(chip);
            let enabled = [0x8103, 0x6000, 0x6001, 0x6002, 0x8112, 0x6020, 0x6021, 0x6022].contains(&chip);
            assert_eq!([p.smc, p.smp, p.pcie, p.usb_host, p.ans_nvme], [enabled; 5], "chip {chip:x}");
        }
    }

    #[test]
    fn m0_wdt_reset_channel_sequence() {
        for bite in [0, 1, 37] {
            let mut steps = wdt_reset_writes(bite);
            let mut attempts = vec![(0x10, bite)];
            if bite != 0 { attempts.push((0x10, 0)); }
            attempts.extend([(0x00, bite), (0x20, bite)]);
            for (base, b) in attempts {
                assert_eq!(steps.next(), Some([(base + 12, 0), (base, 0), (base + 4, b), (base + 8, b), (base + 12, 4), (base, 0)]));
            }
            assert_eq!(steps.next(), None);
        }
    }

    #[test]
    fn m3_wdt_recovery_writes_arm_wd1_with_clamped_24mhz_ticks() {
        let expect = |bite| [(0x1c, 0), (0x10, 0), (0x14, bite), (0x18, bite), (0x1c, 4), (0x10, 0)];
        assert_eq!(wdt_recovery_writes(WDT_RECOVERY_SECS), expect(30 * WDT_CLOCK_HZ));
        assert_eq!(wdt_recovery_writes(0), expect(WDT_CLOCK_HZ));
        assert_eq!(wdt_recovery_writes(999), expect(WDT_RECOVERY_MAX_SECS * WDT_CLOCK_HZ));
    }
}
