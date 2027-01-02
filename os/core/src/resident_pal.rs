//! The interface versions a stored resident image names, read without unpacking or loading the
//! image: a boot decides with them whether to start the resident, and an update whether to accept it.
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use crate::jit_identity::{COMPAT_SECTION, MKP_JIT_ID_MAGIC, MKP_JIT_ID_VERSION};
use crate::lz4_boot::{self, BlockEntry, Lz4BootHeader, MKPLZ4_HEADER_LEN};
use crate::ota::MAX_JIT_IMAGE_BYTES;
use crate::self_update::CompatTuple;

type Read<'a> = &'a mut dyn FnMut(usize, &mut [u8]) -> bool;

const SHDR_LEN: usize = 64;
const SHT_NOBITS: u32 = 8;
const MAX_SECTION_NAMES: u64 = 64 << 10;
const PAST_END: &str = "read past the ELF image";

/// The PAL version in the stored resident's `MKPJID01` descriptor, `None` if it has none.
/// `read` copies stored bytes from an offset. A packed (`MKPLZ401`) value is decoded only in
/// the blocks that hold the ELF header, the section table, its names and the descriptor.
pub fn resident_pal(stored_len: usize, read: &mut dyn FnMut(usize, &mut [u8]) -> bool) -> Result<Option<u32>, &'static str> {
    let mut image = Image::open(stored_len, read)?;
    let Some((at, len)) = image.section("mkp_jit_id")? else { return Ok(None) };
    let mut head = [0; 16];
    if len < head.len() { return Err("short MKPJID01 descriptor"); }
    image.read(at, &mut head)?;
    if head[..8] != MKP_JIT_ID_MAGIC || u32_at(&head, 8) != MKP_JIT_ID_VERSION { return Err("unknown MKPJID01 descriptor"); }
    Ok(Some(u32_at(&head, 12)))
}

/// The interfaces a stored resident was built against, read like [`resident_pal`]: `None` for one
/// built before it said.
pub fn resident_compat(stored_len: usize, read: &mut dyn FnMut(usize, &mut [u8]) -> bool) -> Result<Option<CompatTuple>, &'static str> {
    let mut image = Image::open(stored_len, read)?;
    let Some((at, len)) = image.section(COMPAT_SECTION)? else { return Ok(None) };
    let mut data = [0; CompatTuple::SECTION_SIZE];
    if len != data.len() { return Err("the image's mkp_jit_compat section has the wrong size"); }
    image.read(at, &mut data)?;
    CompatTuple::from_section(&data).map(Some).ok_or("the image's mkp_jit_compat section is corrupt")
}

/// The ELF machine a stored resident was built for, read like [`resident_pal`].
pub fn resident_machine(stored_len: usize, read: &mut dyn FnMut(usize, &mut [u8]) -> bool) -> Result<u16, &'static str> {
    let ehdr = Image::open(stored_len, read)?.elf_header()?;
    Ok(half(&ehdr, 18) as u16)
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
        let mut table = zeroed(prefix)?;
        table[..MKPLZ4_HEADER_LEN].copy_from_slice(&head);
        fetch(read, MKPLZ4_HEADER_LEN, &mut table[MKPLZ4_HEADER_LEN..])?;
        let hdr = lz4_boot::parse_header_prefix(&table, stored_len, MAX_JIT_IMAGE_BYTES).map_err(|_| "invalid MKPLZ401 header")?;
        Ok(Self { read, len: hdr.uncompressed_len as usize, packed: Some((hdr, table)), block: None })
    }

    fn elf_header(&mut self) -> Result<[u8; 64], &'static str> {
        let mut ehdr = [0; 64];
        self.read(0, &mut ehdr)?;
        if ehdr.starts_with(b"\x7fELF\x02\x01") { Ok(ehdr) } else { Err("not a little-endian ELF64 image") }
    }

    /// The file offset and length of the section `name`, inside the file. None: no such section, or
    /// no table.
    fn section(&mut self, name: &str) -> Result<Option<(usize, usize)>, &'static str> {
        let ehdr = self.elf_header()?;
        let (shoff, count, names_at) = (word(&ehdr, 40), half(&ehdr, 60), half(&ehdr, 62));
        if shoff == 0 || count == 0 { return Ok(None); }
        if half(&ehdr, 58) != SHDR_LEN || names_at >= count { return Err("invalid ELF section table"); }
        let table = self.bytes(shoff, (count * SHDR_LEN) as u64)?;
        let names_hdr = &table[names_at * SHDR_LEN..][..SHDR_LEN];
        if word(names_hdr, 32) > MAX_SECTION_NAMES { return Err("oversized ELF section names"); }
        let (at, len) = self.extent(names_hdr)?;
        let names = self.bytes(at as u64, len as u64)?;
        let named = |h: &&[u8]| names.get(u32_at(h, 0) as usize..)
            .is_some_and(|n| n.strip_prefix(name.as_bytes()).is_some_and(|rest| rest.first() == Some(&0)));
        table.chunks_exact(SHDR_LEN).find(named).map(|h| self.extent(h)).transpose()
    }

    /// Where the file has the contents of the section `header`.
    fn extent(&self, header: &[u8]) -> Result<(usize, usize), &'static str> {
        if u32_at(header, 4) == SHT_NOBITS { return Err("an ELF section without contents"); }
        self.range(word(header, 24), word(header, 32))
    }

    fn range(&self, off: u64, len: u64) -> Result<(usize, usize), &'static str> {
        let (Ok(off), Ok(len)) = (usize::try_from(off), usize::try_from(len)) else { return Err(PAST_END) };
        if off.checked_add(len).is_some_and(|end| end <= self.len) { Ok((off, len)) } else { Err(PAST_END) }
    }

    /// `len` bytes at `off`, with memory taken only for bytes the file has.
    fn bytes(&mut self, off: u64, len: u64) -> Result<Vec<u8>, &'static str> {
        let (off, len) = self.range(off, len)?;
        let mut out = zeroed(len)?;
        self.read(off, &mut out)?;
        Ok(out)
    }

    fn read(&mut self, off: usize, out: &mut [u8]) -> Result<(), &'static str> {
        let end = off.checked_add(out.len()).filter(|&end| end <= self.len).ok_or(PAST_END)?;
        let Some((hdr, table)) = &self.packed else { return fetch(self.read, off, out) };
        let mut at = off;
        while at < end {
            let e = lz4_boot::blocks(table, hdr).nth(at / hdr.block_size as usize).ok_or("short MKPLZ401 block table")?;
            let raw = match self.block.take() {
                Some((index, raw)) if index == e.index => raw,
                _ => {
                    let mut packed = zeroed(e.comp_len)?;
                    fetch(self.read, e.comp_off, &mut packed)?;
                    let mut raw = zeroed(e.raw_len)?;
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

/// A kernel reads images with this: it must not end where memory does.
fn zeroed(len: usize) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    out.try_reserve_exact(len).map_err(|_| "no memory to read the ELF image")?;
    out.resize(len, 0);
    Ok(out)
}

fn half(b: &[u8], at: usize) -> usize { usize::from(u16::from_le_bytes([b[at], b[at + 1]])) }
fn u32_at(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }
fn word(b: &[u8], at: usize) -> u64 { u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) }

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use crate::lz4_boot::{crc32_ieee, encode_block_entry, MKPLZ4_BLOCK_ENTRY_LEN, MKPLZ4_COMP_RAW_BIT, MKPLZ4_FLAG_BLOCK_CRC, MKPLZ4_FLAG_SHA256, MKPLZ4_MIN_BLOCK_SIZE, MKPLZ4_VERSION};

    const BLOCK: usize = MKPLZ4_MIN_BLOCK_SIZE as usize;

    /// A 6-block ELF: descriptor in block 1, section names and table in block 4.
    fn elf(descriptor: Option<&[u8]>) -> Vec<u8> { elf_with(b"mkp_jit_id", descriptor) }

    /// `elf` with `data` in the section `name`.
    fn elf_with(name: &[u8], data: Option<&[u8]>) -> Vec<u8> {
        let mut image = vec![0u8; 6 * BLOCK - 100];
        let (desc_at, names_at, table_at) = (BLOCK + 40, 4 * BLOCK + 8, 4 * BLOCK + 64);
        let names = [b"\0.shstrtab\0", name, b"\0"].concat();
        image[names_at..][..names.len()].copy_from_slice(&names);
        let mut sections = vec![[0u8; SHDR_LEN]; 2];
        let set = |s: &mut [u8; SHDR_LEN], name: u32, off: usize, len: usize| {
            s[..4].copy_from_slice(&name.to_le_bytes());
            s[24..32].copy_from_slice(&(off as u64).to_le_bytes());
            s[32..40].copy_from_slice(&(len as u64).to_le_bytes());
        };
        set(&mut sections[1], 1, names_at, names.len());
        if let Some(d) = data {
            image[desc_at..][..d.len()].copy_from_slice(d);
            sections.push([0; SHDR_LEN]);
            set(&mut sections[2], 11, desc_at, d.len());
        }
        image[table_at..][..sections.len() * SHDR_LEN].copy_from_slice(sections.concat().as_slice());
        image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        image[18] = 0xB7; // EM_AARCH64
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
        for stored in [&plain, &packed] {
            let machine = resident_machine(stored.len(), &mut |off, out| { out.copy_from_slice(&stored[off..][..out.len()]); true });
            assert_eq!(machine, Ok(0xB7));
        }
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

    #[test]
    fn sections_outside_the_file_or_without_contents_are_refused() {
        // A header alone that claims the largest table: refused before anything more is read.
        let mut truncated = elf(None)[..64].to_vec();
        truncated[40..48].copy_from_slice(&64u64.to_le_bytes());
        truncated[60..62].copy_from_slice(&u16::MAX.to_le_bytes());
        let mut fetched = Vec::new();
        assert_eq!(pal_of(&truncated, &mut fetched), Err(PAST_END));
        assert!(fetched.iter().all(|&(off, len)| off + len <= 64), "{fetched:?}");
        truncated[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(pal_of(&truncated, &mut Vec::new()), Err(PAST_END));

        let good = elf(Some(&descriptor(22)));
        let header = |index: usize| 4 * BLOCK + 64 + index * SHDR_LEN;
        let with = |at: usize, bytes: &[u8]| { let mut bad = good.clone(); bad[at..][..bytes.len()].copy_from_slice(bytes); bad };
        // The names (1) and the descriptor (2).
        for index in [1, 2] {
            let nobits = with(header(index) + 4, &SHT_NOBITS.to_le_bytes());
            assert_eq!(pal_of(&nobits, &mut Vec::new()), Err("an ELF section without contents"), "section {index}");
            for off in [good.len() as u64 - 8, good.len() as u64 + 1, u64::MAX - 4, u64::MAX] {
                let past = with(header(index) + 24, &off.to_le_bytes());
                for stored in [&past, &pack(&past)] {
                    assert_eq!(pal_of(stored, &mut Vec::new()), Err(PAST_END), "section {index} at {off:#x}");
                }
            }
        }
        assert_eq!(pal_of(&with(header(2) + 32, &u64::MAX.to_le_bytes()), &mut Vec::new()), Err(PAST_END));
    }

    #[test]
    fn a_kernel_starts_only_a_resident_of_its_interfaces() {
        use crate::self_update::{Interface, KernelInterfaces, StageReject};
        let own = KernelInterfaces::OWN.newest;
        let admit = |stored: &[u8]| KernelInterfaces::OWN.admit_image(stored.len(), &mut |off, out| {
            stored.get(off..off + out.len()).map(|b| out.copy_from_slice(b)).is_some()
        });
        let with = |tuple: CompatTuple| elf_with(COMPAT_SECTION.as_bytes(), Some(&tuple.to_section()));
        let mut stripped = elf(None);
        stripped[40..48].fill(0);
        for legacy in [elf(None), elf(Some(&descriptor(1))), pack(&elf(None)), stripped] {
            assert_eq!(admit(&legacy), Ok(()), "built before images named their interfaces");
        }
        assert_eq!((admit(&with(own)), admit(&pack(&with(own)))), (Ok(()), Ok(())));
        assert_eq!(admit(&with(CompatTuple { hv_version: 0, ..own })), Ok(()), "it runs no VMs");
        let newer = with(CompatTuple { pal_version: own.pal_version + 1, ..own });
        for stored in [&newer, &pack(&newer)] {
            assert!(matches!(admit(stored), Err(StageReject::Incompatible(e))
                if (e.interface, e.newest, e.needed) == (Interface::Pal, own.pal_version, own.pal_version + 1)));
        }
        assert!(matches!(admit(&with(CompatTuple { hv_version: own.hv_version + 1, ..own })),
            Err(StageReject::Incompatible(e)) if e.interface == Interface::Hypervisor));
        let (mut magic, short) = (own.to_section(), &own.to_section()[..20]);
        magic[0] ^= 1;
        for corrupt in [&magic[..], short, &CompatTuple::default().to_section()] {
            assert!(matches!(admit(&elf_with(COMPAT_SECTION.as_bytes(), Some(corrupt))), Err(StageReject::BadResident(_))), "{corrupt:?}");
        }
        assert_eq!(CompatTuple::of_resident(&newer).unwrap().unwrap().pal_version, own.pal_version + 1);
    }
}
