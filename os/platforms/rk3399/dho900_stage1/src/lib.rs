#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::{borrow::Cow, string::String, vec::Vec};
use core::fmt::Write;
use dho900_input::frontpanel::{Decoder, Key, PanelEvent, Parser};
use makepad_os_core::{
    arm64::{BLOCK_2M, KEXEC_MAX_BYTES, KEXEC_SLOTS, PAGE_SIZE},
    dtb::{DtbMemRegion, DtbView},
    lz4_boot::{
        crc32_ieee, is_mkplz4, MKPLZ4_BLOCK_ENTRY_LEN, MKPLZ4_COMP_RAW_BIT, MKPLZ4_HEADER_LEN, MKPLZ4_MIN_BLOCK_SIZE,
    },
};
use makepad_os_rk3399_soc::{
    cru_grf::{hiword, Grf, PinFunc, CRU_BASE, CRU_CLKGATE_CON0, CRU_CLKSEL_CON0},
    mmio::MmioSpace,
    uart::{Uart, LSR, LSR_DR, RBR_THR_DLL, UART0_BASE},
};

pub const STAGE2_SLOT_CANDIDATES: [u64; 3] = [0x4420_0000, 0x4820_0000, 0x4020_0000];
pub const FALLBACK_RAMDISK_PA: u64 = 0x04BF_0000;
pub const PATCHED_DTB_PA: u64 = 0x3F00_0000;
pub const STAGE2_MAX_BYTES: u64 = 48 * 1024 * 1024;
pub const TRUSTZONE_BASE: u64 = 0x0840_0000;
pub const TRUSTZONE_END: u64 = 0x0A20_0000;
pub const MMIO_START: u64 = 0xF800_0000;

/// Supply UART0 from xin24m and route RX/TX to the front panel before polling for Default.
pub fn configure_uart0_panel<M: MmioSpace>(io: &M) {
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 9 * 4, hiword(0x0007, 0));
    io.write32(CRU_BASE + CRU_CLKGATE_CON0 + 22 * 4, hiword(0x0001, 0));
    io.write32(CRU_BASE + CRU_CLKSEL_CON0 + 33 * 4, hiword(0x0300, 0x0200));
    let grf = Grf::new(io);
    let _ = grf.set_iomux(2, 16, PinFunc(1));
    let _ = grf.set_iomux(2, 17, PinFunc(1));
}

pub fn stage1_rx_range(pa: u64, len: u64) -> Option<(u64, u64)> {
    let end = pa.checked_add(len)?.checked_next_multiple_of(BLOCK_2M)?;
    (len != 0).then_some((pa & !(BLOCK_2M - 1), end))
}

fn overlaps((base, end): (u64, u64), (lo, hi): (u64, u64)) -> bool {
    lo < hi && base < hi && lo < end
}

pub fn range_in_ram_outside_tz(base: u64, len: u64, banks: &[DtbMemRegion]) -> bool {
    let Some(end) = base.checked_add(len) else { return false };
    len != 0
        && end <= MMIO_START
        && !overlaps((base, end), (TRUSTZONE_BASE, TRUSTZONE_END))
        && banks
            .iter()
            .any(|b| b.base <= base && b.base.checked_add(b.size).is_some_and(|e| end <= e))
}

pub fn select_stage2_load_pa(stage2_ram_len: u64, excluded: &[(u64, u64)]) -> Option<u64> {
    if !(1..=STAGE2_MAX_BYTES).contains(&stage2_ram_len) {
        return None;
    }
    let size = stage2_ram_len.next_multiple_of(PAGE_SIZE);
    STAGE2_SLOT_CANDIDATES
        .into_iter()
        .find(|&pa| excluded.iter().all(|&r| !overlaps((pa, pa + size), r)))
}

/// A short bank can cover the flat file without covering its BSS. Record each
/// unusable candidate so the second selection can only move to a fitting slot.
pub fn stage2_slot_in_ram(size: u64, banks: &[DtbMemRegion], excluded: &mut Vec<(u64, u64)>) -> Option<u64> {
    loop {
        let pa = select_stage2_load_pa(size, excluded)?;
        if range_in_ram_outside_tz(pa, size.next_multiple_of(PAGE_SIZE), banks) {
            return Some(pa);
        }
        excluded.push((pa, pa + 1));
    }
}

pub fn select_patched_dtb_pa(dtb_len: u64, banks: &[DtbMemRegion], excluded: &[(u64, u64)]) -> Option<u64> {
    let size = dtb_len.checked_next_multiple_of(PAGE_SIZE)?;
    if size == 0 {
        return None;
    }
    let blocked = || {
        excluded
            .iter()
            .copied()
            .chain([(TRUSTZONE_BASE, TRUSTZONE_END)])
            .chain(KEXEC_SLOTS.map(|pa| (pa, pa + KEXEC_MAX_BYTES as u64)))
    };
    if range_in_ram_outside_tz(PATCHED_DTB_PA, size, banks)
        && blocked().all(|r| !overlaps((PATCHED_DTB_PA, PATCHED_DTB_PA + size), r))
    {
        return Some(PATCHED_DTB_PA);
    }
    for (lo, hi) in [(0x0B00_0000, 0x4000_0000), (PAGE_SIZE, MMIO_START)] {
        for b in banks {
            let Some(bank_end) = b.base.checked_add(b.size) else {
                continue;
            };
            let limit = hi.min(bank_end);
            let mut cursor = lo.max(b.base);
            while cursor < limit {
                let base = cursor.checked_next_multiple_of(PAGE_SIZE)?;
                let end = base.checked_add(size)?;
                if end > limit {
                    break;
                }
                match blocked().filter(|&r| overlaps((base, end), r)).map(|(_, e)| e).max() {
                    Some(next) => cursor = next,
                    None => return Some(base),
                }
            }
        }
    }
    None
}

// The core verifier requires the exact container length. The Android boot image can
// append up to three pad bytes, and the fallback PA has no loader-supplied length.
pub fn mkplz4_table_end(header: &[u8]) -> Option<usize> {
    let h = header.get(..MKPLZ4_HEADER_LEN)?;
    let count = u32::from_le_bytes(h[28..32].try_into().ok()?) as usize;
    if !is_mkplz4(h)
        || u32::from_le_bytes(h[64..68].try_into().ok()?) != crc32_ieee(&h[..64])
        || count == 0
        || count > STAGE2_MAX_BYTES.div_ceil(u64::from(MKPLZ4_MIN_BLOCK_SIZE)) as usize
    {
        return None;
    }
    Some(MKPLZ4_HEADER_LEN + count * MKPLZ4_BLOCK_ENTRY_LEN)
}

pub fn mkplz4_container_len(prefix: &[u8]) -> Option<usize> {
    let table = prefix.get(MKPLZ4_HEADER_LEN..mkplz4_table_end(prefix)?)?;
    let mut total = MKPLZ4_HEADER_LEN + table.len();
    for entry in table.chunks_exact(MKPLZ4_BLOCK_ENTRY_LEN) {
        let stored = u32::from_le_bytes(entry[..4].try_into().ok()?) & !MKPLZ4_COMP_RAW_BIT;
        total = total.checked_add(stored as usize)?;
    }
    (total <= STAGE2_MAX_BYTES as usize).then_some(total)
}

#[derive(Default)]
struct Escape {
    parser: Parser,
    decoder: Decoder,
}

impl Escape {
    fn bytes_contain_default_escape(&mut self, bytes: &[u8]) -> bool {
        bytes.iter().filter_map(|&b| self.parser.push(b)).any(|(cmd, data)| {
            matches!(
                self.decoder.decode(cmd, data),
                Some(PanelEvent::Key {
                    key: Key::Default,
                    down: true
                })
            )
        })
    }
}

pub fn bytes_contain_default_escape(bytes: &[u8]) -> bool {
    Escape::default().bytes_contain_default_escape(bytes)
}

pub fn poll_front_panel_escape<M: MmioSpace>(uart0: &mut Uart<M>, mmio: &M, window_us: u64) -> bool {
    let start = mmio.now_us();
    let mut escape = Escape::default();
    // Uart::poll drains until LSR_DR clears. Check the deadline between individual reads
    // here so a stuck line or continuous input cannot hold recovery open.
    while mmio.now_us().wrapping_sub(start) < window_us {
        let byte = uart0.rx.pop().or_else(|| {
            (mmio.read32(UART0_BASE + LSR) & LSR_DR != 0).then(|| mmio.read32(UART0_BASE + RBR_THR_DLL) as u8)
        });
        if let Some(b) = byte {
            if escape.bytes_contain_default_escape(core::slice::from_ref(&b)) {
                return true;
            }
        } else {
            mmio.delay_us(1);
        }
    }
    false
}

fn word(bytes: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_be_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?) as usize)
}

fn cstr(bytes: &[u8], at: usize) -> Option<&[u8]> {
    let tail = bytes.get(at..)?;
    tail.get(..tail.iter().position(|&b| b == 0)?)
}

struct Fdt<'a> {
    bytes: &'a [u8],
    reservations: &'a [u8],
    tree: &'a [u8],
    names: &'a [u8],
}

impl<'a> Fdt<'a> {
    fn read(bytes: &'a [u8]) -> Option<Self> {
        let bytes = bytes.get(..word(bytes, 4)?)?;
        let st = word(bytes, 8)?;
        let names = word(bytes, 12)?;
        let reserve = word(bytes, 16)?;
        let version = word(bytes, 20)?;
        let (header_len, tree_len) = match version {
            16 => (36, names.checked_sub(st)?),
            17 => (40, word(bytes, 36)?),
            _ => return None,
        };
        if word(bytes, 0)? != 0xd00dfeed
            || word(bytes, 24)? > version
            || st.min(names).min(reserve) < header_len
            || st % 4 != 0
            || reserve % 8 != 0
        {
            return None;
        }
        let st_end = st.checked_add(tree_len)?;
        let names_end = names.checked_add(word(bytes, 32)?)?;
        let mut r_end = reserve;
        loop {
            let pair = bytes.get(r_end..r_end.checked_add(16)?)?;
            r_end += 16;
            if pair == [0; 16] {
                break;
            }
        }
        let r = (reserve as u64, r_end as u64);
        let t = (st as u64, st_end as u64);
        let n = (names as u64, names_end as u64);
        if overlaps(r, t) || overlaps(r, n) || overlaps(t, n) {
            return None;
        }
        Some(Self {
            bytes,
            reservations: &bytes[reserve..r_end],
            tree: bytes.get(st..st_end)?,
            names: bytes.get(names..names_end)?,
        })
    }

    fn output(&self, extra: usize) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let size = 40usize
            .checked_add(self.reservations.len())?
            .checked_add(self.tree.len())?
            .checked_add(self.names.len())?
            .checked_add(extra)?;
        out.try_reserve_exact(size).ok()?;
        out.extend_from_slice(&self.bytes[..36]);
        out.resize(40, 0);
        out.extend_from_slice(self.reservations);
        Some(out)
    }

    fn finish(&self, mut out: Vec<u8>, add_name: bool) -> Option<Vec<u8>> {
        let st = 40 + self.reservations.len();
        let names = out.len();
        out.extend_from_slice(self.names);
        if add_name {
            out.extend_from_slice(b"bootargs\0");
        }
        for (off, value) in [
            (4, out.len()),
            (8, st),
            (12, names),
            (16, 40),
            (20, 17),
            (24, 16),
            (32, out.len() - names),
            (36, names - st),
        ] {
            out[off..off + 4].copy_from_slice(&u32::try_from(value).ok()?.to_be_bytes());
        }
        Some(out)
    }
}

/// DtbView expects the v17 structure-size word. Normalize v16 (and unordered blocks)
/// once. The normal stock v17 path borrows the firmware's bytes without allocating.
pub fn readable_dtb(input: &[u8]) -> Option<Cow<'_, [u8]>> {
    let f = Fdt::read(input)?;
    let bytes = if word(f.bytes, 20)? == 17 && word(f.bytes, 16)? < word(f.bytes, 8)? && word(f.bytes, 24)? >= 16 {
        Cow::Borrowed(f.bytes)
    } else {
        let mut out = f.output(0)?;
        out.extend_from_slice(f.tree);
        Cow::Owned(f.finish(out, false)?)
    };
    Some(bytes)
}

fn bootargs(old: &str, strikes: u8, safe_mode: bool) -> Option<String> {
    let mut text = String::new();
    text.try_reserve_exact(old.len().checked_add(32)?).ok()?;
    // Linux permits whitespace inside double-quoted arguments.
    let mut quoted = false;
    for token in old
        .split(|c: char| {
            if c == '"' {
                quoted = !quoted;
            }
            !quoted && c.is_ascii_whitespace()
        })
        .filter(|s| !s.is_empty())
    {
        if ["mkp_strikes=", "mkp_safe=", "mkp_chained="]
            .iter()
            .any(|prefix| token.starts_with(prefix))
        {
            continue;
        }
        text.push_str(token);
        text.push(' ');
    }
    write!(text, "mkp_strikes={strikes}").ok()?;
    if safe_mode {
        text.push_str(" mkp_safe=1");
    }
    Some(text)
}

fn emit_word(out: &mut Vec<u8>, n: usize) -> Option<()> {
    out.extend_from_slice(&u32::try_from(n).ok()?.to_be_bytes());
    Some(())
}

fn emit_prop(out: &mut Vec<u8>, name: usize, data: &[u8]) -> Option<()> {
    emit_word(out, 3)?;
    emit_word(out, data.len() + 1)?;
    emit_word(out, name)?;
    out.extend_from_slice(data);
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    Some(())
}

pub fn patch_stage2_dtb(input: &[u8], strikes: u8, safe_mode: bool) -> Option<Vec<u8>> {
    let bytes = readable_dtb(input)?;
    let view = DtbView::parse(&bytes).ok()?;
    let f = Fdt::read(&bytes)?;
    let old = match view.top_level("chosen").and_then(|n| n.prop("bootargs")) {
        Some(p) => {
            let s = p.value.strip_suffix(&[0])?;
            if s.contains(&0) {
                return None;
            }
            core::str::from_utf8(s).ok()?
        }
        None => "",
    };
    let args = bootargs(old, strikes, safe_mode)?;
    let name = f.names.windows(9).position(|w| w == b"bootargs\0");
    let off = name.unwrap_or(f.names.len());
    let mut out = f.output(args.len().checked_add(48)?)?;
    let (mut at, mut depth) = (0, 0usize);
    let (mut chosen, mut seen_chosen, mut closed_root) = (false, false, false);
    loop {
        let start = at;
        let tag = word(f.tree, at)?;
        at += 4;
        match tag {
            1 => {
                let node = cstr(f.tree, at)?;
                if depth == 0 && (closed_root || !node.is_empty()) {
                    return None;
                }
                at = (at + node.len() + 1).next_multiple_of(4);
                out.extend_from_slice(f.tree.get(start..at)?);
                if depth == 1 && node == b"chosen" {
                    if seen_chosen {
                        return None;
                    }
                    chosen = true;
                    seen_chosen = true;
                    emit_prop(&mut out, off, args.as_bytes())?;
                }
                depth += 1;
            }
            2 => {
                depth = depth.checked_sub(1)?;
                if depth == 1 {
                    chosen = false;
                }
                if depth == 0 {
                    if !seen_chosen {
                        emit_word(&mut out, 1)?;
                        out.extend_from_slice(b"chosen\0\0");
                        emit_prop(&mut out, off, args.as_bytes())?;
                        emit_word(&mut out, 2)?;
                    }
                    closed_root = true;
                }
                emit_word(&mut out, 2)?;
            }
            3 if depth > 0 => {
                let len = word(f.tree, at)?;
                let prop = cstr(f.names, word(f.tree, at + 4)?)?;
                at = at.checked_add(8)?.checked_add(len)?.checked_next_multiple_of(4)?;
                let raw = f.tree.get(start..at)?;
                if !(chosen && depth == 2 && matches!(prop, b"bootargs" | b"linux,initrd-start" | b"linux,initrd-end"))
                {
                    out.extend_from_slice(raw);
                }
            }
            4 => emit_word(&mut out, 4)?,
            9 if depth == 0 && closed_root => {
                emit_word(&mut out, 9)?;
                break;
            }
            _ => return None,
        }
    }
    let out = f.finish(out, name.is_none())?;
    let check = DtbView::parse(&out).ok()?;
    (check.chosen_bootargs() == Some(args.as_str()) && check.chosen_initrd().is_none()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dho900_input::frontpanel::frame;
    use makepad_os_rk3399_soc::mmio::{MockDevice, MockMmio, MockRegs};
    use std::collections::VecDeque;

    #[test]
    fn stage1_configure_uart0_panel_sets_clocks_24m_and_gpio2c_iomux() {
        use makepad_os_rk3399_soc::cru_grf::{GRF_BASE, GRF_GPIO2A_IOMUX};
        let m = MockMmio::new();
        let g9 = CRU_BASE + CRU_CLKGATE_CON0 + 9 * 4;
        let g22 = CRU_BASE + CRU_CLKGATE_CON0 + 22 * 4;
        let cs33 = CRU_BASE + CRU_CLKSEL_CON0 + 33 * 4;
        let gpio2c = GRF_BASE + GRF_GPIO2A_IOMUX + 8;
        for (reg, seed) in [(g9, 0xffff), (g22, 0xffff), (cs33, 0), (gpio2c, 0xff00)] {
            m.hiword_range(reg, 4);
            m.set(reg, seed);
        }
        configure_uart0_panel(&m);
        assert_eq!((m.get(g9), m.get(g22)), (0xfff8, 0xfffe));
        assert_eq!(m.get(cs33), 0x0200);
        assert_eq!(m.get(gpio2c), 0xff05);
    }

    fn node(tree: &mut Vec<u8>, name: &str) {
        emit_word(tree, 1).unwrap();
        tree.extend_from_slice(name.as_bytes());
        tree.push(0);
        tree.resize(tree.len().next_multiple_of(4), 0);
    }
    fn prop(tree: &mut Vec<u8>, names: &mut Vec<u8>, name: &str, data: &[u8]) {
        for word in [3, data.len(), names.len()] {
            emit_word(tree, word).unwrap();
        }
        names.extend_from_slice(name.as_bytes());
        names.push(0);
        tree.extend_from_slice(data);
        tree.resize(tree.len().next_multiple_of(4), 0);
    }
    fn firmware_tree(chosen: bool, version: u32) -> Vec<u8> {
        let (mut tree, mut names) = (Vec::new(), Vec::new());
        node(&mut tree, "");
        prop(&mut tree, &mut names, "compatible", b"rigol,dho900\0rockchip,rk3399\0");
        if chosen {
            node(&mut tree, "chosen");
            prop(
                &mut tree,
                &mut names,
                "bootargs",
                b"quiet mkp_strikes=1 label=\"a  b\" mkp_safe=0 mkp_chained=1\0",
            );
            prop(
                &mut tree,
                &mut names,
                "linux,initrd-start",
                &FALLBACK_RAMDISK_PA.to_be_bytes(),
            );
            prop(
                &mut tree,
                &mut names,
                "linux,initrd-end",
                &(FALLBACK_RAMDISK_PA + 4096).to_be_bytes(),
            );
            node(&mut tree, "child");
            prop(&mut tree, &mut names, "linux,initrd-end", &7u32.to_be_bytes());
            emit_word(&mut tree, 2).unwrap();
            emit_word(&mut tree, 2).unwrap();
        }
        node(&mut tree, "serial@ff1a0000");
        prop(&mut tree, &mut names, "bootargs", b"sibling\0");
        for w in [2, 2, 9] {
            emit_word(&mut tree, w).unwrap();
        }
        let mut out = Vec::new();
        for w in [
            0xd00dfeed,
            72 + tree.len() + names.len(),
            72,
            72 + tree.len(),
            40,
            version as usize,
            16,
            7,
            names.len(),
        ] {
            emit_word(&mut out, w).unwrap();
        }
        emit_word(&mut out, if version == 17 { tree.len() } else { 0 }).unwrap();
        for n in [0x34000u64, 4096, 0, 0] {
            out.extend_from_slice(&n.to_be_bytes());
        }
        out.extend(tree);
        out.extend(names);
        out
    }

    #[test]
    fn dtb_bootarg_patch_appends_strikes_and_safe_mode() {
        for version in [16, 17] {
            let input = firmware_tree(true, version);
            let normalized = readable_dtb(&input).unwrap();
            assert_eq!(
                DtbView::parse(&normalized).unwrap().chosen_initrd(),
                Some((FALLBACK_RAMDISK_PA, FALLBACK_RAMDISK_PA + 4096))
            );
            let out = patch_stage2_dtb(&input, 2, true).unwrap();
            let dtb = DtbView::parse(&out).unwrap();
            assert_eq!(
                dtb.chosen_bootargs(),
                Some("quiet label=\"a  b\" mkp_strikes=2 mkp_safe=1")
            );
            assert_eq!(dtb.chosen_initrd(), None);
            let chosen = dtb.top_level("chosen").unwrap();
            for prop in ["linux,initrd-start", "linux,initrd-end"] {
                assert!(chosen.prop(prop).is_none());
            }
            assert_eq!(
                dtb.find_node(|n| n.name == "child")
                    .unwrap()
                    .prop("linux,initrd-end")
                    .unwrap()
                    .as_u32(),
                Some(7)
            );
            assert_eq!(
                dtb.top_level("serial").unwrap().prop("bootargs").unwrap().as_str(),
                Some("sibling")
            );
            assert!(dtb.machine_is("rockchip,rk3399"));
            assert_eq!(
                dtb.reserved_regions().as_slice(),
                &[DtbMemRegion {
                    base: 0x34000,
                    size: 4096
                }]
            );
            assert_eq!(word(&out, 28), Some(7));
            let out = patch_stage2_dtb(&out, 3, false).unwrap();
            assert_eq!(
                DtbView::parse(&out).unwrap().chosen_bootargs(),
                Some("quiet label=\"a  b\" mkp_strikes=3")
            );
            let out = patch_stage2_dtb(&firmware_tree(false, version), 1, false).unwrap();
            assert_eq!(DtbView::parse(&out).unwrap().chosen_bootargs(), Some("mkp_strikes=1"));
            let mut bad = input;
            bad[16..20].copy_from_slice(&72u32.to_be_bytes());
            assert!(
                patch_stage2_dtb(&bad, 1, false).is_none(),
                "reservations must not overlap the structure"
            );
        }
    }

    struct Panel {
        bytes: VecDeque<u8>,
        stuck: bool,
    }
    impl MockDevice for Panel {
        fn read(&mut self, _: &mut MockRegs, addr: u64) -> Option<u32> {
            match addr - UART0_BASE {
                LSR => Some(u32::from(self.stuck || !self.bytes.is_empty()) * LSR_DR),
                RBR_THR_DLL => Some(self.bytes.pop_front().unwrap_or(0) as u32),
                _ => None,
            }
        }
    }

    #[test]
    fn front_panel_escape_frame_triggers_revert() {
        let default = frame(0, Key::Default as u8);
        let mut bad = default;
        bad[3] ^= 1;
        for (frame, expected, stuck) in [
            (default, true, false),
            (frame(0, Key::Auto as u8), false, false),
            (bad, false, true),
        ] {
            let io = MockMmio::with_device(Panel {
                bytes: frame[2..].iter().copied().collect(),
                stuck,
            });
            let mut uart = Uart::new(&io, UART0_BASE);
            for &b in &frame[..2] {
                uart.rx.push(b);
            }
            assert_eq!(poll_front_panel_escape(&mut uart, &&io, 200), expected);
            assert_eq!(bytes_contain_default_escape(&frame), expected);
            if expected {
                assert!(io.now_us() < 200);
            } else {
                assert!((200..=201).contains(&io.now_us()));
            }
        }
        let partial = [0xfa, 0xff];
        assert!(
            bytes_contain_default_escape(&[&partial[..], &default].concat()),
            "resync after noise"
        );
    }

    #[test]
    fn stage2_slot_selection_avoids_stage1_dtb_and_ramdisk() {
        let banks = [DtbMemRegion { base: 0, size: 2 << 30 }];
        let mut excluded = [
            stage1_rx_range(0x0028_0000, 512 << 10).unwrap(),
            (0x4023_8000, 0x4025_0000),
            (FALLBACK_RAMDISK_PA, FALLBACK_RAMDISK_PA + (3 << 20)),
            (TRUSTZONE_BASE, TRUSTZONE_END),
        ];
        assert_eq!(excluded[0], (0x0020_0000, 0x0040_0000));
        assert_eq!(select_stage2_load_pa(8 << 20, &excluded), Some(0x4420_0000));
        excluded[0] = stage1_rx_range(0x4420_0000, 512 << 10).unwrap();
        assert_eq!(select_stage2_load_pa(8 << 20, &excluded), Some(0x4820_0000));
        let dtb_pa = select_patched_dtb_pa(96 << 10, &banks, &excluded).unwrap();
        assert_eq!(dtb_pa, PATCHED_DTB_PA);
        assert!(KEXEC_SLOTS
            .iter()
            .all(|&s| !overlaps((dtb_pa, dtb_pa + (96 << 10)), (s, s + KEXEC_MAX_BYTES as u64))));
        assert_eq!(stage1_rx_range(0x443f_f000, 8192), Some((0x4420_0000, 0x4460_0000)));
        assert_eq!(
            select_stage2_load_pa(4097, &[(0x4420_1fff, 0x4420_2000)]),
            Some(0x4820_0000)
        );
        assert_eq!(select_stage2_load_pa(STAGE2_MAX_BYTES + 1, &[]), None);
        assert_eq!(select_stage2_load_pa(0, &[]), None);
        let bank = [DtbMemRegion {
            base: 0x0b00_0000,
            size: 16 << 20,
        }];
        let rx = stage1_rx_range(0x0b1f_f000, 8192).unwrap();
        assert_eq!(select_patched_dtb_pa(4096, &bank, &[rx]), Some(rx.1));
        assert!(!range_in_ram_outside_tz(TRUSTZONE_BASE - 1, 2, &banks));
        assert!(!range_in_ram_outside_tz(u64::MAX, 4096, &banks));
        assert!(range_in_ram_outside_tz(TRUSTZONE_END, 4096, &banks));
        let split_banks = [
            DtbMemRegion {
                base: 0x4420_0000,
                size: 4096,
            },
            DtbMemRegion {
                base: 0x4820_0000,
                size: 8192,
            },
        ];
        let mut occupied = Vec::new();
        assert_eq!(stage2_slot_in_ram(80, &split_banks, &mut occupied), Some(0x4420_0000));
        assert_eq!(stage2_slot_in_ram(8192, &split_banks, &mut occupied), Some(0x4820_0000));
        let high_bank = [DtbMemRegion {
            base: KEXEC_SLOTS[0],
            size: 64 << 20,
        }];
        assert_eq!(
            select_patched_dtb_pa(4, &high_bank, &[]),
            Some(KEXEC_SLOTS[0] + KEXEC_MAX_BYTES as u64)
        );
    }

    #[test]
    fn mkplz4_probe_bounds_exact_payload_before_android_padding() {
        use makepad_os_core::{lz4_boot::*, ota::Sha256};
        let raw = b"factory image";
        let mut prefix = [0; MKPLZ4_HEADER_LEN];
        Lz4BootHeader {
            version: MKPLZ4_VERSION,
            flags: MKPLZ4_FLAG_SHA256 | MKPLZ4_FLAG_BLOCK_CRC,
            uncompressed_len: raw.len() as u64,
            block_size: MKPLZ4_MIN_BLOCK_SIZE,
            block_count: 1,
            payload_sha256: Sha256::digest(raw),
        }
        .write_to(&mut prefix);
        let mut bytes = prefix.to_vec();
        let entry = encode_block_entry(
            MKPLZ4_COMP_RAW_BIT | raw.len() as u32,
            raw.len() as u32,
            crc32_ieee(raw),
        );
        bytes.extend(entry);
        assert_eq!(mkplz4_table_end(&prefix), Some(bytes.len()));
        let len = mkplz4_container_len(&bytes).unwrap();
        bytes.extend(raw);
        assert_eq!(bytes.len(), len);
        bytes.resize(len.next_multiple_of(4), 0);
        let mut out = [0; 13];
        assert!(decompress_image(&bytes[..len], &mut out, STAGE2_MAX_BYTES).is_ok());
        assert_eq!(&out, raw);
        assert!(mkplz4_container_len(&bytes[..MKPLZ4_HEADER_LEN]).is_none());
        bytes[MKPLZ4_HEADER_LEN..MKPLZ4_HEADER_LEN + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            mkplz4_container_len(&bytes).is_none(),
            "large table entry exceeds the probe bound"
        );
        prefix[28] ^= 1;
        assert!(
            mkplz4_table_end(&prefix).is_none(),
            "count must be CRC-checked before probing the table"
        );
    }
}
