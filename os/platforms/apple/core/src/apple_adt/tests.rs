//! ADT parsing, the boot summary, FDT synthesis and chainload placement on synthetic M4 / M5 ADTs.

#![forbid(unsafe_code)]

use super::*;
use crate::apple_silicon::{AppleGen, ApplePlatformInfo, AppleTier, SimpleFramebuffer};
use makepad_os_core::dtb::DtbView;
use alloc::{format, vec, vec::Vec};

const IO: u64 = 0x3_8000_0000;
const RAM: u64 = 0x8_0000_0000;
fn words(v: &[u64]) -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() }
fn u(v: u32) -> Vec<u8> { v.to_le_bytes().to_vec() }
fn node(name: &str, props: &[(&str, Vec<u8>)], children: &[Vec<u8>]) -> Vec<u8> {
    let mut b = u(props.len() as u32 + 1);
    b.extend(u(children.len() as u32));
    let mut property = |key: &str, value: &[u8]| {
        let mut field = [0; 32];
        field[..key.len()].copy_from_slice(key.as_bytes());
        b.extend(field);
        // Exercise the length flag on both a variable length property and a cell array.
        let flag = if matches!(key, "compatible" | "ranges") { 1 << 31 } else { 0 };
        b.extend(u(value.len() as u32 | flag));
        b.extend(value);
        b.resize(b.len().next_multiple_of(4), 0);
    };
    property("name", &[name.as_bytes(), b"\0"].concat());
    for (key, value) in props {
        property(key, value);
    }
    for child in children {
        b.extend(child);
    }
    b
}
fn fixture(chip: u32, chosen_chip: bool, carveouts: &[Region]) -> Vec<u8> { fixture_with_map(chip, chosen_chip, carveouts, &[]) }
/// [`fixture`] with extra `/chosen/memory-map` properties.
fn fixture_with_map(chip: u32, chosen_chip: bool, carveouts: &[Region], extra: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let ultra = chip == 0x6050;
    let board = if ultra { "J775d" } else { "J773g" };
    let die_count = if ultra { 2 } else { 1 };
    let map_keys: Vec<_> = (0..carveouts.len()).map(|i| format!("Carveout-{i}")).collect();
    let mut map_props: Vec<_> = map_keys.iter().zip(carveouts).map(|(k, r)| (k.as_str(), words(&[r.base, r.size]))).collect();
    map_props.push(("MTE", words(&[RAM + 0x10000, 0x4000])));
    map_props.extend(extra.iter().cloned());
    let mut chosen = vec![("board-id", u(0x24))];
    if chosen_chip { chosen.push(("chip-id", u(chip))); }
    let cpus: Vec<_> = (0..if ultra { 36 } else { 10 })
        .map(|i| {
            let class = if ultra {
                if i < 12 {
                    "P"
                } else {
                    "M"
                }
            } else if i < 4 {
                "P"
            } else {
                "E"
            };
            node(
                &format!("cpu{i}"),
                &[("reg", u(i << 8)), ("cluster-type", format!("{class}\0").into_bytes()), ("compatible", b"apple,arm-cpu\0".to_vec())],
                &[],
            )
        })
        .collect();
    let dev = |name, offset| node(name, &[("reg", words(&[offset, 0x4000]))], &[]);
    let io = node(
        "arm-io",
        &[("compatible", format!("arm-io,t{chip:x}\0").into_bytes()), ("ranges", words(&[0, IO, 0x1_0000_0000]))],
        &[
            node(
                "aic",
                &[
                    ("die-count", u(die_count)),
                    ("compatible", format!("apple,t{chip:x}-aic3\0").into_bytes()),
                    ("reg", words(&[0x1000000, 0x4000, 0x1040000, 0x4000])),
                ],
                &[],
            ),
            dev("wdt", 0x82b0000),
            dev("wdt-sec", 0x82c0000),
            dev("uart0", 0x2d200000),
            dev("dockchannel-uart", 0x2d300000),
            dev("pmgr", 0x400000),
            node("usb-drd0", &[("reg", words(&[0x82280000, 0x10000])), ("iommus", [u(77), u(5)].concat()), ("pmgr-dev-id", u(42))], &[]),
            dev("usb-drd1", 0x8a280000),
            dev("atc-phy0", 0x82a90000),
            node("dart-usb0", &[("reg", words(&[0x82f00000, 0x4000])), ("AAPL,phandle", u(77))], &[]),
            dev("dart-usb1", 0x8af00000),
            node("smc", &[("reg", words(&[0x9e400000, 0xc000, 0x9fe00000, 0x100000]))], &[]),
        ],
    );
    node(
        "device-tree",
        &[("compatible", format!("{board}AP\0Mac16,10\0apple,arm-platform\0").into_bytes())],
        &[
            node("chosen", &chosen, &[node("memory-map", &map_props, &[])]),
            node("aliases", &[("usb-drd", b"/arm-io/usb-drd0\0".to_vec())], &[]),
            node("cpus", &[("#address-cells", u(1)), ("#size-cells", u(0))], &cpus),
            io,
            node("vram", &[("reg", words(&[RAM + 0x40000, 0x10000]))], &[]),
        ],
    )
}
#[test]
fn parses_m4_t8132_adt_and_masks_bit31_prop_flags() {
    let bytes = fixture(0x8132, true, &[]);
    let tree = AdtView::parse(&bytes).unwrap();
    assert_eq!(tree.find_path("/").unwrap().compats().next(), Some("J773gAP"));
    assert!(tree.find_path("/arm-io/absent").is_none());
    let hw = tree.summarize().unwrap();
    assert_eq!((hw.chip_id, hw.board_id, hw.die_count), (0x8132, 0x24, 1));
    let aic = hw.aic.unwrap();
    assert_eq!((aic.registers.base, aic.event.unwrap().base), (0x381000000, 0x381040000));
    assert_eq!((hw.wdt.map(|r| r.unwrap().base), hw.s5l_uart.unwrap().base), ([0x3882b0000, 0x3882c0000], 0x3ad200000));
    assert_eq!((hw.dockchannel_uart.unwrap().base, hw.pmgr[0].unwrap().base), (0x3ad300000, 0x380400000));
    let port = hw.usb_dfu.unwrap();
    assert_eq!((port.dwc3.base, port.dart.unwrap().base, port.dart_sid), (0x402280000, 0x402f00000, 5));
    assert_eq!((port.atc_phy.unwrap().base, port.pmgr_dev_id, port.is_dfu), (0x402a90000, Some(42), true));
    assert_eq!(hw.smc[..3], [Some(Region { base: 0x41e400000, size: 0xc000 }), Some(Region { base: 0x41fe00000, size: 0x100000 }), None]);
}

#[test]
fn synthesizes_fdt_v17_accepted_by_apple_platform_info_m4_and_m5_ultra() {
    for (chip, board, dies, cores, tier) in
        [(0x8132, "apple,j773g", 1, (4, 6, 0), AppleTier::Base), (0x6050, "apple,j775d", 2, (12, 0, 24), AppleTier::Ultra)]
    {
        let bytes = fixture(chip, dies == 1, &[]);
        let tree = AdtView::parse(&bytes).unwrap();
        let hw = tree.summarize().unwrap();
        let f = AdtBootFb {
            phys_base: if dies == 1 { RAM + 0x40000 } else { 0 },
            width: 128,
            height: 128,
            stride: 512,
            format: FbFormat::X2R10G10B10,
        };
        let mut out = [0xa5; 8192];
        let stage1 = Region { base: RAM, size: 0x4000 };
        let len = synthesize_apple_fdt(&tree, Some(f), RAM, 1 << 30, &[stage1], &mut out).unwrap();
        assert_eq!(out[20..24], 17u32.to_be_bytes());
        let dtb = DtbView::parse(&out[..len]).unwrap();
        assert_eq!(len, dtb.total_size());
        assert!(dtb.all_compatibles().any(|id| id == board));
        let info = ApplePlatformInfo::from_dtb(&dtb).unwrap();
        let soc = info.soc.unwrap();
        assert_eq!((soc.gen, soc.tier), (if dies == 1 { AppleGen::M4 } else { AppleGen::M5 }, tier));
        assert_eq!((info.p_cores, info.e_cores, info.m_cores), cores);
        assert_eq!(info.other_cores, 0);
        let mut ids = Vec::new();
        info.visit_cpus(|id, _| ids.push(id));
        assert_eq!(ids, (0..(cores.0 + cores.1 + cores.2) as u64).map(|i| i << 8).collect::<Vec<_>>());
        assert_eq!(info.aic, hw.aic);
        assert_eq!(info.aic.unwrap().die_count, dies);
        assert_eq!(info.uart, hw.s5l_uart);
        // The kernel finds its watchdog, USB-C port (with its DART stream) and SMC by compatible.
        let regs = |compat| {
            let n = dtb.find_by_compatible(compat).unwrap();
            (0..).map_while(|i| n.reg(i)).map(|(base, size)| Region { base, size }).collect::<Vec<_>>()
        };
        let port = hw.usb_dfu.unwrap();
        assert_eq!(regs("apple,wdt"), [hw.wdt[0].unwrap()]);
        assert_eq!(regs("makepad,apple-usb-drd"), [port.dwc3, port.dart.unwrap()]);
        let usb = dtb.find_by_compatible("makepad,apple-usb-drd").unwrap();
        assert_eq!(usb.prop("apple,dart-sid").and_then(|p| p.as_u32()), Some(5));
        assert_eq!(usb.reg_by_name("dart"), port.dart.map(|r| (r.base, r.size)));
        assert_eq!(regs("apple,smc"), hw.smc.iter().flatten().copied().collect::<Vec<_>>());
        assert_eq!(info.memory.as_slice(), [Region { base: RAM, size: 1 << 30 }]);
        assert_eq!(
            info.reserved_memory.as_slice(),
            [stage1, Region { base: RAM + 0x10000, size: 0x4000 }, Region { base: RAM + 0x40000, size: 0x10000 }]
        );
        assert_eq!(info.reserved_memory.dropped, 0);
        assert_eq!(
            info.simplefb,
            (dies == 1).then_some(SimpleFramebuffer {
                phys_base: f.phys_base,
                size: 0x10000,
                width: 128,
                height: 128,
                stride: 512,
                format: FbFormat::X2R10G10B10
            })
        );
        assert_eq!(synthesize_apple_fdt(&tree, Some(f), RAM, 1 << 30, &[stage1], &mut out[..len - 1]), Err(AdtError::OutputFull));
    }
}

#[test]
fn coalesces_40_memory_map_carveouts_without_dropping_any_byte() {
    let mut cuts: Vec<_> = (0..35).rev().map(|i| Region { base: RAM + 0x100000 + i * 0x2000, size: 0x1000 }).collect();
    // Adjacencies and overlaps only arrive after the 32nd disjoint span.
    cuts.extend((0..5).map(|i| Region { base: RAM + 0x101000 + i * 0x2000, size: 0x1800 }));
    let bytes = fixture(0x8132, true, &cuts);
    let adt = AdtView::parse(&bytes).unwrap();
    let hw = adt.summarize().unwrap();
    assert_eq!(hw.reserved.len(), 32);
    assert_eq!(hw.reserved.dropped, 0);
    let mut out = [0; 8192];
    let n = synthesize_apple_fdt(&adt, None, RAM, 1 << 30, &[], &mut out).unwrap();
    assert_eq!(DtbView::parse(&out[..n]).unwrap().reserved_regions(), hw.reserved);
    assert_eq!(hw.reserved.total_bytes(), 0x14000 + 40 * 0x1000);
    for r in cuts {
        assert!(hw.reserved.as_slice().iter().any(|s| s.base <= r.base && s.base + s.size >= r.base + r.size));
    }
    let isolated: Vec<_> = (0..40).map(|i| Region { base: 0x2000 * i, size: 1 }).collect();
    let list = adt.reservations(&isolated, None).unwrap();
    assert_eq!((list.len(), list.dropped), (32, 0));
    for r in isolated {
        assert!(list.as_slice().iter().any(|s| s.base <= r.base && s.base + s.size > r.base));
    }
}

const M4_DRAM: Region = Region { base: 0x100_0000_0000, size: 0x4_0000_0000 };

fn m4_chosen(maps: &[Vec<u8>]) -> Vec<u8> {
    node("chosen", &[("chip-id", u(0x8132)), ("dram-base", words(&[M4_DRAM.base])),
        ("dram-size", words(&[M4_DRAM.size]))], maps)
}

#[test]
fn carveout_memory_map_reserves_dram_carveouts_and_excludes_os_dram_and_mmio() {
    let map = node("carveout-memory-map", &[
        ("region-id-24", words(&[0x100_0135_4000, 0x3_df63_8000])),
        ("region-id-32", words(&[0x3_8050_0000, 0xc0000])),
        ("region-id-45", words(&[0x100_0400_0000, 0x2000_0000])),
        ("region-id-46", words(&[0x100_2400_0000, 0x1e00_0000])),
        ("region-name-id-45", vec![0]),
    ], &[]);
    let bytes = node("device-tree", &[], &[m4_chosen(&[map])]);
    let adt = AdtView::parse(&bytes).unwrap();
    assert_eq!(adt.dram_region(), Some(M4_DRAM));
    let hw = adt.summarize().unwrap();
    let firmware_end = 0x100_4200_0000;
    assert_eq!(hw.reserved.as_slice(), [Region { base: 0x100_0400_0000, size: 0x3e00_0000 }]);
    let top = 0x100_0420_0000;
    let arena = Region { base: top, size: 0x103_e098_c000 - top };
    let empty = Region::default();
    let place = choose_chainload_placement(arena, 0x200000, 0x4000, empty, empty, None, hw.reserved.as_slice()).unwrap();
    assert!(place.kernel_pa >= firmware_end && place.fdt_pa >= firmware_end);
}

#[test]
fn exclave_memory_map_ignores_all_ones_sentinels_and_reserves_valid_dram_ranges() {
    let valid = Region { base: 0x100_8000_0000, size: 0x20_0000 };
    let map = node("exclave-memory-map", &[], &[
        node("ExclaveOSIntegrityCatalog", &[("range", words(&[u64::MAX, u64::MAX]))], &[]),
        node("ExclaveValid", &[("range", words(&[valid.base, valid.size]))], &[]),
    ]);
    let bytes = node("device-tree", &[], &[m4_chosen(&[map])]);
    let adt = AdtView::parse(&bytes).unwrap();
    assert_eq!(adt.summarize().unwrap().reserved.as_slice(), [valid]);
    let mut out = [0; 2048];
    let n = synthesize_apple_fdt(&adt, None, M4_DRAM.base, M4_DRAM.size, &[], &mut out).unwrap();
    let reserved = DtbView::parse(&out[..n]).unwrap().reserved_regions();
    assert_eq!(reserved.as_slice(), [valid]);
    assert_eq!(reserved.dropped, 0);
}

#[test]
fn socd_trace_ram_in_sram_is_skipped_and_in_dram_is_reserved() {
    for r in [Region { base: 0x3_8de6_6014, size: 0x318 }, Region { base: 0x100_9000_0000, size: 0x4000 }] {
        let trace = node("socd-trace-ram", &[("reg", words(&[r.base, r.size]))], &[]);
        let bytes = node("device-tree", &[], &[m4_chosen(&[]), trace]);
        let reserved = AdtView::parse(&bytes).unwrap().summarize().unwrap().reserved;
        if r.base < M4_DRAM.base {
            assert!(reserved.is_empty(), "on-chip SRAM consumed a DRAM reservation slot");
        } else {
            assert_eq!(reserved.as_slice(), [r], "DRAM-resident trace must survive chainload");
        }
    }
}

#[test]
fn rejects_truncated_cyclic_or_overdeep_adt() {
    let bytes = node("root", &[], &[node("child", &[], &[])]);
    for i in 0..bytes.len() {
        assert!(AdtView::parse(&bytes[..i]).is_err(), "prefix {i}");
    }
    let mut tail = bytes.clone();
    tail.extend([0, 0, 1, 0]);
    assert_eq!(AdtView::parse(&tail).unwrap_err(), AdtError::TrailingData, "non-zero bytes after the root");
    let mut length = bytes.clone();
    length[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(AdtView::parse(&length).unwrap_err(), AdtError::Truncated);
    // ADTs contain counts, never back-pointers. A cycle-shaped child count must exhaust input.
    let mut endless = bytes;
    endless[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(AdtView::parse(&endless).is_err());
    let mut deep = node("leaf", &[], &[]);
    for _ in 1..ADT_MAX_DEPTH {
        deep = node("bus", &[], &[deep]);
    }
    assert!(AdtView::parse(&deep).is_ok());
    assert_eq!(AdtView::parse(&node("extra", &[], &[deep])).unwrap_err(), AdtError::Depth);
    // A 1-cell bus maps a complete register interval into a 2-cell parent address.
    let bus = |len| {
        node(
            "root",
            &[],
            &[node(
                "bus",
                &[("#address-cells", u(1)), ("#size-cells", u(1)), ("ranges", [u(0x1000), words(&[IO]), u(len)].concat())],
                &[node("dev", &[("reg", [u(0x1080), u(0x40)].concat())], &[])],
            )],
        )
    };
    for (limit, expected) in [(0xc0, Ok(Region { base: IO + 0x80, size: 0x40 })), (0xbf, Err(AdtError::InvalidRange))] {
        let b = bus(limit);
        let mut observed = None;
        AdtView::parse(&b).unwrap().walk(|n, p| {
            if n.name == "dev" { observed = Some(reg(n, p, 0)); }
            false
        });
        assert_eq!(observed, Some(expected));
    }
    // A physical span past the end of the address space (a base at or above 2^63 is a kernel
    // virtual address, skipped as no reservation).
    let bad = fixture(0x8132, true, &[Region { base: RAM, size: u64::MAX }]);
    assert_eq!(AdtView::parse(&bad).unwrap().summarize(), Err(AdtError::InvalidRange));
}

#[test]
fn chainload_allocator_avoids_stage1_adt_fb_and_reserved_carveouts() {
    let dram = Region { base: RAM, size: 0xc00000 };
    let span = |off, size| Region { base: RAM + off, size };
    let live = [span(0, 0x180000), span(0x210000, 0x10000), span(0x800000, 0x400000), span(0x300000, 0x100000)];
    let place = choose_chainload_placement(dram, 0x280000, 0x18000, live[0], live[1], Some(live[2]), &live[3..]).unwrap();
    assert_eq!((place.kernel_pa, place.fdt_pa), (RAM + 0x400000, RAM + 0x680000));
    for (base, size) in [(place.kernel_pa, 0x280000), (place.fdt_pa, 0x18000)] {
        assert!(live.iter().all(|r| base + size <= r.base || base >= r.base + r.size));
    }
    let empty = Region::default();
    let place = choose_chainload_placement(span(0x1fc000, 0x204000), 0x200000, 0x4000, empty, empty, None, &[]).unwrap();
    assert_eq!((place.fdt_pa, place.kernel_pa), (RAM + 0x1fc000, RAM + 0x200000));
    assert_eq!(choose_chainload_placement(dram, 0x600000, 0x4000, live[0], live[1], Some(live[2]), &live[3..]), Err(AdtError::NoPlacement));
    assert_eq!(choose_chainload_placement(dram, 1, 1, empty, empty, None, &[Region { base: u64::MAX, size: 1 }]), Err(AdtError::InvalidRange));
}

/// An M4 (`t8132`, 10 CPUs) or two-die `t6051` (36 CPUs) ADT with everything slice 3 brings
/// up: five `usb-drd` ports (port 1 the DFU one), `apcie` with three ports, `ranges`, MSIs,
/// `dart-apcie0`/`2` and an Ethernet MAC behind `pci-bridge2`, `ans` + `sart-ans`, PMGR device
/// records with a `ps-regs` bank, and a `cpu-impl-reg` per CPU.
fn s3_fixture(chip: u32) -> Vec<u8> {
    let cpus: Vec<_> = (0..if chip == 0x6051 { 36u64 } else { 10 })
        .map(|i| node(&format!("cpu{i}"), &[("reg", u(((i / 8) << 8 | i % 8) as u32)), ("cpu-impl-reg", words(&[0x2_1000_0000 + i * 0x10_0000, 0x4_0000]))], &[]))
        .collect();
    // PMGR device records (short layout: the id in byte 3): offset index in byte 10, bank in 11.
    let mut devices = vec![0u8; 4 * 48];
    for (k, (id, off)) in [(42u8, 4u8), (43, 5), (44, 6), (45, 7)].into_iter().enumerate() {
        devices[48 * k + 3] = id;
        devices[48 * k + 10] = off;
    }
    let ps_regs = [u(0), u(0x1_0000), u(0x1000)].concat();
    let mut io = vec![
        node("pmgr", &[("reg", words(&[0x40_0000, 0x8_0000])), ("devices", devices), ("ps-regs", ps_regs)], &[]),
        node("sart-ans", &[("reg", words(&[0x7bc5_0000, 0x1_0000])), ("compatible", b"sart,t6000\0".to_vec())], &[]),
        node("ans", &[("reg", words(&[0x7740_0000, 0xc000, 0x7741_0000, 0x4000, 0x7742_0000, 0x4000, 0x7bcc_0000, 0x4_0000])), ("pmgr-dev-id", u(43))], &[]),
        node("dart-apcie0", &[("reg", words(&[0x8100_0000, 0x4000]))], &[]),
        node("dart-apcie2", &[("reg", words(&[0x8300_0000, 0x4000]))], &[]),
    ];
    let mac = vec![0x02, 0x4d, 0x4b, 0x50, 0x41, 0x44];
    let ethernet = node("ethernet", &[("local-mac-address", mac)], &[]);
    let bridges = (0..3).map(|i| node(&format!("pci-bridge{i}"), &[], &if i == 2 { vec![ethernet.clone()] } else { vec![] })).collect::<Vec<_>>();
    let apcie_regs: Vec<u64> = (0..9u64).flat_map(|i| [if i == 0 { 0x9000_0000 } else { 0x8a00_0000 + i * 0x10_0000 }, if i == 0 { 0x1000_0000 } else { 0x4000 }]).collect();
    let ranges = [u(0x0200_0000), words(&[0xC000_0000, 0x5000_0000, 0x1000_0000]), u(0x4300_0000), words(&[0x4_0000_0000, 0x6000_0000, 0x2000_0000])].concat();
    io.push(node(
        "apcie",
        &[("reg", words(&apcie_regs)), ("#address-cells", u(3)), ("#size-cells", u(2)), ("ranges", ranges), ("#ports", u(3)), ("msi-vector-offset", u(0x2a0)), ("#msi-vectors", u(32)), ("pmgr-dev-id", u(45))],
        &bridges,
    ));
    for i in 0..5u64 {
        let mut props = vec![("reg", words(&[0x8228_0000 + i * 0x100_0000, 0x10000])), ("iommus", [u(70 + i as u32), u(1)].concat())];
        if i == 2 {
            props.push(("pmgr-dev-id", u(44)));
        }
        io.push(node(&format!("usb-drd{i}"), &props, &[]));
        io.push(node(&format!("dart-usb{i}"), &[("reg", words(&[0x82f0_0000 + i * 0x100_0000, 0x4000])), ("AAPL,phandle", u(70 + i as u32))], &[]));
    }
    node(
        "device-tree",
        &[("compatible", b"J773gAP\0apple,arm-platform\0".to_vec())],
        &[
            node("chosen", &[("chip-id", u(chip))], &[]),
            node("aliases", &[("usb-drd", b"/arm-io/usb-drd1\0".to_vec())], &[]),
            node("cpus", &[("#address-cells", u(1)), ("#size-cells", u(0))], &cpus),
            node("arm-io", &[("compatible", format!("arm-io,t{chip:x}\0").into_bytes()), ("ranges", words(&[0, IO, 0x1_0000_0000]))], &io),
        ],
    )
}

#[test]
fn synthesizes_multi_usb_pcie_ans_sart_and_cpu_wake() {
    for (chip, cpus) in [(0x8132u32, 10usize), (0x6051, 36)] {
        let bytes = s3_fixture(chip);
        let adt = AdtView::parse(&bytes).unwrap();
        let hw = adt.summarize().unwrap();
        let dfu = hw.usb_dfu.unwrap();
        assert_eq!((dfu.dwc3.base, dfu.is_dfu), (IO + 0x8328_0000, true), "{chip:x}: the aliased port is the console's");
        assert_eq!(hw.usb_hosts.iter().flatten().count(), 4, "{chip:x}: the four other ports are hosts");
        assert_eq!(adt.resolve_pmgr_ps_reg(44), Some(IO + 0x40_0000 + 0x1_0000 + 6 * 8), "{chip:x}: bank base + bank offset + 8 * index");
        assert_eq!((adt.resolve_pmgr_ps_reg(99), adt.resolve_pmgr_ps_reg(0)), (None, None), "unknown ids resolve to nothing");

        let mut out = vec![0; 64 << 10];
        let len = synthesize_apple_fdt(&adt, None, RAM, 1 << 30, &[], &mut out).unwrap();
        let dtb = DtbView::parse(&out[..len]).unwrap();
        let mut found: Vec<(&str, u64)> = Vec::new();
        dtb.find_node(|n| {
            for c in ["makepad,apple-usb-drd", "makepad,apple-usb-host"] {
                if n.is_compatible(c) {
                    found.push((c, n.reg_by_name("dwc3").unwrap().0));
                }
            }
            false
        });
        let hosts: Vec<u64> = found.iter().filter(|f| f.0 == "makepad,apple-usb-host").map(|f| f.1).collect();
        assert_eq!(found.iter().filter(|f| f.0 == "makepad,apple-usb-drd").map(|f| f.1).collect::<Vec<_>>(), [dfu.dwc3.base], "{chip:x}: exactly one console port");
        assert_eq!(hosts.len(), 4);
        assert!(!hosts.contains(&dfu.dwc3.base) && hosts.iter().all(|h| hosts.iter().filter(|o| *o == h).count() == 1), "{chip:x}: host ports are disjoint from the console and each other");
        let host2 = dtb.find_node(|n| n.is_compatible("makepad,apple-usb-host") && n.reg(0).map(|r| r.0) == Some(IO + 0x8428_0000)).unwrap();
        assert_eq!(host2.prop("apple,pmgr-ps-reg").and_then(|p| p.as_u64()), Some(IO + 0x41_0030), "a host port carries its PMGR power state");
        assert_eq!(host2.prop("apple,dart-sid").and_then(|p| p.as_u32()), Some(1));

        let pcie = dtb.find_by_compatible("apple,pcie").expect("the root complex");
        assert!(pcie.is_compatible(&format!("apple,t{chip:04x}-pcie")));
        assert_eq!(pcie.reg_by_name("ecam"), Some((IO + 0x9000_0000, 0x1000_0000)));
        assert_eq!(pcie.reg_by_name("port2"), Some((IO + 0x8a00_0000 + 8 * 0x10_0000, 0x4000)), "port N is reg 6 + N");
        assert_eq!((pcie.reg_by_name("dart2"), pcie.reg_by_name("dart1")), (Some((IO + 0x8300_0000, 0x4000)), None));
        let ranges = pcie.prop("ranges").unwrap().value;
        assert_eq!(ranges.len(), 2 * 28, "two 7-cell windows");
        assert_eq!(ranges[..28], [&0x0200_0000u32.to_be_bytes()[..], &0xC000_0000u64.to_be_bytes(), &(IO + 0x5000_0000).to_be_bytes(), &0x1000_0000u64.to_be_bytes()].concat()[..], "BE cells, CPU side translated");
        let msi: Vec<u8> = [0u32, 0x2a0, 32].iter().flat_map(|v| v.to_be_bytes()).collect();
        assert_eq!(pcie.prop("apple,msi-range").unwrap().value, &msi[..]);
        assert_eq!(pcie.prop("apple,port-macs").unwrap().value, [2, 0, 0x02, 0x4d, 0x4b, 0x50, 0x41, 0x44], "the MAC behind pci-bridge2 is kept for port 2");
        assert_eq!(pcie.prop("apple,pmgr-ps-reg").and_then(|p| p.as_u64()), Some(IO + 0x41_0038));

        let nvme = dtb.find_by_compatible("apple,nvme-ans2").expect("ANS2");
        assert_eq!((nvme.reg_by_name("nvme"), nvme.reg_by_name("asc")), (Some((IO + 0x7bcc_0000, 0x4_0000)), Some((IO + 0x7740_0000, 0xc000))));
        assert_eq!(nvme.reg_by_name("sart"), Some((IO + 0x7bc5_0000, 0x1_0000)));
        assert_eq!(nvme.prop("apple,sart-version").and_then(|p| p.as_u32()), Some(3));
        assert_eq!(nvme.prop("apple,pmgr-ps-reg").and_then(|p| p.as_u64()), Some(IO + 0x41_0028));

        let mut wakes = Vec::new();
        adt.cpu_wakes(|w| wakes.push(w)).unwrap();
        assert_eq!(wakes.len(), cpus);
        let mut impl_regs = 0;
        dtb.find_node(|n| {
            if n.prop("device_type").and_then(|p| p.as_str()) == Some("cpu") {
                let v = n.prop("apple,cpu-impl-reg").unwrap().value;
                let mpidr = n.prop("reg").and_then(|p| p.as_u64()).unwrap();
                let w = wakes.iter().find(|w| w.mpidr == mpidr).unwrap();
                assert_eq!(v, [w.impl_reg.unwrap().base.to_be_bytes(), 0x4_0000u64.to_be_bytes()].concat(), "cpu {mpidr:#x}");
                impl_regs += 1;
            }
            false
        });
        assert_eq!(impl_regs, cpus, "{chip:x}: every CPU carries apple,cpu-impl-reg");
    }
    // An alias naming no port, no marker, five ports: the console port is unknown, so no port
    // is described as a host either.
    let mut bytes = s3_fixture(0x8132);
    let at = bytes.windows(17).position(|w| w == b"/arm-io/usb-drd1\0").unwrap();
    bytes[at + 15] = b'9';
    let hw = AdtView::parse(&bytes).unwrap().summarize().unwrap();
    assert_eq!((hw.usb_dfu, hw.usb_hosts.iter().flatten().count()), (None, 0));
}

#[test]
fn parses_zero_padded_adt_and_skips_virtual_or_non16_memory_map_entries() {
    let carveout = Region { base: RAM + 0x100000, size: 0x8000 };
    let virt = 0xfffffe00_0700_4000u64;
    let extra = [
        ("slide", words(&[0x1c_0000])),
        ("kernel-only", vec![]),
        ("Kernel-mach_header", words(&[virt])),
        ("SPTM-entry", words(&[virt + 0x800, 0x4000])),
        ("SPTM-virt", words(&[virt, 0x10_0000])),
        ("BootKC-virt", words(&[virt + 0x10_0000, 0x40_0000])),
        ("Odd-sized", vec![1; 20]),
        ("High-alias", words(&[virt + 0x100, 0x4000])),
        ("Two", words(&[RAM + 0x200000, 0x4000, RAM + 0x300000, 0x4000])),
    ];
    let mut bytes = fixture_with_map(0x8132, true, &[carveout], &extra);
    // iBoot hands `device_tree_len` rounded to a page, the tail zero-filled.
    bytes.resize((bytes.len() / 0x4000 + 1) * 0x4000, 0);
    let adt = AdtView::parse(&bytes).expect("zero padding after the root is accepted");
    let hw = adt.summarize().expect("memory-map scalars and virtual entries do not invalidate the summary");
    let expected = [carveout, Region { base: RAM + 0x10000, size: 0x4000 }, Region { base: RAM + 0x40000, size: 0x10000 }, Region { base: RAM + 0x200000, size: 0x4000 }, Region { base: RAM + 0x300000, size: 0x4000 }];
    assert_eq!(hw.reserved.total_bytes(), expected.iter().map(|r| r.size).sum::<u64>(), "only the physical pairs are reserved");
    for r in expected {
        assert!(hw.reserved.as_slice().iter().any(|s| s.base <= r.base && s.base + s.size >= r.base + r.size), "{r:?} reserved");
    }
    assert!(hw.reserved.as_slice().iter().all(|s| s.base < 1 << 63), "no kernel virtual address became a reservation");
    let mut dirty = bytes.clone();
    *dirty.last_mut().unwrap() = 1;
    assert_eq!(AdtView::parse(&dirty).unwrap_err(), AdtError::TrailingData, "a non-zero byte in the padding is still refused");
}

fn hex(s: &str) -> Vec<u8> { (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect() }

/// The USB-C slice of a T8132 M4 ADT (`Mac16,10`, macOS 26.2), values as the live tree has
/// them: `/arm-io` `ranges`, `pmgr` banks and device records (long layout), the four `usb-drd`
/// ports (only `usb-drd0` lacks `usb-restore-disable`; no `/aliases/usb-drd`), `dart-usb0` with
/// its DARTLLT/DARTBLK/GAPF `reg`s, `remap` and `mapper-usb0`, and `atc-phy0` with its tunables.
/// `drd0_regs` cuts `usb-drd0`'s `reg` list short.
fn t8132_mac_fixture(drd0_regs: usize) -> Vec<u8> {
    let records = [
        "000002000000000000000000050000000000000000000000000001000000000045435055300000000000000000000000",
        "000002000000000000000100060000000000000000000000000002000000000045435055310000000000000000000000",
        "10000000d0000000000000000000000000000000000000000000810100000000415443302d5553422d56000000000000", // 0x181 ATC0-USB-V
        "10000000000000000000000000000000000000000000000000008d01000000005553422d4c4c542d5600000000000000", // 0x18d
        "10000000d0000000000000000000000000000000000000000000260100000000415443302d5553422d44415254000000", // 0x126 ATC0-USB-DART
        "10000000ce0000000000000000000000000000000000000000002d010000000041555342305f414f4e5553422d560000", // 0x12d AUSB0_AONUSB-V
        "100000005c000000000000000000000000000000000000000000850100000000415443302d434f4d4d4f4e2d56000000", // 0x185 ATC0-COMMON-V
        "000000005c00ce000000180b0000000000000000000000000000d00000000000415443305f5553420000000000000000", // 0x0d0 ATC0_USB
        "00000000000000000000160b0000000000000000000000000000ce0000000000415443305f5553425f414f4e00000000", // 0x0ce ATC0_USB_AON
        "020000132300000000000f0300000000000000000000000000005c0000000000415443305f434f4d4d4f4e0000000000", // 0x05c ATC0_COMMON
        "18000000200022001e0200000000000000000000000000000000230000000000414649534f434e493300000000000000", // 0x023 virtual
        "10000000000000000b020000000000000000000000000000000020000000000050494f47570000000000000000000000", // 0x020 virtual
        "18000000210000001a02000000000000000000000000000000002200000000004146494e533300000000000000000000", // 0x022 virtual
        "18000000000000000c02000000000000000000000000000000002100000000004146494e533100000000000000000000", // 0x021 virtual
    ];
    let banks: [(u32, u32, u32); 16] = [
        (0, 0, 0xfff), (0, 0x100, 0x3881_ff9e), (0, 0x200, 0x7fff_e760), (0, 0x300, 0xffff_c003), (0, 0x400, 0x7dff_ffff), (0, 0x500, 0x1_f780),
        (0, 0xc00, 1), (0, 0x4000, 0), (0, 0x8000, 0x1f), (0, 0xc000, 0xf), (0, 0x1_0000, 1), (1, 0, 0x3ff7_7801), (1, 0x4000, 0), (1, 0x4100, 0), (1, 0x8000, 0), (1, 0xc000, 0),
    ];
    let ps_regs: Vec<u8> = banks.iter().flat_map(|&(r, o, m)| [u(r), u(o), u(m)].concat()).collect();
    let drd_reg = |base: u64| -> Vec<u8> {
        let windows = [(0x28_0000, 0x1_1800), (0x20_0000, 0x4000), (0x28_c000, 0x5800), (0xa8_4000, 0x4000), (0x80_0000, 0x4000), (0xa8_0000, 0x4000), (0x8_0000, 0x4000), (0x28_d000, 0x4000), (0x98_0000, 0x4000)];
        words(&windows.iter().flat_map(|&(o, n)| [base + o, n]).collect::<Vec<_>>())
    };
    let mut drd0 = drd_reg(0x4_0200_0000);
    drd0.truncate(16 * drd0_regs);
    let dart_reg = |base: u64| words(&[base, 0xc000, base + 0x8_0000, 0xc000, 0x1_8079_c000, 0x4000, 0x1_882a_4000, 0x4000]);
    let dart_tunables = hex(concat!(
        "0c0200000400000021010080000000002101008000000000",
        "20020000040000000f0f0f00000000000f0f0f0000000000",
        "2402000004000000ffffff00000000000808080000000000",
        "0003000004000000311f0000000000000100000000000000",
        "0803000004000000fcffff3f000000000000001000000000",
        "1003000004000000fcffff3f00000000fcffff3f00000000",
    ));
    let hpm = |name, sid, port| node(name, &[
        ("reg", [u(sid), u(3), u(0), u(4), u(0), u(0)].concat()),
        ("compatible", b"usbc,sn201202x,spmi\0".to_vec()), ("port-number", u(port)),
    ], &[]);
    let io = node(
        "arm-io",
        &[("compatible", b"arm-io,t8132\0".to_vec()), ("ranges", words(&[0, 0x2_0000_0000, 0x3_a000_0000, 0x4_0000_0000, 0x4_0000_0000, 0x407_4000, 0x4_0800_0000, 0x4_0800_0000, 0x407_4000, 0x4_1000_0000, 0x4_1000_0000, 0x407_4000, 0x4_1800_0000, 0x4_1800_0000, 0x407_4000]))],
        &[
            node("pmgr", &[("reg", words(&[0x1_8070_0000, 0xc_c000, 0x1_8828_0000, 0x8_0000])), ("ps-regs", ps_regs), ("devices", records.iter().flat_map(|r| hex(r)).collect())], &[]),
            node("nub-spmi-a0", &[("reg", words(&[0x1_8890_8000, 0x4000])),
                ("compatible", b"aapl,spmi\0".to_vec()), ("#address-cells", u(0))],
                &[hpm("hpm3", 8, 4), hpm("hpm0", 12, 1), hpm("hpm1", 10, 2)]),
            node("wdt", &[("reg", words(&[0x1_882b_0000, 0x4000]))], &[]),
            node(
                "atc-phy0",
                &[
                    ("reg", words(&[0x4_02a9_0000, 0x4000, 0x4_0280_0000, 0x4000, 0x4_0300_0000, 0x5_8000, 0x4_0000_0000, 0x100_0000])),
                    ("clock-gates", [u(0x12d), u(0x185)].concat()),
                    ("tunable_USB2PHY_HOST", hex("080000200370000003700000")),
                    ("tunable_USB2PHY_DEV", hex("080000200370000003000000")),
                    ("tunable_ATC_COMMON_CFG", hex("080000200100000001000000")),
                    ("tunable_ATCAXI2AF_LIOA_IOA", hex("280000202ffe0000000000002c0000200700000000000000300000207f0000000000000034000020ff00000000000000580000200b01000000000000")),
                    ("tunable_ATCAXI2AF", [
                        hex("000000200f00000003000000"),
                        hex("040000100100000001000000"), // 16-bit access
                        hex("060000200100000001000000"), // unaligned
                        hex("fc4000200000ffff00002301"),
                    ].concat()),
                    ("AAPL,phandle", u(0x10b)),
                ],
                &[],
            ),
            node(
                "dart-usb0",
                &[("reg", dart_reg(0x4_02f0_0000)), ("clock-gates", [u(0x126), u(0x126)].concat()), ("sid", [u(1), u(14)].concat()),
                  ("remap", hex("00010000")), ("AAPL,phandle", u(0x10c)), ("vm-base", words(&[0x100_0000_4000])),
                  ("dart-tunables-instance-0", dart_tunables.clone()), ("dart-tunables-instance-1", dart_tunables)],
                &[node("mapper-usb0", &[("reg", u(1)), ("AAPL,phandle", u(0x10d))], &[])],
            ),
            node(
                "usb-drd0",
                &[
                    ("reg", drd0), ("port-number", u(1)),
                    ("iommu-parent", u(0x10d)),
                    ("clock-gates", [u(0x181), u(0x18d), u(0x164), u(0x167)].concat()),
                    ("atc-phy-parent", u(0x10b)),
                    ("tunable_PIPE_HANDLER_DEFAULT", hex("440000200400000004000000")),
                ],
                &[],
            ),
            node(
                "dart-usb1",
                &[("reg", dart_reg(0x4_0af0_0000)), ("clock-gates", [u(0x128), u(0x128)].concat()), ("AAPL,phandle", u(0x112))],
                &[node("mapper-usb1", &[("reg", u(1)), ("AAPL,phandle", u(0x113))], &[])],
            ),
            node("dart-usb2", &[("reg", dart_reg(0x4_12f0_0000))],
                &[node("mapper-usb2", &[("reg", u(1)), ("AAPL,phandle", u(0x119))], &[])]),
            node("dart-usb3", &[("reg", dart_reg(0x4_1af0_0000))],
                &[node("mapper-usb3", &[("reg", u(1)), ("AAPL,phandle", u(0x123))], &[])]),
            node("usb-drd1", &[("reg", drd_reg(0x4_0a00_0000)), ("port-number", u(2)), ("iommu-parent", u(0x113)), ("usb-restore-disable", vec![])], &[]),
            node("usb-drd2", &[("reg", drd_reg(0x4_1200_0000)), ("port-number", u(3)), ("iommu-parent", u(0x119)), ("usb-restore-disable", vec![]), ("usb-device-disable", vec![])], &[]),
            node("usb-drd3", &[("reg", drd_reg(0x4_1a00_0000)), ("port-number", u(4)), ("iommu-parent", u(0x123)), ("usb-restore-disable", vec![])], &[]),
        ],
    );
    node(
        "device-tree",
        &[("compatible", b"J773gAP\0Mac16,10\0AppleARM\0".to_vec())],
        &[
            node("chosen", &[("chip-id", u(0x8132)), ("board-id", u(0x2a))], &[node("memory-map", &[("slide", words(&[0x1c_0000]))], &[])]),
            node("aliases", &[("dcp0", b"/arm-io/dcp0\0".to_vec())], &[]),
            io,
        ],
    )
}

#[test]
fn binds_t8132_dart_vm_base_tunables_and_usb_fabric_regs() {
    let bytes = t8132_mac_fixture(9);
    let adt = AdtView::parse(&bytes).unwrap();
    let port = adt.summarize().unwrap().usb_dfu.unwrap();
    assert_eq!(port.dart_vm_base, 0x100_0000_4000);
    assert_eq!(port.drd_cfg, Some(Region { base: 0x4_0220_0000, size: 0x4000 }));
    let dart = port.dart.unwrap().base;
    for instance in 0..=1 {
        let prop = adt.dart_tunables(dart, instance).unwrap();
        assert_eq!(tunable64_u32_entries(prop).collect::<Vec<_>>(), [
            (0x20c, 0x8000_0121, 0x8000_0121), (0x220, 0xf0f0f, 0xf0f0f),
            (0x224, 0xffffff, 0x80808), (0x300, 0x1f31, 1),
            (0x308, 0x3fff_fffc, 0x1000_0000), (0x310, 0x3fff_fffc, 0x3fff_fffc),
        ]);
        assert_eq!(tunable64_u32_entries(&prop[..23]).next(), None);
        assert_eq!(tunable64_u32_entries(&prop[..prop.len() - 1]).next(), None);
    }
    assert_eq!(adt.dart_tunables(dart, 2), None);
    assert_eq!(adt.dart_tunables(port.dart_blk.unwrap().base, 1), None);
    // Skip malformed entries without losing the following valid one.
    let entry = &adt.dart_tunables(dart, 0).unwrap()[..24];
    let mut mixed = entry.repeat(5);
    mixed[4] = 8;
    mixed[24] |= 1;
    mixed[48 + 12] = 1;
    mixed[72 + 20] = 1;
    assert_eq!(tunable64_u32_entries(&mixed).collect::<Vec<_>>(), [(0x20c, 0x8000_0121, 0x8000_0121)]);
    let lioa = adt.atc_axi2af_lioa_tunable(port.usb2_phy.unwrap().base).unwrap();
    assert_eq!(tunable32_entries(lioa).collect::<Vec<_>>(),
        [(0x28, 0xfe2f, 0), (0x2c, 7, 0), (0x30, 0x7f, 0), (0x34, 0xff, 0), (0x58, 0x10b, 0)]);
}

#[test]
fn binds_t8132_spmi_hpm_sid_by_port_number() {
    let mut bytes = t8132_mac_fixture(9);
    let adt = AdtView::parse(&bytes).unwrap();
    let hw = adt.summarize().unwrap();
    let spmi = Some(Region { base: 0x3_8890_8000, size: 0x4000 });
    let ports: Vec<_> = hw.usb_dfu.iter().chain(hw.usb_hosts.iter().flatten())
        .map(|p| (p.dwc3.base, p.spmi, p.hpm_sid)).collect();
    assert_eq!(ports, [(0x4_0228_0000, spmi, Some(12)), (0x4_0a28_0000, spmi, Some(10)),
        (0x4_1228_0000, None, None), (0x4_1a28_0000, spmi, Some(8))]);
    // Keep every name, SID and address fixed while moving the primary to port number 4.
    let number = adt.find_path("/arm-io/usb-drd0").unwrap().prop("port-number").unwrap();
    let offset = number.as_ptr() as usize - bytes.as_ptr() as usize;
    bytes[offset..offset + 4].copy_from_slice(&4u32.to_le_bytes());
    let moved = AdtView::parse(&bytes).unwrap().summarize().unwrap().usb_dfu.unwrap();
    assert_eq!((moved.spmi, moved.hpm_sid), (spmi, Some(8)));
}

#[test]
fn socd_trace_ram_requires_full_792_or_64_bytes() {
    let trace = |reg| node("socd-trace-ram", &[("reg", reg)], &[]);
    let region = |child| {
        let bytes = node("device-tree", &[], &[child]);
        AdtView::parse(&bytes).unwrap().socd_trace_ram()
    };
    let full = Region { base: 0x3_8de6_6014, size: 0x318 };
    assert_eq!(region(trace(words(&[full.base, full.size]))), Some(full));
    let valid = trace(words(&[0x1_0000_0004, 0x40]));
    assert_eq!(region(valid.clone()), Some(Region { base: 0x1_0000_0004, size: 0x40 }));
    assert_eq!(region(node("arm-io", &[], &[valid])), None);
    for reg in [words(&[0, 0x40]), words(&[2, 0x40]), words(&[4, 0x3f]), words(&[4])] {
        assert_eq!(region(trace(reg)), None);
    }
}

#[test]
fn selects_usb_drd0_via_absent_usb_restore_disable_and_binds_dual_dart_and_usb2phy() {
    let bytes = t8132_mac_fixture(9);
    let hw = AdtView::parse(&bytes).unwrap().summarize().unwrap();
    let r = |base, size| Some(Region { base, size });
    let port = hw.usb_dfu.expect("usb-drd0 is the one port without usb-restore-disable");
    assert_eq!((port.dwc3, port.is_dfu), (Region { base: 0x4_0228_0000, size: 0x1_1800 }, true), "rear centre Port-USB-C@1");
    assert_eq!((port.dart, port.dart_blk, port.dart_sid), (r(0x4_02f0_0000, 0xc000), r(0x4_02f8_0000, 0xc000), 1), "DARTLLT + DARTBLK via mapper-usb0@1");
    let phy = r(0x4_02a9_0000, 0x4000);
    assert_eq!((port.atc_phy, port.usb2_phy, port.pipehandler), (phy, phy, r(0x4_02a8_4000, 0x4000)), "atc-phy0 reg 0 and usb-drd0 reg 3");
    assert_eq!((port.pmgr_dev_id, port.dart_pmgr_id, port.phy_pmgr_id), (Some(0x181), Some(0x126), Some(0x12d)), "first clock-gate of each node");
    assert_eq!(port.usb2_dev_tunable, Some((0x08, 0x7003, 0x0003)), "tunable_USB2PHY_DEV: VBUS valid, device role");
    let hosts: Vec<_> = hw.usb_hosts.iter().flatten().map(|h| (h.dwc3.base, h.dart.map(|d| d.base), h.dart_blk.map(|d| d.base), h.is_dfu)).collect();
    assert_eq!(hosts, [
        (0x4_0a28_0000, Some(0x4_0af0_0000), Some(0x4_0af8_0000), false),
        (0x4_1228_0000, Some(0x4_12f0_0000), Some(0x4_12f8_0000), false),
        (0x4_1a28_0000, Some(0x4_1af0_0000), Some(0x4_1af8_0000), false),
    ], "each host port binds its own DART");
    let pipes: Vec<_> = hw.usb_hosts.iter().flatten().filter(|p| !p.device_disabled).map(|p| p.pipehandler).collect();
    assert_eq!(pipes, [r(0x4_0aa8_4000, 0x4000), r(0x4_1aa8_4000, 0x4000)], "rear ports bind their own PIPE handlers");
    let mut unbound = bytes.clone();
    let at = unbound.windows(11).position(|w| w == b"mapper-usb3").unwrap();
    let phandle = unbound[at..].windows(12).position(|w| w == b"AAPL,phandle").unwrap() + at + 36;
    unbound[phandle..phandle + 4].copy_from_slice(&0u32.to_le_bytes());
    let hw = AdtView::parse(&unbound).unwrap().summarize().unwrap();
    assert_eq!(hw.usb_hosts.iter().flatten().count(), 2, "port with no matching DART is omitted");

    let bare = AdtView::parse(&t8132_mac_fixture(1)).unwrap().summarize().unwrap().usb_dfu.unwrap();
    assert_eq!((bare.usb2_phy, bare.pipehandler), (phy, None), "USB2 PHY is independent of the controller's reg list");

    let mut both = t8132_mac_fixture(9);
    let at = both.windows(19).position(|w| w == b"usb-restore-disable").unwrap();
    both[at] = b'x'; // usb-drd1 loses its marker: two open ports
    let hw = AdtView::parse(&both).unwrap().summarize().unwrap();
    assert_eq!((hw.usb_dfu, hw.usb_hosts.iter().flatten().count()), (None, 0), "two candidate device ports: none is guessed");
}

#[test]
fn marks_usb_device_disable_on_front_hub_port_only() {
    let bytes = t8132_mac_fixture(9);
    let hw = AdtView::parse(&bytes).unwrap().summarize().unwrap();
    assert!(!hw.usb_dfu.unwrap().device_disabled);
    let flags: Vec<_> = hw.usb_hosts.iter().flatten().map(|p| (p.dwc3.base, p.device_disabled)).collect();
    assert_eq!(flags, [(0x4_0a28_0000, false), (0x4_1228_0000, true), (0x4_1a28_0000, false)]);
}

#[test]
fn binds_t8132_atc_common_axi2af_and_tunable_entries() {
    let bytes = t8132_mac_fixture(9);
    let adt = AdtView::parse(&bytes).unwrap();
    let port = adt.summarize().unwrap().usb_dfu.unwrap();
    assert_eq!(port.atc_common, Some(Region { base: 0x4_0280_0000, size: 0x4000 }));
    assert_eq!(port.axi2af, Some(Region { base: 0x4_0000_0000, size: 0x100_0000 }));
    assert_eq!(port.atc_common_tunable, Some((8, 1, 1)));
    assert_eq!(port.pipehandler_tunable, Some((0x44, 4, 4)));
    let prop = adt.atc_axi2af_tunable(0x4_02a9_0000).unwrap();
    assert_eq!(tunable32_entries(prop).collect::<Vec<_>>(), [(0, 15, 3), (0x40fc, 0xffff_0000, 0x0123_0000)]);
    assert_eq!(tunable32_entries(&prop[..prop.len() - 1]).next(), None, "truncated last entry invalidates the list");
    assert_eq!(adt.atc_axi2af_tunable(0x4_0280_0000), None, "only reg 0 identifies the PHY");
}

#[test]
fn parses_m4_dart_remap_sid_mask_and_pipehandler_tunable() {
    let bytes = t8132_mac_fixture(9);
    let hw = AdtView::parse(&bytes).unwrap().summarize().unwrap();
    let port = hw.usb_dfu.unwrap();
    assert_eq!((port.dart_sid, port.dart_sid_mask), (1, 0b11), "dart-usb0 remap <00 01 00 00>: hw SID 0 -> logical SID 1");
    assert_eq!(port.pipehandler_tunable, Some((0x44, 4, 4)), "tunable_PIPE_HANDLER_DEFAULT on usb-drd0");
    let host = hw.usb_hosts.iter().flatten().next().unwrap();
    assert_eq!((host.dart_sid, host.dart_sid_mask, host.pipehandler_tunable), (1, 0b10, None), "no remap, no tunable: only the bound SID");

    let mut other = bytes.clone();
    let at = other.windows(5).position(|w| w == b"remap").unwrap() + 36;
    assert_eq!(other[at..at + 4], [0, 1, 0, 0]);
    other[at + 1] = 2; // the entry now targets SID 2, not dart-usb0's SID 1
    let port = AdtView::parse(&other).unwrap().summarize().unwrap().usb_dfu.unwrap();
    assert_eq!(port.dart_sid_mask, 0b10, "a remap entry for another SID is ignored");
}

#[test]
fn resolves_t8132_virtual_pmgr_chain_in_bottom_up_dependency_order() {
    let bytes = t8132_mac_fixture(9);
    let adt = AdtView::parse(&bytes).unwrap();
    let (common, aon, usb) = (0x3_8070_0378, 0x3_8828_00b0, 0x3_8828_00c0);
    let chain = |id| {
        let mut out = [0; hw::PMGR_CHAIN_DEPTH];
        let n = adt.resolve_pmgr_chain(id, &mut out);
        out[..n].to_vec()
    };
    assert_eq!(chain(0x181), [common, aon, usb], "ATC0-USB-V -> ATC0_USB after both of its parents");
    assert_eq!(chain(0x126), [common, aon, usb], "the DART gate sits on the same domain");
    assert_eq!((chain(0x12d), chain(0x185)), (vec![aon], vec![common]), "atc-phy0's gates");
    assert_eq!((chain(0x18d), chain(0x999), chain(0)), (vec![], vec![], vec![]), "virtual root, unknown id, id 0");
    assert_eq!((adt.resolve_pmgr_ps_reg(0x181), adt.resolve_pmgr_ps_reg(0xd0)), (None, Some(usb)), "a virtual id has no register of its own");

    // A cycle among the virtual ancestors (0x021 -> 0x023) ends the walk with the same chain.
    let mut cyclic = bytes.clone();
    let rec = hex("18000000000000000c02000000000000000000000000000000002100000000004146494e533100000000000000000000");
    let at = cyclic.windows(48).position(|w| w == &rec[..]).unwrap();
    cyclic[at + 4] = 0x23;
    let adt = AdtView::parse(&cyclic).unwrap();
    let mut out = [0; hw::PMGR_CHAIN_DEPTH];
    let n = adt.resolve_pmgr_chain(0x181, &mut out);
    assert_eq!(out[..n], [common, aon, usb]);
}

#[test]
fn synthesizes_stage1_smp_handoff_under_chosen_with_and_without_framebuffer() {
    let bytes = s3_fixture(0x8132);
    let adt = AdtView::parse(&bytes).unwrap();
    let smp = Stage1SmpHandoff {
        secondary_entry_pa: 0x100_0048_1000,
        secondary_park_pa: 0x100_0046_4080,
    };

    // 1. Headless boot (`fb == None`): `/chosen` is still emitted with both SMP handoff properties.
    let mut out = vec![0u8; 64 << 10];
    let stage1 = Stage1Chosen { smp: Some(smp), usb_hotload: false };
    let len = synthesize_apple_fdt_for_stage1(&adt, None, RAM, 1 << 30, &[], stage1, &mut out).unwrap();
    let dtb = DtbView::parse(&out[..len]).unwrap();
    let chosen = dtb.find_node(|n| n.name == "chosen").expect("/chosen present");
    assert_eq!(chosen.prop("makepad,stage1-secondary-entry-pa").and_then(|p| p.as_u64()), Some(smp.secondary_entry_pa));
    assert_eq!(chosen.prop("makepad,stage1-secondary-park-pa").and_then(|p| p.as_u64()), Some(smp.secondary_park_pa));
    assert!(chosen.prop("makepad,usb-hotload").is_none(), "an embedded auto-boot is not a USB hotload");

    // 2. With framebuffer: `/chosen` carries both the SMP properties and the `simple-framebuffer` child.
    let fb = AdtBootFb { phys_base: RAM + 0x2000_0000, width: 1280, height: 720, stride: 1280 * 4, format: FbFormat::X8R8G8B8 };
    let len2 = synthesize_apple_fdt_for_stage1(&adt, Some(fb), RAM, 1 << 30, &[], stage1, &mut out).unwrap();
    let dtb2 = DtbView::parse(&out[..len2]).unwrap();
    let chosen2 = dtb2.find_node(|n| n.name == "chosen").expect("/chosen present with fb");
    assert_eq!(chosen2.prop("makepad,stage1-secondary-entry-pa").and_then(|p| p.as_u64()), Some(smp.secondary_entry_pa));
    assert_eq!(chosen2.prop("makepad,stage1-secondary-park-pa").and_then(|p| p.as_u64()), Some(smp.secondary_park_pa));
    assert!(dtb2.find_by_compatible("simple-framebuffer").is_some(), "simple-framebuffer preserved under /chosen");

    // 3. A headless USB hotload without SMP trampolines still gets `/chosen` with the empty marker.
    let hotload = Stage1Chosen { smp: None, usb_hotload: true };
    let len3 = synthesize_apple_fdt_for_stage1(&adt, None, RAM, 1 << 30, &[], hotload, &mut out).unwrap();
    let dtb3 = DtbView::parse(&out[..len3]).unwrap();
    let chosen3 = dtb3.find_node(|n| n.name == "chosen").expect("/chosen present for a USB hotload");
    assert_eq!(chosen3.prop("makepad,usb-hotload").map(|p| p.value.len()), Some(0));
    assert!(chosen3.prop("makepad,stage1-secondary-entry-pa").is_none());
}
