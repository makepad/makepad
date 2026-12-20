//! Firmware bindings used by the t8132 override FDT.
#![forbid(unsafe_code)]

use super::*;
use crate::apple_silicon::ApplePlatformInfo;
use makepad_os_core::dtb::{DtbNode, DtbView};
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
    tree_with_cpus(chip, chosen_children, devices, &[])
}

fn tree_with_cpus(chip: u32, chosen_children: &[Vec<u8>], devices: &[Vec<u8>], cpus: &[Vec<u8>]) -> Vec<u8> {
    tree_with_ranges(chip, chosen_children, devices, cpus, &[
        0, 0x2_0000_0000, 0x3_a000_0000,
        0x4_0000_0000, 0x4_0000_0000, 0x407_4000,
        0x4_0800_0000, 0x4_0800_0000, 0x407_4000,
        0x4_1000_0000, 0x4_1000_0000, 0x407_4000,
    ])
}

fn tree_with_ranges(chip: u32, chosen_children: &[Vec<u8>], devices: &[Vec<u8>], cpus: &[Vec<u8>], ranges: &[u64]) -> Vec<u8> {
    let chosen = node("chosen", &[
        ("chip-id", &chip.to_le_bytes()), ("board-id", &0x2au32.to_le_bytes()),
        ("dram-base", &FULL.base.to_le_bytes()), ("dram-size", &FULL.size.to_le_bytes()),
    ], chosen_children);
    let io = node("arm-io", &[("ranges", &words(ranges))], devices);
    node("device-tree", &[], &[chosen, io, node("cpus", &[], cpus)])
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
fn m2_fdt_emits_smc_ascv6_and_cpu_start() {
    use crate::apple_silicon::WakeMethod;
    let ids = [0u64, 1, 2, 3, 4, 5, 0x100, 0x101, 0x102, 0x103];
    let cpus: Vec<_> = ids.iter().enumerate().map(|(i, id)| {
        let enable = [0, 0x436f_7265u32, 1 << i].map(u32::to_le_bytes).concat();
        node(&format!("cpu{i}"), &[("reg", &id.to_le_bytes()), ("function-enable_core", &enable),
            ("cpu-impl-reg", &words(&[0x2_1005_0000 + (i as u64) * 0x10000, 0x20]))], &[])
    }).collect();
    let regs = words(&[0x1_8c60_0000, 0xc000]);
    for (chip, compat, expected) in [
        (0x8132, &b"iop,ascwrap-v6\0"[..], &b"iop,ascwrap-v6\0apple,smc\0"[..]),
        (0x8103, b"iop,ascwrap-v4\0", b"apple,smc\0"),
        (0x8112, b"iop,ascwrap-v4\0", b"apple,smc\0"),
    ] {
        let smc = node("smc", &[("compatible", compat), ("reg", &regs)], &[]);
        let pmgr = node("pmgr", &[("reg", &words(&[0x1_8070_0000, 0xcc000]))], &[]);
        let bytes = tree_with_cpus(chip, &[], &[smc, pmgr], &cpus);
        let out = override_fdt(&AdtView::parse(&bytes).unwrap());
        let dtb = DtbView::parse(&out).unwrap();
        for (i, &id) in ids.iter().enumerate() {
            let cpu = dtb.find_node(|n| n.name == "cpu" && n.reg(0) == Some((id, 0))).unwrap();
            if chip == 0x8132 {
                let start = if i < 6 { 0x3_8073_4008 } else { 0x3_8073_400c };
                assert_eq!(WakeMethod::from_cpu_node(&cpu), WakeMethod::ApplePmgr {
                    impl_reg_pa: 0x2_1005_0000 + (i as u64) * 0x10000, pmgr_start_pa: start, bit: i as u8 });
            } else {
                assert!(cpu.prop("apple,pmgr-cpu-start").is_none());
            }
        }
        let smc = dtb.find_by_compatible("apple,smc").unwrap();
        assert_eq!(smc.prop("compatible").unwrap().value, expected, "SMC compatible on t{chip:04x}");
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

// Register addresses below are arm-io offsets. The test tree translates them to physical
// addresses exactly once, including the display DARTs' 16 KiB secondary blocks.
#[derive(Clone, Copy, Default)]
struct DisplayFaults {
    wrong_parent: bool,
    short_pt: bool,
    bad_hpd: bool,
    extra_gates: bool,
    pt_in_os: bool,
    dual_blocks: bool,
}

const PIPE_BASES: [u64; 3] = [0x1_0a00_0000, 0x8600_0000, 0x2_8a00_0000];
const FW_PT: [u64; 3] = [0x103_ffee_c000, 0x103_ffe8_c000, 0x103_ffe2_c000];
const DISP_PMGR: u64 = 0x3_8070_0000;
const PMGR_OFFSETS: [[u64; 3]; 3] = [[0x240, 0x248, 0x10000], [0x1d8, 0x1e0, 0x1e8], [0x4e0, 0x4e8, 0x4f0]];

fn cells(values: &[u32]) -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() }

fn display_pmgr() -> Vec<u8> {
    let records: &[(u16, u8, u16, u16, u8, u8)] = &[
        (0x20, 0x10, 0, 0, 0, 0), (0x25, 0x18, 0, 0, 0, 0), (0x26, 0x18, 0x25, 0, 0, 0),
        (0x27, 0x18, 0x20, 0x26, 0, 0), (0x28, 2, 0x27, 0, 1, 27), (0x29, 0, 0x28, 0, 1, 28),
        (0x2a, 0x20, 0x29, 0, 1, 29), (0x34, 0x18, 0x20, 0x26, 0, 0), (0x35, 6, 0x34, 0, 2, 8),
        (0x36, 4, 0x35, 0, 2, 9), (0xb5, 0x20, 0x36, 0, 10, 0), (0x66, 0, 0, 0, 3, 25),
        (0x21, 0x18, 0, 0, 0, 0), (0x22, 0x18, 0x21, 0, 0, 0), (0x86, 0x18, 0x20, 0x22, 0, 0),
        (0x89, 2, 0x86, 0, 4, 28), (0x8a, 0, 0x89, 0, 4, 29), (0x8b, 0x20, 0x8a, 0, 4, 30),
        (0x138, 0x10, 0, 0, 0, 0), (0x139, 0x10, 0, 0, 0, 0), (0x13a, 0x10, 0, 0, 0, 0),
    ];
    let banks: Vec<_> = [0, 0x100, 0x200, 0x300, 0x400, 0x500, 0xc00, 0x4000, 0x8000, 0xc000, 0x10000]
        .into_iter().flat_map(|off| cells(&[0, off, 0])).collect();
    node("pmgr", &[("reg", &words(&[0x1_8070_0000, 0xcc000])), ("devices", &pmgr_records(records)), ("ps-regs", &banks)], &[])
}

fn pmgr_records(records: &[(u16, u8, u16, u16, u8, u8)]) -> Vec<u8> {
    let mut devices = Vec::new();
    for &(id, flags, a, b, group, offset) in records {
        let mut d = [0; 48];
        d[0] = flags;
        d[4..6].copy_from_slice(&a.to_le_bytes());
        d[6..8].copy_from_slice(&b.to_le_bytes());
        d[10] = offset;
        d[11] = group;
        d[26..28].copy_from_slice(&id.to_le_bytes());
        devices.extend(d);
    }
    devices
}

fn display_fixture(f: DisplayFaults) -> Vec<u8> {
    let mut devices = vec![
        display_pmgr(),
        node("aop-gpio", &[("reg", &words(&[0x1_9082_4000, 0x4000])), ("compatible", b"gpio,t8101\0"),
            ("AAPL,phandle", &cells(&[0xc2])), ("#gpio-pins", &cells(&[0x39]))], &[]),
        node("dp2hdmi-gpio0", &[("function-hdmi_hpd", &cells(&[0xc2, if f.bad_hpd { 0 } else { 0x4750_494f }, 0x29, 0x100])),
            ("function-force-dpfu", &cells(&[0xc2, 0x4750_494f, 0x24, 0]))], &[]),
        node("dptx-phy", &[("reg", &words(&[0x1_9a74_0000, 0x10000, 0x1_9a70_0000, 0x4000])),
            ("dp-switch-dfp-endpoint", &cells(&[4])), ("clock-gates", &cells(&[0x66])), ("power-gates", &cells(&[0x66]))], &[]),
    ];
    for (i, (dcp, disp)) in [("dcp", "disp0"), ("dcpext0", "dispext0"), ("dcpext1", "dispext1")].into_iter().enumerate() {
        let fw = [0x135, 0x140, 0x14a][i];
        let scan = fw + 2;
        let base = PIPE_BASES[i];
        let gates = cells(&[[0xb5, 0x2a, 0x8b][i]]);
        let scan_gates = if i == 0 { cells(&[0x13a, 0x13a, 0x139, 0x138]) } else { vec![] };
        devices.push(node(disp, &[("iommu-parent", &cells(&[scan, scan + 1])), ("clock-gates", &scan_gates), ("power-gates", &scan_gates)], &[]));
        devices.push(node(dcp, &[("compatible", b"iop,ascwrap-v6\0"), ("reg", &words(&[base + 0xe00000, 0x88000])),
            ("dp-switch-ufp-endpoint", &cells(&[i as u32])), ("iommu-parent", &cells(&[if f.wrong_parent && i == 0 { scan } else { fw }])),
            ("clock-gates", &gates), ("power-gates", &gates)], &[]));
        for (master, sid, phandle, off, size) in [(dcp, 23, fw, 0x340000, 0x20000), (disp, 0, scan, 0x300000, 0xc000)] {
            let vm_base = words(&[1 << 40]);
            let vm_size = words(&[if sid == 0 && i > 0 { 1 << 36 } else { 3 << 40 }]);
            let sid_size = words(&[1 << 36]);
            let sids = if sid == 0 { cells(&[0, 16]) } else { cells(&[sid]) };
            let remap = if sid == 0 { cells(&[1, 2, 5, 6, 7, 8, 9, 10, 0x1012]) } else { cells(&[0x171b]) };
            let start = if f.pt_in_os && i == 0 && sid == 23 { OS.base } else { FW_PT[i] + if sid == 0 { 0x30000 } else { 0 } };
            let pt = words(&[start, start + if sid == 0 { 0x20000 } else { 0x30000 }]);
            let tt = words(&[start, 2]);
            let blk = if f.dual_blocks { (base + off + 0x80000, 0x4000) }
                else if sid == 0 { (base + 0x314000, 0x4000) } else { (0x1_8079_c000, 0x4000) };
            let regs = words(&[base + off, size, blk.0, blk.1]);
            let inst_rec = |tag: &[u8; 4], name: &[u8]| -> [u8; 16] {
                let mut r = [0u8; 16];
                r[..4].copy_from_slice(tag);
                r[8..8 + name.len()].copy_from_slice(name);
                r
            };
            let inst: Vec<u8> = if f.dual_blocks {
                [inst_rec(b"TRAD", b"DARTLLT"), inst_rec(b"TRAD", b"DARTBLK")].concat()
            } else if sid == 0 {
                [inst_rec(b"TRAD", b"DART"), inst_rec(b"UMMS", b"SMMU")].concat()
            } else {
                [inst_rec(b"TRAD", b"DARTASC"), inst_rec(b"FPAG", b"PS_PROT")].concat()
            };
            let extra = cells(&[0x2a, 0x8b]);
            let power = cells(&[0x66, 0xb5]);
            let mut props: Vec<(&str, &[u8])> = vec![("reg", &regs), ("instance", &inst), ("sid", &sids), ("remap", &remap),
                ("vm-base", &vm_base), ("vm-size", &vm_size), (if sid == 0 { "l2-tt-0" } else { "l2-tt-23" }, &tt),
                (if sid == 0 { "pt-region-0" } else { "pt-region-23" },
                    if f.short_pt && i == 1 && sid == 23 { &pt[..8] } else { &pt })];
            if sid == 23 || i == 0 { props.push((if sid == 23 { "vm-size-23" } else { "vm-size-0" }, &sid_size)); }
            if f.extra_gates && i == 2 && sid == 0 {
                props.push(("clock-gates", &extra));
                props.push(("power-gates", &power));
            }
            let mapper = |suffix: &str, id, handle| node(&format!("mapper-{master}{suffix}"), &[
                ("reg", &cells(&[id])), ("AAPL,phandle", &cells(&[handle]))], &[]);
            let mut children = vec![mapper("", sid, phandle)];
            if sid == 0 {
                children.push(mapper("-piodma", 16, phandle + 1));
                if f.dual_blocks { children.reverse(); } // mapper lookup must follow the phandle
            }
            devices.push(node(&format!("dart-{master}"), &props, &children));
        }
    }
    tree(0x8132, &[node("carveout-memory-map", &[("region-id-24", &words(&[OS.base, OS.size]))], &[])], &devices)
}

#[test]
fn m4_display_graph_reads_all_three_pipes() {
    let bytes = display_fixture(DisplayFaults::default());
    let graph = AdtView::parse(&bytes).unwrap().display_graph();
    for (i, pipe) in graph.pipes.map(Option::unwrap).iter().enumerate() {
        let base = 0x2_0000_0000 + PIPE_BASES[i];
        assert_eq!(pipe.id, [DisplayPipeId::Dcp, DisplayPipeId::Ext(0), DisplayPipeId::Ext(1)][i]);
        assert_eq!(pipe.asc, Region { base: base + 0xe00000, size: 0x88000 });
        assert!(pipe.asc_v6);
        assert_eq!(pipe.ufp, Some(i as u8));
        assert!(pipe.domains_complete);
        assert_eq!(&pipe.domains[..pipe.domains_len as usize], PMGR_OFFSETS[i].map(|off| DISP_PMGR + off));
        for (dart, sid, off, size, mask, start, span) in [
            (pipe.fw_dart, 23, 0x340000, 0x20000, 0x0880_0000, FW_PT[i], 0x30000),
            (pipe.scan_dart, 0, 0x300000, 0xc000, 0x07e7, FW_PT[i] + 0x30000, 0x20000),
        ] {
            assert_eq!(dart.regs, Region { base: base + off, size });
            assert_eq!(dart.regs_blk, None);
            assert_eq!((dart.sid, dart.sid_mask, dart.vm_base, dart.vm_size), (sid, mask, 1 << 40, 1 << 36));
            assert_eq!(dart.pt, Some(AdtDartPt { sid, region: Region { base: start, size: span }, l2_tt: start }));
        }
    }
    let phy = graph.dptx.unwrap();
    assert_eq!(phy.regs, [Region { base: 0x3_9a74_0000, size: 0x10000 }, Region { base: 0x3_9a70_0000, size: 0x4000 }]);
    assert_eq!((phy.dfp, phy.domains_complete, phy.domains_len, phy.domains[0]), (Some(4), true, 1, DISP_PMGR + 0x3c8));
    assert_eq!(graph.hpd, Some(AdtHdmiHpd { pin: 0x29, pin_reg: Region { base: 0x3_9082_40a4, size: 4 } }));
}

fn be64(values: &[u64]) -> Vec<u8> { values.iter().flat_map(|x| x.to_be_bytes()).collect() }

#[test]
fn m3_adt_apcie_t8132_stride8_extracts_port2_bcm57762_gpio_and_dart_vm_base() {
    const MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
    const GPIO: u32 = u32::from_be_bytes(*b"GPIO");
    const BASE: u64 = 0x100_0010_0000;
    const SIZE: u64 = 0x3fe0_0000;
    let records = pmgr_records(&[
        // id, flags, parents, PS bank and slot. The five virtual gates each name a physical domain.
        (0x17b, 0x10, 0x94, 0, 0, 0), (0x94, 0, 0, 0, 0, 14), // ANS
        (0x17c, 0x10, 0x87, 0, 0, 0), (0x87, 0, 0, 0, 0, 7),  // APCIE_GP
        (0x17d, 0x10, 0x88, 0, 0, 0), (0x88, 0, 0x87, 0, 0, 8), // APCIE_SYS_GP
        (0x17e, 0x10, 0x95, 0, 0, 0), (0x95, 0, 0, 0, 0, 15), // APCIE_ST
        (0x17f, 0x10, 0x96, 0, 0, 0), (0x96, 0, 0x95, 0, 0, 16), // APCIE_SYS_ST
        (0x97, 0, 0x96, 0x88, 0, 17), // APCIE_PHY_SW
    ]);
    let pmgr = node("pmgr", &[("reg", &words(&[0x1_8070_0000, 0xcc000])),
        ("devices", &records), ("ps-regs", &cells(&[0, 0x200, 0]))], &[]);
    let gpio = node("gpio0", &[("compatible", b"gpio,t8101\0"), ("AAPL,phandle", &cells(&[0xc1])),
        ("reg", &words(&[0x1_9a00_0000, 0x100000]))], &[]);
    let tunables = cells(&[0x100, 4, 0xffff, 0, 0x1234, 0, 0x104, 4, 0xff00_0000, 0, 0xa500_0000, 0]);
    let dart = node("dart-apcie2", &[("compatible", b"dart,t8110\0"), ("reg", &words(&[0x4_9200_0000, 0x20000])),
        ("vm-base", &words(&[BASE])), ("vm-size", &words(&[SIZE])), ("dart-tunables-instance-0", &tunables)], &[]);
    let bridge = node("pci-bridge2", &[("apcie-port", &cells(&[2])), ("function-perst", &cells(&[0xc1, GPIO, 0xa5, 0])),
        ("function-clkreq", &cells(&[0xc1, GPIO, 0xa2, 2])), ("maximum-link-speed", &cells(&[1]))],
        &[node("lan-1gb", &[("local-mac-address", &MAC)], &[])]);
    let mut regs: [[u64; 2]; 31] = core::array::from_fn(|i| [0x4_9100_0000 + 0x10000 * i as u64, 0x4000]);
    regs[0] = [0x1c_b000_0000, 0x1000_0000];
    regs[23] = [0x4_9202_8000, 0x8000];
    regs[25] = [0x4_9702_8000, 0x4000];
    regs[27] = [0x4_9202_4000, 0x4000];
    let apcie = node("apcie", &[("compatible", b"apcie,t8132\0"), ("#ports", &cells(&[3])), ("reg", &words(&regs.concat())),
        ("clock-gates", &cells(&[0x17b, 0x17c, 0x17d, 0x17e, 0x17f, 0x97]))], &[bridge]);
    let tree = tree_with_ranges(0x8132, &[], &[pmgr, gpio, dart, apcie], &[], &[
        0, 0x2_0000_0000, 0x3_a000_0000,
        0x4_9000_0000, 0x4_9000_0000, 0x0800_0000,
        0x1c_b000_0000, 0x1c_b000_0000, 0x1000_0000,
    ]);
    let adt = AdtView::parse(&tree).unwrap();
    let rc = adt.pcie().unwrap().unwrap();
    assert!(rc.is_t8132);
    assert_eq!(rc.ports.iter().flatten().count(), 3);
    let port = rc.ports[2].unwrap();
    let cfg = Region { base: 0x4_9202_8000, size: 0x8000 };
    let phy = Region { base: 0x4_9702_8000, size: 0x4000 };
    let dart = Region { base: 0x4_9200_0000, size: 0x20000 };
    let gpio = Region { base: 0x3_9a00_0000, size: 0x100000 };
    assert_eq!((port.regs, port.phy_glue, port.dart, rc.gpio0), (cfg, Some(phy), Some(dart), Some(gpio)));
    let intr2axi = Region { base: regs[27][0], size: regs[27][1] };
    assert_eq!(port.intr2axi, Some(intr2axi));
    assert_eq!((port.dart_vm_base, port.dart_vm_size), (BASE, SIZE));
    assert_eq!((port.perst_pin, port.clkreq_pin, port.max_link_speed, port.mac_addr), (Some(0xa5), Some(0xa2), 1, Some(MAC)));
    assert_eq!(&port.dart_tunables[..usize::from(port.dart_tunables_len)], &[
        AdtTunable32 { offset: 0x100, mask: 0xffff, value: 0x1234 },
        AdtTunable32 { offset: 0x104, mask: 0xff00_0000, value: 0xa500_0000 },
    ]);
    let chain = [0x270, 0x238, 0x240, 0x278, 0x280, 0x288].map(|off| DISP_PMGR + off);
    assert_eq!(&rc.pmgr_chain[..usize::from(rc.pmgr_chain_len)], &chain);

    let out = override_fdt(&adt);
    let dtb = DtbView::parse(&out).unwrap();
    let pcie = dtb.find_by_compatible("apple,t8132-pcie").unwrap();
    assert!(pcie.is_compatible("apple,pcie-gen4"));
    for (name, r) in [("port2", cfg), ("port2-phy", phy), ("port2-intr2axi", intr2axi), ("dart2", dart), ("gpio0", gpio)] {
        assert_eq!(pcie.reg_by_name(name), Some((r.base, r.size)), "{name}");
    }
    let prop = |name| pcie.prop(name).unwrap().value;
    for (name, value) in [("apple,dart-vm-base", BASE), ("apple,dart-vm-size", SIZE)] {
        assert_eq!(prop(name), [2u32.to_be_bytes().as_slice(), &0u32.to_be_bytes(), &value.to_be_bytes()].concat(), "{name}");
    }
    assert_eq!(prop("apple,dart-tunables"), [2u32, 0x100, 0xffff, 0x1234, 2, 0x104, 0xff00_0000, 0xa500_0000].map(u32::to_be_bytes).concat());
    assert_eq!(prop("apple,port-perst-gpio"), [2u32, 0xa5, 0xa2, (1 << 12) | (1 << 4)].map(u32::to_be_bytes).concat());
    assert_eq!(prop("apple,lane-cfg"), 0u32.to_be_bytes());
    assert_eq!(prop("apple,port-timing"), [2u32, 100, 100].map(u32::to_be_bytes).concat());
    assert!(pcie.prop("apple,clkreq-wait-time").is_none());
    assert!(pcie.prop("apple,apcie-common-tunables").is_none());
    assert_eq!(prop("apple,port-macs"), [&[2, 0][..], &MAC].concat());
    assert_eq!(prop("apple,pmgr-ps-chain"), be64(&chain));
}

#[test]
fn t8132_pcie_firmware_tables_preserve_order_width_and_port() {
    let names = [
        "apcie-common-tunables", "apcie-phy-tunables", "apcie-phy-ip-pll-tunables",
        "apcie-phy-ip-auspma-tunables", "apcie-axi2af-tunables", "apcie-cio3pllcore-tunables",
        "apcie-pcieclkgen-tunables", "apcie-config-tunables", "pcie-rc-tunables",
        "pcie-rc-gen3-shadow-tunables", "pcie-rc-gen4-shadow-tunables",
    ];
    let tables: Vec<_> = (0..names.len() as u32).map(|i| cells(&[
        0x20, 4, 0xff, 0, i, 0,
        0x18, 8, 0xff, 0, 1, 0, // wrong width
        0x04, 4, 0xff, 1, 1, 0, // mask exceeds u32
        0x10, 4, 0xff, 0, 1, 1, // value exceeds u32
        0x03, 4, 0xff, 0, 1, 0, // unaligned
        0x20, 4, 0xff, 0, i + 1, 0,
    ])).collect();
    let props: Vec<_> = names.into_iter().zip(tables.iter().map(Vec::as_slice)).collect();
    let perst = cells(&[1, u32::from_be_bytes(*b"GPIO"), 9, 1]);
    let [refclk, config, clkreq, lanes] = [37u32, 53, 7, 4].map(u32::to_le_bytes);
    let mut bridge = props[7..].to_vec();
    bridge.extend_from_slice(&[
        ("appclk-auto-dis", &[]), ("function-perst", &perst),
        ("t-refclk-to-perst", &refclk), ("perst-to-config", &config),
        ("clkreq-wait-time", &clkreq),
    ]);
    let second = node("pci-bridge2", &bridge, &[]);
    let first = node("pci-bridge0", &[props[7]], &[]);
    let regs = words(&(0..31).flat_map(|i| [0x10000 + i * 0x4000, 0x4000]).collect::<Vec<_>>());
    let mut controller = props[..7].to_vec();
    controller.extend_from_slice(&[("reg", &regs), ("compatible", b"apcie,t8132\0"), ("lane-cfg", &lanes)]);
    let gpio = node("gpio0", &[("compatible", b"gpio,t8101\0"), ("phandle", &1u32.to_le_bytes()),
        ("reg", &words(&[0x8000, 0x1000]))], &[]);
    let bytes = tree(0x8132, &[], &[gpio, node("apcie", &controller, &[second, first])]);
    let adt = AdtView::parse(&bytes).unwrap();
    let rc = adt.pcie().unwrap().unwrap();
    let port = rc.ports[2].unwrap();
    assert!(port.appclk_auto_dis && port.perst_active_high);
    assert_eq!((port.t_refclk_to_perst_us, port.perst_to_config_ms, port.clkreq_wait_ms), (37, 53, 7));
    let out = override_fdt(&adt);
    let pcie = DtbView::parse(&out).unwrap().find_by_compatible("apple,pcie-gen4").unwrap();
    let prop = |k| pcie.prop(k).unwrap().value;
    assert_eq!(prop("apple,lane-cfg"), 4u32.to_be_bytes());
    assert_eq!(prop("apple,port-perst-gpio"), [0u32, u32::MAX, u32::MAX, 0x1000, 2, 9, u32::MAX, 0x31000].map(u32::to_be_bytes).concat());
    assert_eq!(prop("apple,port-timing"), [0u32, 100, 100, 2, 37, 53].map(u32::to_be_bytes).concat());
    assert_eq!(prop("apple,clkreq-wait-time"), [2u32, 7].map(u32::to_be_bytes).concat());
    for (i, name) in names.into_iter().enumerate() {
        let mut expected = Vec::new();
        let ports: &[Option<u32>] = match i { 0..7 => &[None], 7 => &[Some(0), Some(2)], _ => &[Some(2)] };
        for port in ports {
            for value in [i as u32, i as u32 + 1] {
                expected.extend(*port);
                expected.extend([0x20, 0xff, value]);
            }
        }
        let actual = pcie.prop(&format!("apple,{name}")).unwrap().value;
        assert_eq!(actual, expected.into_iter().flat_map(u32::to_be_bytes).collect::<Vec<_>>(), "{name}");
    }
    for (name, index) in [("cio3pll", 5), ("clkgen", 6), ("port2-intr2axi", 27)] {
        assert_eq!(pcie.reg_by_name(name), Some((0x2_0001_0000 + index * 0x4000, 0x4000)), "{name}");
    }
}

#[test]
fn display_nodes_round_trip_through_dtbview() {
    for dual_blocks in [false, true] {
        let bytes = display_fixture(DisplayFaults { dual_blocks, ..Default::default() });
        let adt = AdtView::parse(&bytes).unwrap();
        let out = override_fdt(&adt);
        let dtb = DtbView::parse(&out).unwrap();
        for p in adt.display_graph().pipes.into_iter().flatten() {
            let n = dtb.find_node(|n| n.name == "display-pipe" && n.unit_addr == format!("{:x}", p.asc.base)).unwrap();
            assert_eq!(n.prop("compatible").unwrap().value, b"iop,ascwrap-v6\0makepad,apple-dcp\0");
            let (fw, scan) = (p.fw_dart, p.scan_dart);
            assert_eq!((fw.regs_blk.is_some(), scan.regs_blk.is_some()), (dual_blocks, dual_blocks));
            let regs = [("asc", Some(p.asc)), ("dart-dcp", Some(fw.regs)), ("dart-dcp-blk", fw.regs_blk),
                ("dart-disp", Some(scan.regs)), ("dart-disp-blk", scan.regs_blk)];
            named_regs(&n, &regs.into_iter().filter_map(|(name, r)| Some((name, r?))).collect::<Vec<_>>());
            for (key, values) in [("apple,dart-sid", [23u32, 0]), ("apple,dart-sid-mask", [0x0880_0000, 0x07e7])] {
                assert_eq!(n.prop(key).unwrap().value, values.map(u32::to_be_bytes).concat());
            }
            assert_eq!(n.prop("apple,dart-vm-base").unwrap().value, be64(&[1 << 40; 2]));
            assert_eq!(n.prop("apple,dart-vm-size").unwrap().value, be64(&[1 << 36; 2]));
            assert_eq!(n.prop("apple,ufp").unwrap().as_u32(), p.ufp.map(u32::from));
            let pt: Vec<_> = [fw, scan].into_iter().map(|d| d.pt.unwrap()).flat_map(|pt|
                [pt.region.base, pt.region.base + pt.region.size, pt.l2_tt]).collect();
            assert_eq!(n.prop("apple,pt-region").unwrap().value, be64(&pt));
            assert_eq!(n.prop("apple,pmgr-ps-reg").unwrap().value, be64(&p.domains[..p.domains_len as usize]));
        }
        let phy = dtb.find_by_compatible("makepad,apple-dptx-phy").unwrap();
        assert_eq!((phy.name, phy.unit_addr), ("dptx-phy", "39a740000"));
        assert_eq!(phy.reg(0), Some((0x3_9a74_0000, 0x10000)));
        assert_eq!(phy.reg(1), Some((0x3_9a70_0000, 0x4000)));
        assert_eq!(phy.prop("apple,pmgr-ps-reg").unwrap().value, be64(&[DISP_PMGR + 0x3c8]));
        assert!(phy.prop("apple,ufp").is_none());
        let hpd = dtb.find_by_compatible("makepad,apple-hdmi-hpd").unwrap();
        assert_eq!((hpd.name, hpd.unit_addr, hpd.reg(0)), ("hdmi-hpd", "3908240a4", Some((0x3_9082_40a4, 4))));
        assert!(hpd.reg(1).is_none());
    }
}

#[test]
fn malformed_display_parts_drop_without_failing_fdt() {
    let bytes = display_fixture(DisplayFaults { wrong_parent: true, short_pt: true, bad_hpd: true, extra_gates: true, ..Default::default() });
    let adt = AdtView::parse(&bytes).unwrap();
    let graph = adt.display_graph();
    assert_eq!(graph.pipes.map(|p| p.map(|p| p.id)), [Some(DisplayPipeId::Ext(0)), Some(DisplayPipeId::Ext(1)), None]);
    assert!(graph.pipes[0].unwrap().fw_dart.pt.is_none());
    assert!(graph.pipes[0].unwrap().scan_dart.pt.is_some());
    let ext1 = graph.pipes[1].unwrap();
    assert_eq!((ext1.domains_len as usize, ext1.domains_complete), (hw::PMGR_CHAIN_DEPTH, false));
    assert!(graph.hpd.is_none());
    let out = override_fdt(&adt);
    let dtb = DtbView::parse(&out).unwrap();
    assert!(dtb.find_by_compatible("makepad,apple-hdmi-hpd").is_none());
    let p = dtb.find_node(|n| n.is_compatible("makepad,apple-dcp") && n.reg(0) == Some((ext1.asc.base, ext1.asc.size))).unwrap();
    assert!(p.prop("apple,pmgr-ps-reg").is_none());

    // A single gate can also overflow inside resolve_pmgr_chain, before the merge.
    for depth in [hw::PMGR_CHAIN_DEPTH, hw::PMGR_CHAIN_DEPTH + 1] {
        let mut records = vec![0u8; depth * 48];
        for (i, d) in records.chunks_exact_mut(48).enumerate() {
            d[3] = i as u8 + 1;
            d[4] = i as u8;
            d[10] = i as u8;
        }
        let pmgr = node("pmgr", &[("reg", &words(&[0x1_8070_0000, 0xcc000])),
            ("devices", &records), ("ps-regs", &cells(&[0, 0, 0]))], &[]);
        let phy = node("dptx-phy", &[("reg", &words(&[0x10000, 0x1000, 0x20000, 0x1000])),
            ("power-gates", &cells(&[depth as u32]))], &[]);
        let bytes = tree(0x8132, &[], &[pmgr, phy]);
        let adt = AdtView::parse(&bytes).unwrap();
        let phy = adt.display_graph().dptx.unwrap();
        assert_eq!(phy.domains_len as usize, hw::PMGR_CHAIN_DEPTH);
        assert_eq!(phy.domains_complete, depth == hw::PMGR_CHAIN_DEPTH);
        let out = override_fdt(&adt);
        let node = DtbView::parse(&out).unwrap().find_by_compatible("makepad,apple-dptx-phy").unwrap();
        assert_eq!(node.prop("apple,pmgr-ps-reg").is_some(), phy.domains_complete);
    }
}

#[test]
fn pt_region_inside_os_ram_is_refused() {
    let bytes = display_fixture(DisplayFaults { pt_in_os: true, ..Default::default() });
    let adt = AdtView::parse(&bytes).unwrap();
    let dcp = adt.display_graph().pipes[0].unwrap();
    assert!(dcp.fw_dart.pt.is_none());
    let out = override_fdt(&adt);
    let dtb = DtbView::parse(&out).unwrap();
    let prop = dtb.find_by_compatible("makepad,apple-dcp").unwrap().prop("apple,pt-region").unwrap();
    let start = FW_PT[0] + 0x30000;
    assert_eq!(prop.value, be64(&[0, 0, 0, start, start + 0x20000, start]));
}

#[test]
fn pmgr_chain_all_errors_on_overflow_instead_of_truncating() {
    let count = hw::MAX_PCIE_PMGR_CHAIN + 1;
    let mut records = vec![0u8; count * 48];
    let mut gates = Vec::new();
    for (i, d) in records.chunks_exact_mut(48).enumerate() {
        let id = (i + 1) as u8;
        d[3] = id;
        d[10] = id;
        gates.push(u32::from(id));
    }
    let pmgr = node("pmgr", &[("reg", &words(&[0x1_8070_0000, 0xcc000])),
        ("devices", &records), ("ps-regs", &cells(&[0, 0, 0]))], &[]);
    let bytes = tree(0x8132, &[], &[pmgr]);
    let adt = AdtView::parse(&bytes).unwrap();
    let mut out = [0u64; hw::MAX_PCIE_PMGR_CHAIN];
    assert_eq!(adt.resolve_pmgr_chain_all(&cells(&gates), &mut out), Err(AdtError::OutputFull));
    assert_eq!(adt.resolve_pmgr_chain_all(&cells(&gates[..hw::MAX_PCIE_PMGR_CHAIN]), &mut out), Ok(hw::MAX_PCIE_PMGR_CHAIN));
}

#[test]
fn t8132_fdt_emits_pmgr_cpu_dvfs_windows_and_ignores_acc_impl_trap() {
    // Bus-relative /arm-io offsets (parent base 0x2_0000_0000): pmgr reg0, acc-impl traps,
    // and the true ECPU0 (0x10e2_0000) / PCPU0 (0x11e2_0000) DVFS blocks.
    let pmgr = node("pmgr", &[("reg", &words(&[
        0x1_8070_0000, 0x000c_c000,
        0x0_10f0_0000, 0x0000_4000,
        0x0_11f0_0000, 0x0000_4000,
        0x0_10e2_0000, 0x0000_1268,
        0x0_11e2_0000, 0x0000_12e8,
    ]))], &[]);
    let bytes = tree(0x8132, &[], &[pmgr]);
    let adt = AdtView::parse(&bytes).unwrap();
    let out = override_fdt(&adt);
    let dtb = DtbView::parse(&out).unwrap();
    let dvfs = dtb.find_by_compatible("makepad,apple-t8132-cpu-dvfs").unwrap();
    named_regs(&dvfs, &[
        ("ecpu0", Region { base: 0x2_10e2_0000, size: 0x1268 }),
        ("pcpu0", Region { base: 0x2_11e2_0000, size: 0x12e8 }),
    ]);

    // Traps alone must never emit cpu-dvfs.
    let trap_only = node("pmgr", &[("reg", &words(&[
        0x1_8070_0000, 0x000c_c000,
        0x0_10f0_0000, 0x0000_4000,
        0x0_11f0_0000, 0x0000_4000,
    ]))], &[]);
    let trap_bytes = tree(0x8132, &[], &[trap_only]);
    let trap_out = override_fdt(&AdtView::parse(&trap_bytes).unwrap());
    assert!(DtbView::parse(&trap_out).unwrap().find_by_compatible("makepad,apple-t8132-cpu-dvfs").is_none());
}

#[test]
fn t8132_pcie_extracts_amfm_reg_on_bt_mac_board_and_port0_bt_flag() {
    const BT_MAC: [u8; 6] = [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];
    const GPIO: u32 = u32::from_be_bytes(*b"GPIO");
    const PKW4: u32 = u32::from_be_bytes(*b"pKW4");
    const GP13: u32 = u32::from_be_bytes(*b"gP13");
    let gpio = node("gpio0", &[("compatible", b"gpio,t8101\0"), ("AAPL,phandle", &cells(&[0xc1])),
        ("reg", &words(&[0x1_9a00_0000, 0x100000]))], &[]);
    let dart0 = node("dart-apcie0", &[("compatible", b"dart,t8110\0"), ("reg", &words(&[0x4_9000_0000, 0x20000])),
        ("vm-base", &words(&[0x100_0010_0000])), ("vm-size", &words(&[0x3fe0_0000]))], &[]);
    let bridge0 = node("pci-bridge0", &[
        ("apcie-port", &cells(&[0])), ("manual-enable", &[]), ("maximum-link-speed", &cells(&[2])),
        ("function-perst", &cells(&[0xc1, GPIO, 0xa3, 0])),
        ("function-clkreq", &cells(&[0xc1, GPIO, 0xa0, 2])),
    ], &[
        node("wlan", &[("compatible", b"wlan-pcie,bcm4387\0")], &[]),
        node("bluetooth-pcie", &[("compatible", b"wlan-pcie,bcm4387\0")], &[]),
    ]);
    let regs = words(&(0..31).flat_map(|i| [0x4_9000_0000 + 0x10000 * i as u64, 0x4000]).collect::<Vec<_>>());
    let apcie = node("apcie", &[("compatible", b"apcie,t8132\0"), ("#ports", &cells(&[3])), ("reg", &regs)], &[bridge0]);
    let wlan = node("wlan", &[("module-instance", b"Sakhalin\0")], &[]);
    let bt = node("bluetooth", &[("compatible", b"bluetooth,n88\0"), ("local-mac-address", &BT_MAC), ("bootstrap-delay", &cells(&[125]))], &[]);
    let amfm = node("amfm", &[("function-reg_on", &cells(&[0xf1, PKW4, GP13, 0x0080_0000]))], &[]);
    let chosen = node("chosen", &[
        ("chip-id", &0x8132u32.to_le_bytes()), ("board-id", &0x2au32.to_le_bytes()),
        ("dram-base", &FULL.base.to_le_bytes()), ("dram-size", &FULL.size.to_le_bytes()),
    ], &[]);
    let io = node("arm-io", &[("ranges", &words(&[
        0, 0x2_0000_0000, 0x3_a000_0000,
        0x4_9000_0000, 0x4_9000_0000, 0x0800_0000,
    ]))], &[gpio, dart0, apcie, wlan, bt]);
    let bytes = node("device-tree", &[], &[chosen, amfm, io, node("cpus", &[], &[])]);
    let adt = AdtView::parse(&bytes).unwrap();
    let rc = adt.pcie().unwrap().unwrap();
    let port0 = rc.ports[0].unwrap();
    assert!(port0.has_bridge && port0.manual_enable && port0.has_bt_pcie);
    assert_eq!(rc.bt_mac, Some(BT_MAC));
    assert_eq!(rc.bt_board(), Some("sakhalin"));
    assert_eq!(rc.bt_reg_on, Some(AdtSmcGpio { key: *b"gP13", base: [0, 0, 0x80, 0], delay_ms: 125 }));
    assert_eq!(rc.bt_reg_on.unwrap().value(1), [1, 0, 0x80, 0]);
    assert_eq!(rc.bt_reg_on.unwrap().value(0), [0, 0, 0x80, 0]);

    let out = override_fdt(&adt);
    let pcie = DtbView::parse(&out).unwrap().find_by_compatible("apple,t8132-pcie").unwrap();
    assert_eq!(pcie.prop("apple,bt-mac").unwrap().value, &BT_MAC);
    assert_eq!(pcie.prop("apple,bt-board").unwrap().as_str(), Some("sakhalin"));
    assert_eq!(pcie.prop("apple,bt-reg-on").unwrap().value, [*b"gP13", [0, 0, 0x80, 0], 125u32.to_be_bytes()].concat());
    let flags = u32::from_be_bytes(pcie.prop("apple,port-perst-gpio").unwrap().value[12..16].try_into().unwrap());
    assert_eq!(flags, 1 | (2 << 4) | (1 << 12) | (1 << 18));
}

#[test]
fn t8132_ans3_extracts_secure_queue_bar_sart_canary_and_exclusive_bounds() {
    let sart_regs = words(&[0x2_85c5_0000, 0xc000, 0x2_85d4_4000, 0x4000]);
    let sart = node(
        "sart-ans",
        &[
            ("compatible", b"sart,t8132\0"),
            ("sart-version", &3u32.to_le_bytes()),
            ("exclusive-bounds", &[]),
            ("reg", &sart_regs),
        ],
        &[],
    );
    let mut ans_reg_words = [0u64; 20];
    ans_reg_words[0] = 0x2_8160_0000;
    ans_reg_words[1] = 0x88000;
    ans_reg_words[6] = 0x2_85cc_0000;
    ans_reg_words[7] = 0x60000;
    ans_reg_words[18] = 0x2_c5cc_0000;
    ans_reg_words[19] = 0x10000;
    let ans = node(
        "ans",
        &[
            ("compatible", b"iop,ascwrap-v6\0ans,t8132\0"),
            ("clock-gates", &[]),
            ("power-gates", &[]),
            ("nvme-secure-bar", &[]),
            ("nvme-tl-wa", &[]),
            ("reg", &words(&ans_reg_words)),
        ],
        &[],
    );
    let defaults = node("defaults", &[("nvme-iboot-sptm-security", &1u32.to_le_bytes())], &[]);
    let chosen = node(
        "chosen",
        &[
            ("chip-id", &0x8132u32.to_le_bytes()),
            ("board-id", &0x2au32.to_le_bytes()),
            ("dram-base", &FULL.base.to_le_bytes()),
            ("dram-size", &FULL.size.to_le_bytes()),
        ],
        &[],
    );
    let io = node(
        "arm-io",
        &[("ranges", &words(&[0, 0x2_0000_0000, 0x3_a000_0000]))],
        &[sart, ans],
    );
    let bytes = node("device-tree", &[], &[chosen, defaults, io, node("cpus", &[], &[])]);
    let adt = AdtView::parse(&bytes).unwrap();
    let info = adt.ans_nvme().unwrap().unwrap();
    assert!(info.is_ans3);
    assert!(info.asc_v6);
    assert!(info.sart_v3);
    assert!(info.sart_exclusive_bounds);
    assert!(info.nvme_tl_wa);
    assert_eq!(info.asc, Region { base: 0x4_8160_0000, size: 0x88000 });
    assert_eq!(info.nvme, Region { base: 0x4_85cc_0000, size: 0x60000 });
    assert_eq!(info.queue_bar, Some(Region { base: 0x4_c5cc_0000, size: 0x10000 }));
    assert_eq!(info.sart, Some(Region { base: 0x4_85c5_0000, size: 0xc000 }));
    assert_eq!(info.sart_canary, Some(Region { base: 0x4_85d4_4000, size: 0x4000 }));

    let out = override_fdt(&adt);
    let dtb = DtbView::parse(&out).unwrap();
    let nvme = dtb.find_by_compatible("apple,nvme-ans3").unwrap();
    named_regs(
        &nvme,
        &[
            ("nvme", info.nvme),
            ("asc", info.asc),
            ("sart", info.sart.unwrap()),
            ("queue", info.queue_bar.unwrap()),
            ("sart-canary", info.sart_canary.unwrap()),
        ],
    );
    assert!(nvme.prop("apple,sart-exclusive-bounds").is_some());
    assert!(nvme.prop("apple,asc-v6").is_some());
    assert!(nvme.prop("apple,nvme-tl-wa").is_some());
}

#[test]
fn chosen_random_seed_extracts_and_validates_health() {
    use super::chosen_random_seed_healthy;
    let healthy: [u8; 64] = core::array::from_fn(|i| (i as u8).wrapping_mul(37).wrapping_add(11));
    let chosen = node("chosen", &[("random-seed", &healthy)], &[]);
    let bytes = node("device-tree", &[("compatible", b"apple,j620\0")], &[chosen]);
    let adt = AdtView::parse(&bytes).unwrap();
    let seed = adt.chosen_random_seed().unwrap();
    assert_eq!(seed, &healthy);
    assert!(chosen_random_seed_healthy(seed));

    assert!(!chosen_random_seed_healthy(&healthy[..31]));
    assert!(!chosen_random_seed_healthy(&[0u8; 64]));
    assert!(!chosen_random_seed_healthy(&[0xffu8; 64]));
    assert!(!chosen_random_seed_healthy(&[0x5au8; 32]));
    let mut repeated = [0u8; 64];
    repeated[..32].copy_from_slice(&healthy[..32]);
    repeated[32..64].copy_from_slice(&healthy[..32]);
    assert!(!chosen_random_seed_healthy(&repeated));
}
