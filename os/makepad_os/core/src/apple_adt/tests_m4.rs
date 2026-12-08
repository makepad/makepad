//! Firmware bindings used by the t8132 override FDT.
#![forbid(unsafe_code)]

use super::*;
use crate::apple_silicon::ApplePlatformInfo;
use crate::dtb::{DtbNode, DtbView};
use alloc::{format, vec, vec::Vec};

const FULL: Region = Region { base: 0x100_0000_0000, size: 0x4_0000_0000 };
const OS: Region = Region { base: 0x100_0135_4000, size: 0x3_df63_8000 };
const VM_BASE: u64 = 0x100_0000_4000;
const AIC_REGS: [u64; 2] = [0x1_8100_0000, 0x1cc000];
const WDT_REGS: [u64; 10] = [
    0x1_882b_0000, 0x4000, 0x1_882b_c224, 4, 0x1_882b_8008, 4, 0x1_882b_802c, 4, 0x1_882b_8020, 4,
];

fn words(values: &[u64]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn node(name: &str, properties: &[(&str, &[u8])], children: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = (1 + properties.len() as u32).to_le_bytes().to_vec();
    bytes.extend((children.len() as u32).to_le_bytes());
    let name = [name.as_bytes(), b"\0"].concat();
    for (key, value) in core::iter::once(("name", name.as_slice())).chain(properties.iter().copied()) {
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

fn tree(chip: u32, chosen_children: &[Vec<u8>], devices: &[Vec<u8>]) -> Vec<u8> {
    let chosen = node("chosen", &[
        ("chip-id", &chip.to_le_bytes()), ("board-id", &0x2au32.to_le_bytes()),
        ("dram-base", &FULL.base.to_le_bytes()), ("dram-size", &FULL.size.to_le_bytes()),
    ], chosen_children);
    let ranges = words(&[
        0, 0x2_0000_0000, 0x3_a000_0000,
        0x4_0000_0000, 0x4_0000_0000, 0x407_4000,
        0x4_0800_0000, 0x4_0800_0000, 0x407_4000,
        0x4_1000_0000, 0x4_1000_0000, 0x407_4000,
    ]);
    let io = node("arm-io", &[("ranges", &ranges)], devices);
    node("device-tree", &[], &[chosen, io])
}

fn aic(regs: &[u64], offset: &[u8]) -> Vec<u8> {
    node("aic", &[("compatible", b"aic,3\0"), ("reg", &words(regs)), ("aic-iack-offset", offset)], &[])
}

fn wdt(name: &str, version: u32, regs: &[u64]) -> Vec<u8> {
    node(name, &[("wdt-version", &version.to_le_bytes()), ("reg", &words(regs))], &[])
}

fn storage(version: Option<u32>) -> [Vec<u8>; 2] {
    let regs = words(&[0x2_85c5_0000, 0xc000]);
    let mut props: Vec<(&str, &[u8])> = vec![("compatible", b"sart,coastguard\0"), ("reg", &regs)];
    let version = version.map(u32::to_le_bytes);
    if let Some(ref v) = version { props.push(("sart-version", v)); }
    let ans = words(&[0x2_8160_0000, 0x88000, 0x2_8105_0000, 0x4000, 0, 0, 0x2_85cc_0000, 0x60000]);
    [node("sart-ans", &props, &[]), node("ans", &[("reg", &ans)], &[])]
}

fn usb(index: u32, dual_dart: bool) -> [Vec<u8>; 2] {
    let offset = u64::from(index) * 0x0800_0000;
    let mapper_handle = (0x10d + index * 6).to_le_bytes();
    let mapper = node(&format!("mapper-usb{index}"), &[("reg", &1u32.to_le_bytes()), ("AAPL,phandle", &mapper_handle)], &[]);
    let mut regs = words(&[0x4_02f0_0000 + offset, 0xc000]);
    if dual_dart { regs.extend(words(&[0x4_02f8_0000 + offset, 0xc000])); }
    let vm_base = VM_BASE.to_le_bytes();
    let mut props: Vec<(&str, &[u8])> = vec![("reg", &regs), ("compatible", b"dart,t8110\0")];
    if dual_dart {
        props.push(("remap", &[0, 1, 0, 0]));
        props.push(("vm-base", &vm_base));
    }
    let dart = node(&format!("dart-usb{index}"), &props, &[mapper]);
    let dwc3 = words(&[0x4_0228_0000 + offset, 0x11800]);
    let mut props: Vec<(&str, &[u8])> = vec![("reg", &dwc3), ("iommu-parent", &mapper_handle)];
    if index != 0 { props.push(("usb-restore-disable", &[])); }
    [dart, node(&format!("usb-drd{index}"), &props, &[])]
}

fn override_fdt(adt: &AdtView<'_>) -> Vec<u8> {
    let os = adt.os_dram_region().unwrap();
    let mut out = vec![0; 4096];
    let len = synthesize_apple_fdt(adt, None, os.base, os.size, &[], &mut out).unwrap();
    out.truncate(len);
    out
}

fn named_regs(node: &DtbNode<'_>, expected: &[(&str, Region)]) {
    let names = node.prop("reg-names").unwrap();
    assert!(names.strings().eq(expected.iter().map(|(name, _)| *name)), "{} reg-names", node.name);
    assert_eq!(names.value.last(), Some(&0));
    assert_eq!(node.prop("reg").unwrap().value.len(), expected.len() * 16);
    for &(name, r) in expected {
        assert_eq!(node.reg_by_name(name), Some((r.base, r.size)), "{} {name}", node.name);
    }
}

#[test]
fn m1_fdt_synthesis_emits_t8132_aic_event_dual_dart_and_sart_v3() {
    let reservations = [
        Region { base: FULL.base, size: 0x135_4000 },
        Region { base: 0x100_0400_0000, size: 0x5e40_0000 },
        Region { base: 0x103_e098_c000, size: 0x1f67_4000 },
    ];
    let map = node("carveout-memory-map", &[
        ("region-id-24", &words(&[OS.base, OS.size])),
        ("region-id-1", &words(&[reservations[0].base, reservations[0].size])),
        ("region-id-4", &words(&[reservations[2].base, reservations[2].size])),
        ("region-id-45", &words(&[reservations[1].base, reservations[1].size])),
    ], &[]);
    let mut devices = vec![aic(&AIC_REGS, &0x40000u64.to_le_bytes()), wdt("wdt", 2, &WDT_REGS)];
    devices.extend(storage(Some(3)));
    devices.extend(usb(0, true));
    devices.extend(usb(1, true));
    devices.extend(usb(2, false)); // Additional coverage for an unremapped, single-DART host.
    let bytes = tree(0x8132, &[map], &devices);
    let adt = AdtView::parse(&bytes).unwrap();
    let hw = adt.summarize().unwrap();
    assert_eq!((hw.chip_id, hw.board_id, hw.die_count), (0x8132, 0x2a, 1));
    assert_eq!(hw.reserved.as_slice(), reservations);
    assert_eq!(adt.dram_region(), Some(FULL));
    assert_eq!(adt.os_dram_region(), Some(OS));
    let out = override_fdt(&adt);
    assert_eq!(out[20..24], 17u32.to_be_bytes());
    let dtb = DtbView::parse(&out).unwrap();
    assert_eq!(dtb.total_size(), out.len());
    assert!(dtb.machine_is("apple,t8132"));
    let info = ApplePlatformInfo::from_dtb(&dtb).unwrap();
    assert_eq!(info.memory.as_slice(), [OS]);
    assert_eq!(info.memory.dropped, 0);
    assert_eq!(info.reserved_memory, hw.reserved);
    assert_eq!(info.reserved_memory.dropped, 0);

    let aic = hw.aic.unwrap();
    assert_eq!(aic.gen, AicGen::V3);
    assert_eq!(aic.registers, Region { base: 0x3_8100_0000, size: 0x1cc000 });
    assert_eq!(aic.event, Some(Region { base: 0x3_8104_0000, size: 4 }));
    assert_eq!(info.aic, Some(aic));
    named_regs(&dtb.find_by_compatible("apple,aic3").unwrap(), &[("core", aic.registers), ("event", aic.event.unwrap())]);

    let wdt = Region { base: 0x3_882b_0000, size: 0x4000 };
    let deadline = Region { base: 0x3_882b_8008, size: 4 };
    let config = Region { base: 0x3_882b_802c, size: 4 };
    assert_eq!(hw.wdt, [Some(wdt), None]);
    assert_eq!((hw.wdt_ap_deadline, hw.wdt_ap_config), (Some(deadline), Some(config)));
    named_regs(&dtb.find_by_compatible("apple,wdt").unwrap(), &[("wdt", wdt), ("ap-deadline", deadline), ("ap-config", config)]);

    let ans = adt.ans_nvme().unwrap().unwrap();
    assert!(ans.sart_v3);
    assert_eq!(ans.asc, Region { base: 0x4_8160_0000, size: 0x88000 });
    assert_eq!(ans.nvme, Region { base: 0x4_85cc_0000, size: 0x60000 });
    assert_eq!(ans.sart, Some(Region { base: 0x4_85c5_0000, size: 0xc000 }));
    let nvme = dtb.find_by_compatible("apple,nvme-ans2").unwrap();
    named_regs(&nvme, &[("nvme", ans.nvme), ("asc", ans.asc), ("sart", ans.sart.unwrap())]);
    assert_eq!(nvme.prop("apple,sart-version").unwrap().as_u32(), Some(3));

    assert_eq!(hw.usb_hosts.iter().flatten().count(), 2);
    let ports = [hw.usb_dfu.unwrap(), hw.usb_hosts[0].unwrap(), hw.usb_hosts[1].unwrap()];
    for (i, port) in ports.into_iter().enumerate() {
        let offset = i as u64 * 0x0800_0000;
        let dart = Region { base: 0x4_02f0_0000 + offset, size: 0xc000 };
        let blk = Region { base: 0x4_02f8_0000 + offset, size: 0xc000 };
        assert_eq!(port.is_dfu, i == 0);
        assert_eq!(port.dwc3, Region { base: 0x4_0228_0000 + offset, size: 0x11800 });
        assert_eq!(port.dart, Some(dart));
        assert_eq!(port.dart_blk, (i < 2).then_some(blk));
        assert_eq!(port.dart_sid, 1);
        let compat = if i == 0 { "makepad,apple-usb-drd" } else { "makepad,apple-usb-host" };
        let usb = dtb.find_node(|n| n.is_compatible(compat) && n.reg(0) == Some((port.dwc3.base, port.dwc3.size))).unwrap();
        let regs = [("dwc3", port.dwc3), ("dart", dart), ("dart-blk", blk)];
        named_regs(&usb, if i < 2 { &regs } else { &regs[..2] });
        assert_eq!(usb.prop("apple,dart-sid").unwrap().as_u32(), Some(1));
        if i < 2 {
            assert_eq!((port.dart_sid_mask, port.dart_vm_base), (3, VM_BASE));
            assert_eq!(usb.prop("apple,dart-sid-mask").unwrap().as_u32(), Some(3));
            assert_eq!(usb.prop("apple,dart-vm-base").unwrap().value, VM_BASE.to_be_bytes());
        } else {
            assert_eq!((port.dart_sid_mask, port.dart_vm_base), (2, 0));
            assert!(usb.prop("apple,dart-sid-mask").is_none());
            assert!(usb.prop("apple,dart-vm-base").is_none());
        }
    }
}

#[test]
fn aic_iack_offset_validates_width_alignment_and_extent_only_without_an_event_reg() {
    let summary = |regs: &[u64], offset: &[u8]| {
        let bytes = tree(0x8132, &[], &[aic(regs, offset)]);
        AdtView::parse(&bytes).unwrap().summarize()
    };
    assert_eq!(summary(&AIC_REGS, &0x40000u32.to_le_bytes()).unwrap().aic.unwrap().event,
        Some(Region { base: 0x3_8104_0000, size: 4 }));
    for width in [0, 2, 12] {
        assert_eq!(summary(&AIC_REGS, &vec![0; width]), Err(AdtError::InvalidProperty), "width {width}");
    }
    for off in [0x40002, AIC_REGS[1], u64::MAX - 3, u64::MAX] {
        assert_eq!(summary(&AIC_REGS, &off.to_le_bytes()), Err(AdtError::InvalidRange), "offset {off:#x}");
    }
    assert_eq!(summary(&[AIC_REGS[0] + 1, AIC_REGS[1]], &0u32.to_le_bytes()), Err(AdtError::InvalidRange));
    let explicit = [AIC_REGS[0], AIC_REGS[1], 0x1_8200_0000, 0x4000];
    assert_eq!(summary(&explicit, &[]).unwrap().aic.unwrap().event, Some(Region { base: 0x3_8200_0000, size: 0x4000 }));
}

#[test]
fn watchdog_emits_ap_windows_only_for_a_complete_version_two_pair() {
    let mut short = WDT_REGS;
    short[5] = 3;
    let mut unaligned = WDT_REGS;
    unaligned[6] += 1;
    for (devices, has_deadline, has_config) in [
        (vec![wdt("wdt", 1, &WDT_REGS)], false, false),
        (vec![wdt("wdt", 2, &WDT_REGS[..6])], true, false),
        (vec![wdt("wdt", 2, &short)], false, true),
        (vec![wdt("wdt", 2, &unaligned)], true, false),
        (vec![wdt("wdt", 2, &WDT_REGS), wdt("wdt0", 1, &WDT_REGS)], false, false),
    ] {
        let bytes = tree(0x8132, &[], &devices);
        let adt = AdtView::parse(&bytes).unwrap();
        let hw = adt.summarize().unwrap();
        assert_eq!((hw.wdt_ap_deadline.is_some(), hw.wdt_ap_config.is_some()), (has_deadline, has_config));
        let out = override_fdt(&adt);
        let wdt = DtbView::parse(&out).unwrap().find_by_compatible("apple,wdt").unwrap();
        assert_eq!(wdt.reg(0), Some((0x3_882b_0000, 0x4000)));
        assert!(wdt.reg(1).is_none());
        assert!(wdt.prop("reg-names").is_none());
    }
}

#[test]
fn coastguard_sart_uses_explicit_version_before_chip_fallback() {
    for (chip, version, v3) in [(0x8132, Some(3), true), (0x8132, Some(2), false), (0x8103, None, false), (0x8132, None, false)] {
        let bytes = tree(chip, &[], &storage(version));
        assert_eq!(AdtView::parse(&bytes).unwrap().ans_nvme().unwrap().unwrap().sart_v3, v3, "chip {chip:#x}, version {version:?}");
    }
}

#[test]
fn os_dram_requires_one_contained_majority_region() {
    let container = words(&[OS.base, OS.size]);
    let half = words(&[FULL.base, FULL.size / 2]);
    let outside = words(&[FULL.base + FULL.size / 2, FULL.size]);
    let overflow = words(&[FULL.base, u64::MAX]);
    let region_map = |props: &[(&str, &[u8])]| node("carveout-memory-map", props, &[]);
    for (maps, expected) in [
        (vec![], FULL),
        (vec![region_map(&[("region-id-1", &half), ("region-id-2", &outside)])], FULL),
        (vec![region_map(&[("region-id-24", &container), ("region-id-25", &container)])], FULL),
        (vec![region_map(&[("region-id-1", &overflow), ("other", &container), ("region-id-2", &[0; 8]), ("region-id-24", &container)])], OS),
    ] {
        let bytes = tree(0x8132, &maps, &[]);
        assert_eq!(AdtView::parse(&bytes).unwrap().os_dram_region(), Some(expected));
    }
}
