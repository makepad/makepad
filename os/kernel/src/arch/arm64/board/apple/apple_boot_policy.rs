//! What a Stage-2 kernel starts once A/B slot selection has run: the stored resident, one
//! more try of a refused slot handoff, or the recovery console. Pure, so host tests cover it.
#![forbid(unsafe_code)]

use alloc::{vec, vec::Vec};
use makepad_os_core::jit_identity::{MKP_JIT_ID_MAGIC, MKP_JIT_ID_VERSION};
use makepad_os_core::lz4_boot::{self, BlockEntry, Lz4BootHeader, MKPLZ4_HEADER_LEN};
use makepad_os_core::ota::MAX_JIT_IMAGE_BYTES;

/// The kernel the A/B selection asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotHandoff {
    /// This one, or no slot asked for another.
    Here,
    /// Another slot's kernel, whose handoff this kernel could not make.
    Refused,
}

/// What the stored `/sys/makepad-jit.elf` asks of this kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resident {
    Missing,
    /// Its descriptor names this kernel's PAL version.
    Fits,
    /// No readable descriptor: the image's own entry check decides.
    Unchecked,
    /// It names another PAL version, so it would exit at entry.
    Needs(u32),
}

impl Resident {
    /// From the descriptor's PAL version, if the image has one.
    pub fn of(pal: Option<u32>, kernel_pal: u32) -> Self {
        match pal {
            Some(pal) if pal == kernel_pal => Self::Fits,
            Some(pal) => Self::Needs(pal),
            None => Self::Unchecked,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootAction {
    /// Start the resident on this kernel.
    Launch,
    /// Record the retry, then restart: a cold boot may complete the handoff.
    Restart,
    /// Stay in the recovery console, reachable over USB-C and Ethernet.
    Recover(Recovery),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    NoResident,
    /// A pending trial that only its own kernel can confirm.
    Trial,
    /// The resident needs this PAL version.
    Pal(u32),
}

impl Recovery {
    /// Whether this boot stays in recovery. A trial does not: the watchdog boots it again, each
    /// boot spends one of its tries, and the last one rolls it back.
    pub fn holds(self) -> bool {
        self != Self::Trial
    }
}

/// `retried`: a restart has already retried this refused handoff.
pub fn boot_action(handoff: SlotHandoff, resident: Resident, trial: bool, retried: bool) -> BootAction {
    let recovery = match resident {
        _ if trial => Recovery::Trial,
        Resident::Missing => return BootAction::Recover(Recovery::NoResident),
        Resident::Needs(pal) => Recovery::Pal(pal),
        Resident::Fits | Resident::Unchecked => return BootAction::Launch,
    };
    // The selected kernel may confirm the trial or run the resident: one more cold start for its handoff.
    if handoff == SlotHandoff::Refused && !retried { BootAction::Restart } else { BootAction::Recover(recovery) }
}

type Read<'a> = &'a mut dyn FnMut(usize, &mut [u8]) -> bool;

const SHDR_LEN: usize = 64;
const DESCRIPTOR: &[u8] = b"mkp_jit_id\0";
const MAX_SECTION_NAMES: u64 = 64 << 10;

/// The PAL version in the stored resident's `MKPJID01` descriptor, `None` if it has none.
/// `read` copies stored bytes from an offset. A packed (`MKPLZ401`) value is decoded only in
/// the blocks that hold the ELF header, the section table, its names and the descriptor.
pub fn resident_pal(stored_len: usize, read: &mut dyn FnMut(usize, &mut [u8]) -> bool) -> Result<Option<u32>, &'static str> {
    let mut image = Image::open(stored_len, read)?;
    let mut ehdr = [0; 64];
    image.read(0, &mut ehdr)?;
    if !ehdr.starts_with(b"\x7fELF\x02\x01") { return Err("not a little-endian ELF64 image"); }
    let (shoff, count, names_at) = (word(&ehdr, 40) as usize, half(&ehdr, 60), half(&ehdr, 62));
    if shoff == 0 || count == 0 { return Ok(None); }
    if half(&ehdr, 58) != SHDR_LEN || names_at >= count { return Err("invalid ELF section table"); }
    let mut table = vec![0; count * SHDR_LEN];
    image.read(shoff, &mut table)?;
    let names_hdr = &table[names_at * SHDR_LEN..][..SHDR_LEN];
    if word(names_hdr, 32) > MAX_SECTION_NAMES { return Err("oversized ELF section names"); }
    let mut names = vec![0; word(names_hdr, 32) as usize];
    image.read(word(names_hdr, 24) as usize, &mut names)?;
    let named = |h: &&[u8]| names.get(u32_at(h, 0) as usize..).is_some_and(|n| n.starts_with(DESCRIPTOR));
    let Some(desc) = table.chunks_exact(SHDR_LEN).find(named) else { return Ok(None) };
    let mut head = [0; 16];
    if word(desc, 32) < head.len() as u64 { return Err("short MKPJID01 descriptor"); }
    image.read(word(desc, 24) as usize, &mut head)?;
    if head[..8] != MKP_JIT_ID_MAGIC || u32_at(&head, 8) != MKP_JIT_ID_VERSION { return Err("unknown MKPJID01 descriptor"); }
    Ok(Some(u32_at(&head, 12)))
}

/// The resident's ELF bytes, read through the stored value.
struct Image<'a> {
    read: Read<'a>,
    len: usize,
    /// The header and block table of a packed value.
    packed: Option<(Lz4BootHeader, Vec<u8>)>,
    /// The last block decoded: the section table and its names usually share one.
    block: Option<(u32, Vec<u8>)>,
}

impl<'a> Image<'a> {
    fn open(stored_len: usize, read: Read<'a>) -> Result<Self, &'static str> {
        let mut head = [0; MKPLZ4_HEADER_LEN];
        let n = head.len().min(stored_len);
        fetch(read, 0, &mut head[..n])?;
        if !lz4_boot::is_mkplz4(&head[..n]) { return Ok(Self { read, len: stored_len, packed: None, block: None }); }
        let prefix = lz4_boot::prefix_len(&head[..n], MAX_JIT_IMAGE_BYTES).map_err(|_| "invalid MKPLZ401 header")?;
        if prefix > stored_len { return Err("truncated MKPLZ401 block table"); }
        let mut table = vec![0; prefix];
        table[..MKPLZ4_HEADER_LEN].copy_from_slice(&head);
        fetch(read, MKPLZ4_HEADER_LEN, &mut table[MKPLZ4_HEADER_LEN..])?;
        let hdr = lz4_boot::parse_header_prefix(&table, stored_len, MAX_JIT_IMAGE_BYTES).map_err(|_| "invalid MKPLZ401 header")?;
        Ok(Self { read, len: hdr.uncompressed_len as usize, packed: Some((hdr, table)), block: None })
    }

    fn read(&mut self, off: usize, out: &mut [u8]) -> Result<(), &'static str> {
        let end = off.checked_add(out.len()).filter(|&end| end <= self.len).ok_or("read past the ELF image")?;
        let Some((hdr, table)) = &self.packed else { return fetch(self.read, off, out) };
        let mut at = off;
        while at < end {
            let e = lz4_boot::blocks(table, hdr).nth(at / hdr.block_size as usize).ok_or("short MKPLZ401 block table")?;
            let raw = match self.block.take() {
                Some((index, raw)) if index == e.index => raw,
                _ => {
                    let mut packed = vec![0; e.comp_len];
                    fetch(self.read, e.comp_off, &mut packed)?;
                    let mut raw = vec![0; e.raw_len];
                    lz4_boot::decode_block(&BlockEntry { comp_off: 0, ..e }, &packed, &mut raw).map_err(|_| "corrupt MKPLZ401 block")?;
                    raw
                }
            };
            let n = (end - at).min(e.raw_off + e.raw_len - at);
            out[at - off..][..n].copy_from_slice(&raw[at - e.raw_off..][..n]);
            self.block = Some((e.index, raw));
            at += n;
        }
        Ok(())
    }
}

fn fetch(read: Read<'_>, off: usize, out: &mut [u8]) -> Result<(), &'static str> {
    if read(off, out) { Ok(()) } else { Err("store read failed") }
}

fn half(b: &[u8], at: usize) -> usize { usize::from(u16::from_le_bytes([b[at], b[at + 1]])) }
fn u32_at(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }
fn word(b: &[u8], at: usize) -> u64 { u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) }

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::lz4_boot::{crc32_ieee, encode_block_entry, MKPLZ4_BLOCK_ENTRY_LEN, MKPLZ4_COMP_RAW_BIT, MKPLZ4_FLAG_BLOCK_CRC, MKPLZ4_FLAG_SHA256, MKPLZ4_MIN_BLOCK_SIZE, MKPLZ4_VERSION};
    use BootAction::*;
    use SlotHandoff::*;

    #[test]
    fn refused_handoff_restarts_once_then_holds_when_the_resident_needs_another_pal() {
        assert_eq!(boot_action(Refused, Resident::Needs(22), false, false), Restart);
        let held = boot_action(Refused, Resident::Needs(22), false, true);
        assert_eq!(held, Recover(Recovery::Pal(22)));
        assert!(matches!(held, Recover(r) if r.holds()));
        // The selected kernel is running: a restart cannot change what it provides.
        assert_eq!(boot_action(Here, Resident::Needs(23), false, false), Recover(Recovery::Pal(23)));
    }

    #[test]
    fn refused_handoff_launches_a_resident_this_kernel_runs() {
        for resident in [Resident::Fits, Resident::Unchecked] {
            for handoff in [Here, Refused] {
                assert_eq!(boot_action(handoff, resident, false, false), Launch);
            }
        }
    }

    #[test]
    fn unresolved_trial_retries_its_handoff_once_then_leaves_it_to_the_watchdog() {
        assert_eq!(boot_action(Refused, Resident::Fits, true, false), Restart);
        assert_eq!(boot_action(Refused, Resident::Fits, true, true), Recover(Recovery::Trial));
        assert_eq!(boot_action(Here, Resident::Missing, true, false), Recover(Recovery::Trial));
        assert!(!Recovery::Trial.holds());
    }

    #[test]
    fn a_missing_resident_holds_without_a_restart() {
        assert_eq!(boot_action(Refused, Resident::Missing, false, false), Recover(Recovery::NoResident));
        assert!(Recovery::NoResident.holds());
    }

    #[test]
    fn resident_fits_only_its_own_pal_version() {
        assert_eq!(Resident::of(Some(22), 22), Resident::Fits);
        assert_eq!(Resident::of(Some(22), 14), Resident::Needs(22));
        assert_eq!(Resident::of(None, 22), Resident::Unchecked);
    }

    const BLOCK: usize = MKPLZ4_MIN_BLOCK_SIZE as usize;

    /// A 6-block ELF: descriptor in block 1, section names and table in block 4.
    fn elf(descriptor: Option<&[u8]>) -> Vec<u8> {
        let mut image = vec![0u8; 6 * BLOCK - 100];
        let (desc_at, names_at, table_at) = (BLOCK + 40, 4 * BLOCK + 8, 4 * BLOCK + 64);
        let names = b"\0.shstrtab\0mkp_jit_id\0";
        image[names_at..][..names.len()].copy_from_slice(names);
        let mut sections = vec![[0u8; SHDR_LEN]; 2];
        let set = |s: &mut [u8; SHDR_LEN], name: u32, off: usize, len: usize| {
            s[..4].copy_from_slice(&name.to_le_bytes());
            s[24..32].copy_from_slice(&(off as u64).to_le_bytes());
            s[32..40].copy_from_slice(&(len as u64).to_le_bytes());
        };
        set(&mut sections[1], 1, names_at, names.len());
        if let Some(d) = descriptor {
            image[desc_at..][..d.len()].copy_from_slice(d);
            sections.push([0; SHDR_LEN]);
            set(&mut sections[2], 11, desc_at, 160);
        }
        image[table_at..][..sections.len() * SHDR_LEN].copy_from_slice(sections.concat().as_slice());
        image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        image[40..48].copy_from_slice(&(table_at as u64).to_le_bytes());
        image[58..60].copy_from_slice(&(SHDR_LEN as u16).to_le_bytes());
        image[60..62].copy_from_slice(&(sections.len() as u16).to_le_bytes());
        image[62..64].copy_from_slice(&1u16.to_le_bytes());
        image
    }

    fn descriptor(pal: u32) -> Vec<u8> {
        let mut d = MKP_JIT_ID_MAGIC.to_vec();
        d.extend(MKP_JIT_ID_VERSION.to_le_bytes());
        d.extend(pal.to_le_bytes());
        d
    }

    /// `MKPLZ401` with stored (raw) blocks: the reader's path is the same as for LZ4 blocks.
    fn pack(raw: &[u8]) -> Vec<u8> {
        let count = raw.len().div_ceil(BLOCK);
        let mut head = [0; MKPLZ4_HEADER_LEN];
        Lz4BootHeader {
            version: MKPLZ4_VERSION, flags: MKPLZ4_FLAG_SHA256 | MKPLZ4_FLAG_BLOCK_CRC, uncompressed_len: raw.len() as u64,
            block_size: BLOCK as u32, block_count: count as u32, payload_sha256: [0; 32],
        }.write_to(&mut head);
        let mut out = head.to_vec();
        for b in raw.chunks(BLOCK) {
            out.extend(encode_block_entry(b.len() as u32 | MKPLZ4_COMP_RAW_BIT, b.len() as u32, crc32_ieee(b)));
        }
        out.extend(raw);
        out
    }

    /// Reads `stored`, recording which bytes were fetched.
    fn pal_of(stored: &[u8], fetched: &mut Vec<(usize, usize)>) -> Result<Option<u32>, &'static str> {
        resident_pal(stored.len(), &mut |off: usize, out: &mut [u8]| {
            fetched.push((off, out.len()));
            stored.get(off..off + out.len()).map(|b| out.copy_from_slice(b)).is_some()
        })
    }

    #[test]
    fn resident_pal_reads_the_descriptor_of_a_plain_or_packed_image() {
        let plain = elf(Some(&descriptor(22)));
        assert_eq!(pal_of(&plain, &mut Vec::new()), Ok(Some(22)));
        let packed = pack(&plain);
        let mut fetched = Vec::new();
        assert_eq!(pal_of(&packed, &mut fetched), Ok(Some(22)));
        // Only blocks 0 (ELF header), 4 (names and table) and 1 (descriptor) are fetched.
        let data = MKPLZ4_HEADER_LEN + 6 * MKPLZ4_BLOCK_ENTRY_LEN;
        let blocks: Vec<usize> = fetched.iter().filter(|f| f.0 >= data).map(|f| (f.0 - data) / BLOCK).collect();
        assert_eq!(blocks, [0, 4, 1]);
    }

    #[test]
    fn resident_pal_is_none_without_a_descriptor_and_refuses_damage() {
        assert_eq!(pal_of(&elf(None), &mut Vec::new()), Ok(None));
        let mut no_table = elf(None);
        no_table[40..48].fill(0);
        assert_eq!(pal_of(&no_table, &mut Vec::new()), Ok(None));
        let mut wrong = descriptor(22);
        wrong[7] = b'2';
        assert!(pal_of(&elf(Some(&wrong)), &mut Vec::new()).is_err());
        // A flipped byte beside the descriptor fails block 1's CRC.
        let mut corrupt = pack(&elf(Some(&descriptor(22))));
        corrupt[MKPLZ4_HEADER_LEN + 6 * MKPLZ4_BLOCK_ENTRY_LEN + BLOCK + 8] ^= 1;
        assert_eq!(pal_of(&corrupt, &mut Vec::new()), Err("corrupt MKPLZ401 block"));
        assert!(pal_of(b"not an image", &mut Vec::new()).is_err());
    }
}
