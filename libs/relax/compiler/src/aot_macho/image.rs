//! A position-independent, single-architecture Mach-O image. The layout and
//! all addresses supplied by the linker are offsets from the Mach header.
#![forbid(unsafe_code)]

use relax_base::sha256::sha256;
use std::ops::Range;

const PAGE_SHIFT: u32 = 14;
const PAGE: usize = 1 << PAGE_SHIFT;
const BASE: u64 = 1 << 32; // __PAGEZERO
const STUB: usize = 12;
const LC_DYLD_CHAINED_FIXUPS: u32 = 0x80000034;
const LC_MAIN: u32 = 0x80000028;
const LC_UUID: u32 = 0x1b;
const LC_CODE_SIGNATURE: u32 = 0x1d;
const SG_READ_ONLY: u32 = 0x10;
const S_ZEROFILL: u32 = 1;

pub struct Layout {
    pub text: usize,
    pub data_const: usize,
    pub data: usize,
    text_len: usize,
    data_const_len: usize,
    data_len: usize,
    imports: Vec<String>,
}

impl Layout {
    /// Each import is a Mach-O symbol name (e.g. `_write`) in libSystem.
    pub fn new(text_len: usize, data_const_len: usize, data_len: usize, imports: &[String]) -> Result<Self, String> {
        if text_len < 4 || [text_len, data_const_len, data_len].iter().any(|&n| n > u32::MAX as usize) {
            return Err("invalid Mach-O section size".into());
        }
        if imports.len() > (1 << 24) {
            return Err("Mach-O bind ordinal exceeds 24 bits".into());
        }
        for name in imports {
            if !name.starts_with('_') || name.len() == 1 || name.contains('\0') {
                return Err(format!("invalid libSystem import {name:?}"));
            }
        }
        // Reserve room for the fixup command if data might need rebasing.
        // Measuring the commands keeps the layout independent of their sizes.
        let mut layout = Layout {
            text: 0, data_const: 0, data: 0, text_len, data_const_len, data_len, imports: imports.to_vec(),
        };
        let fixups = usize::from(data_len != 0 || layout.has_data_const());
        layout.text = layout.header(0, layout.linkedit_vm(), fixups, 0).0.len().next_multiple_of(16);
        layout.data_const = layout.stub(imports.len()).next_multiple_of(PAGE);
        layout.data = layout.got(imports.len()).next_multiple_of(PAGE);
        if layout.linkedit_vm() > u32::MAX as usize {
            return Err("Mach-O image offsets exceed 32 bits".into());
        }
        Ok(layout)
    }

    pub fn stub(&self, index: usize) -> usize {
        self.text + self.text_len.next_multiple_of(4) + index * STUB
    }

    fn got(&self, index: usize) -> usize {
        self.data_const + self.data_const_len.next_multiple_of(8) + index * 8
    }

    fn linkedit_vm(&self) -> usize {
        self.data + self.data_len.next_multiple_of(PAGE)
    }

    fn has_data_const(&self) -> bool {
        self.data_const_len != 0 || !self.imports.is_empty()
    }

    fn segment_count(&self) -> usize {
        3 + usize::from(self.has_data_const()) + usize::from(self.data_len != 0)
    }

    /// `entry` indexes `text`. Each rebase is a pair of image-relative
    /// offsets, the 8-byte pointer in either data section and its target.
    pub fn emit(&self, text: &[u8], data_const: &[u8], data: &[u8], entry: usize,
        rebases: &[(usize, usize)]) -> Result<Vec<u8>, String> {
        if text.len() != self.text_len || data_const.len() != self.data_const_len || data.len() != self.data_len {
            return Err("Mach-O layout does not match input".into());
        }
        if entry % 4 != 0 || entry > text.len() - 4 {
            return Err("invalid arm64 entry point".into());
        }
        // A rebase may point into zero-fill, but its chain word must be file-backed.
        let bss = !data.is_empty() && data.iter().all(|&b| b == 0) &&
            rebases.iter().all(|&(site, _)| site < self.data);
        let linkedit = if bss { self.data } else { self.linkedit_vm() };
        let mut out = vec![0; linkedit];
        out[self.text..self.text + text.len()].copy_from_slice(text);
        out[self.data_const..self.data_const + data_const.len()].copy_from_slice(data_const);
        if !bss {
            out[self.data..self.data + data.len()].copy_from_slice(data);
        }
        for i in 0..self.imports.len() {
            let at = self.stub(i);
            let slot = self.got(i);
            // adrp x16, slot@PAGE; ldr x16, [x16, slot@PAGEOFF]; br x16.
            // ADRP uses 4 KiB pages even on a 16 KiB VM.
            let delta = (slot >> 12) - (at >> 12);
            if delta >= (1 << 20) {
                return Err("Mach-O import stub exceeds ADRP 4 GiB page reach".into());
            }
            let delta = delta as u32;
            let adrp = 0x90000010 | ((delta & 3) << 29) | ((delta >> 2) << 5);
            let ldr = 0xf9400210 | ((slot as u32 & 4095) << 7);
            for (dst, insn) in out[at..at + STUB].chunks_exact_mut(4).zip([adrp, ldr, 0xd61f0200]) {
                dst.copy_from_slice(&insn.to_le_bytes());
            }
        }

        if !self.imports.is_empty() || !rebases.is_empty() {
            self.chain_fixups(&mut out, rebases)?;
        }
        let fixups_len = out.len() - linkedit;
        out.resize(out.len().next_multiple_of(16), 0);
        let signature = out.len();
        let signature_len = SUPER_BLOB + DIRECTORY + 32 * signature.div_ceil(PAGE);
        let size = signature + signature_len;
        if size > u32::MAX as usize {
            return Err("Mach-O signature offsets exceed 32 bits".into());
        }
        let (header, uuid) = self.header(entry, linkedit, fixups_len, signature_len);
        out[..header.len()].copy_from_slice(&header);
        // Hash the unsigned image with a zero UUID, then sign the final bytes.
        let mut digest = sha256(&out);
        digest[6] = (digest[6] & 0x0f) | 0x50;
        digest[8] = (digest[8] & 0x3f) | 0x80;
        out[uuid..uuid + 16].copy_from_slice(&digest[..16]);
        sign(&mut out, self.data_const);
        debug_assert_eq!(out.len(), size);
        Ok(out)
    }

    fn header(&self, entry: usize, linkedit: usize, fixups_len: usize, signature_len: usize) -> (Vec<u8>, usize) {
        let signature = linkedit + fixups_len.next_multiple_of(16);
        let ncmds = self.segment_count() as u32 + 6 + u32::from(fixups_len != 0);
        let mut out = Vec::new();
        // MH_MAGIC_64, CPU_TYPE_ARM64, MH_EXECUTE, MH_NOUNDEFS | DYLDLINK | TWOLEVEL | PIE.
        words(&mut out, &[0xfeedfacf, 0x0100000c, 0, 2, ncmds, 0, 0x200085, 0]);
        segment(&mut out, b"__PAGEZERO", 0..0, 0..0, 0, &[]);
        segment(&mut out, b"__TEXT", 0..self.data_const, 0..self.data_const, 5,
            &[(b"__text", self.text, self.stub(self.imports.len()) - self.text)]);
        if self.has_data_const() {
            let range = self.data_const..self.data;
            segment(&mut out, b"__DATA_CONST", range.clone(), range, 3,
                &[(b"__const", self.data_const, self.data_const_len), (b"__got", self.got(0), self.imports.len() * 8)]);
        }
        if self.data_len != 0 {
            let section: &[u8] = if linkedit == self.data { b"__bss" } else { b"__data" };
            segment(&mut out, b"__DATA", self.data..self.linkedit_vm(), self.data..linkedit, 3,
                &[(section, self.data, self.data_len)]);
        }
        let end = signature + signature_len;
        let vm = self.linkedit_vm();
        segment(&mut out, b"__LINKEDIT", vm..vm + (end - linkedit), linkedit..end, 1, &[]);
        if fixups_len != 0 {
            words(&mut out, &[LC_DYLD_CHAINED_FIXUPS, 16, linkedit as u32, fixups_len as u32]);
        }
        // LC_LOAD_DYLINKER, LC_BUILD_VERSION (macOS 12).
        words(&mut out, &[0x0e, 32, 12]);
        fixed(&mut out, b"/usr/lib/dyld", 20);
        words(&mut out, &[0x32, 24, 1, 0x000c0000, 0x000c0000, 0]);
        words(&mut out, &[LC_UUID, 24]);
        let uuid = out.len();
        out.resize(uuid + 16, 0);
        words(&mut out, &[LC_MAIN, 24, (self.text + entry) as u32, 0, 0, 0]);
        // LC_LOAD_DYLIB
        words(&mut out, &[0x0c, 56, 24, 0, 0x10000, 0x10000]);
        fixed(&mut out, b"/usr/lib/libSystem.B.dylib", 32);
        words(&mut out, &[LC_CODE_SIGNATURE, 16, signature as u32, signature_len as u32]);
        let commands = (out.len() - 32) as u32;
        out[20..24].copy_from_slice(&commands.to_le_bytes());
        (out, uuid)
    }

    fn chain_fixups(&self, out: &mut Vec<u8>, rebases: &[(usize, usize)]) -> Result<(), String> {
        let mut pointers = Vec::new();
        for &(site, target) in rebases {
            let fits = |base, len| site >= base && site.checked_add(8).is_some_and(|end| end <= base + len);
            if site % 4 != 0 || target > self.linkedit_vm() ||
                !(fits(self.data_const, self.data_const_len) || fits(self.data, self.data_len)) {
                return Err(format!("invalid Mach-O rebase at {site:#x} to {target:#x}"));
            }
            pointers.push((site, target as u64));
        }
        for i in 0..self.imports.len() {
            pointers.push((self.got(i), (1 << 63) | i as u64));
        }
        pointers.sort_unstable();
        let split = pointers.partition_point(|&(at, _)| at < self.data);
        // starts_in_image follows the seven-word header, aligned to 8.
        // Its offsets index all loadable segments, including __PAGEZERO.
        let head = out.len();
        words(out, &[0, 32, 0, 0, self.imports.len() as u32, 1, 0, 0]);
        let table = out.len();
        let count = self.segment_count();
        words(out, &[count as u32]);
        out.resize(out.len() + count * 4, 0);
        chain_segment(out, table, 2, self.data_const, &pointers[..split])?;
        chain_segment(out, table, count - 2, self.data, &pointers[split..])?;
        out.resize(out.len().next_multiple_of(4), 0);
        let imports = out.len() - head;
        let symbols = imports + self.imports.len() * 4;
        out[head + 8..head + 12].copy_from_slice(&(imports as u32).to_le_bytes());
        out[head + 12..head + 16].copy_from_slice(&(symbols as u32).to_le_bytes());
        let mut offset = 0;
        for name in &self.imports {
            if offset >= (1 << 23) {
                return Err("Mach-O import name offset exceeds 23 bits".into());
            }
            words(out, &[1 | ((offset as u32) << 9)]); // dylib ordinal 1
            offset += name.len() + 1;
        }
        for name in &self.imports {
            out.extend_from_slice(name.as_bytes());
            out.push(0);
        }
        out.resize(out.len().next_multiple_of(8), 0);
        Ok(())
    }
}

// DYLD_CHAINED_PTR_64_OFFSET. Each chain stays on one VM page.
// Bit 63 selects an import, bits 51..62 are the next delta in words.
fn chain_segment(out: &mut Vec<u8>, table: usize, index: usize, base: usize,
    pointers: &[(usize, u64)]) -> Result<(), String> {
    if pointers.is_empty() { return Ok(()); }
    let mut starts = Vec::new();
    for (i, &(at, mut value)) in pointers.iter().enumerate() {
        let page = (at - base) / PAGE;
        if page >= u16::MAX as usize || at % PAGE > PAGE - 8 {
            return Err(format!("unrepresentable Mach-O chain at {at:#x}"));
        }
        if page >= starts.len() {
            starts.resize(page, u16::MAX);
            starts.push((at % PAGE) as u16);
        }
        if let Some(&(next, _)) = pointers.get(i + 1) {
            if next < at + 8 {
                return Err(format!("overlapping Mach-O pointers at {at:#x}"));
            }
            if next / PAGE == at / PAGE {
                value |= ((next - at) as u64 / 4) << 51;
            }
        }
        out[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    out.resize(out.len().next_multiple_of(8), 0);
    let slot = table + (index + 1) * 4;
    let offset = (out.len() - table) as u32;
    out[slot..slot + 4].copy_from_slice(&offset.to_le_bytes());
    words(out, &[(22 + starts.len() * 2) as u32, PAGE as u32 | (6 << 16)]);
    out.extend_from_slice(&(base as u64).to_le_bytes());
    words(out, &[0]);
    out.extend_from_slice(&(starts.len() as u16).to_le_bytes());
    for offset in starts {
        out.extend_from_slice(&offset.to_le_bytes());
    }
    Ok(())
}

fn words(out: &mut Vec<u8>, values: &[u32]) {
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

fn fixed(out: &mut Vec<u8>, name: &[u8], len: usize) {
    out.extend_from_slice(name);
    out.resize(out.len() + len - name.len(), 0);
}

fn segment(out: &mut Vec<u8>, name: &[u8], vm: Range<usize>, file: Range<usize>, prot: u32,
    sections: &[(&[u8], usize, usize)]) {
    let count = sections.iter().filter(|s| s.2 != 0).count() as u32;
    words(out, &[0x19, 72 + 80 * count]); // LC_SEGMENT_64
    fixed(out, name, 16);
    let (address, vm_size) = if prot == 0 { (0, BASE) }
        else { (BASE + vm.start as u64, vm.len().next_multiple_of(PAGE) as u64) };
    for value in [address, vm_size, file.start as u64, file.len() as u64] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    let flags = if name == b"__DATA_CONST" { SG_READ_ONLY } else { 0 };
    words(out, &[prot, prot, count, flags]);
    for &(section_name, start, len) in sections {
        if len == 0 { continue; }
        fixed(out, section_name, 16);
        fixed(out, name, 16);
        out.extend_from_slice(&(BASE + start as u64).to_le_bytes());
        out.extend_from_slice(&(len as u64).to_le_bytes());
        let (offset, flags) = if section_name == b"__bss" { (0, S_ZEROFILL) }
            else { (start as u32, if prot == 5 { 0x400 } else { 0 }) }; // S_ATTR_SOME_INSTRUCTIONS
        let align = if section_name == b"__got" { 3 } else { 4 };
        words(out, &[offset, align, 0, 0, flags, 0, 0, 0]);
    }
}

const SUPER_BLOB: usize = 20;
const DIRECTORY: usize = 88 + 8; // version 0x20400 and padded identifier

fn sign(out: &mut Vec<u8>, text_size: usize) {
    // All signature fields are big-endian. Hashing includes the final load
    // commands and all padding up to the embedded signature.
    let limit = out.len();
    let pages = limit.div_ceil(PAGE);
    let length = DIRECTORY + pages * 32;
    for field in [
        0xfade0cc0, (SUPER_BLOB + length) as u32, 1, 0, SUPER_BLOB as u32,
        0xfade0c02, length as u32, 0x20400, 0x20002, // ad hoc, linker signed
        DIRECTORY as u32, 88, 0, pages as u32, limit as u32,
        0x20020000 | PAGE_SHIFT, // SHA-256, 32-byte hashes
        0, 0, 0, 0, 0, 0, // reserved, scatter, team, reserved, codeLimit64
        0, 0, 0, text_size as u32, 0, 1,
    ] {
        out.extend_from_slice(&field.to_be_bytes());
    }
    fixed(out, b"relax", 8);
    for page in 0..pages {
        let digest = sha256(&out[page * PAGE..((page + 1) * PAGE).min(limit)]);
        out.extend_from_slice(&digest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    fn quad(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    fn commands(image: &[u8]) -> Vec<&[u8]> {
        assert_eq!(word(image, 0), 0xfeedfacf);
        assert_eq!(word(image, 4), 0x0100000c);
        assert_eq!(word(image, 12), 2);
        let mut at = 32;
        let mut result = Vec::new();
        for _ in 0..word(image, 16) {
            let size = word(image, at + 4) as usize;
            assert!(size >= 8 && size % 8 == 0);
            result.push(&image[at..at + size]);
            at += size;
        }
        assert_eq!(at, 32 + word(image, 20) as usize);
        result
    }

    #[test]
    fn signs_final_load_commands_and_last_partial_page() {
        for imports in [vec![], vec!["_write".into()]] {
            let code = [0; 8];
            let layout = Layout::new(code.len(), 0, 0, &imports).unwrap();
            let image = layout.emit(&code, &[], &[], 4, &[]).unwrap();
            let cmds = commands(&image);
            let main = cmds.iter().find(|c| word(c, 0) == LC_MAIN).unwrap();
            assert_eq!(word(main, 8) as usize, layout.text + 4);
            let signature = cmds.last().unwrap();
            assert_eq!(word(signature, 0), LC_CODE_SIGNATURE);
            let offset = word(signature, 8) as usize;
            assert_eq!(offset + word(signature, 12) as usize, image.len());
            let uuid = cmds.iter().position(|c| word(c, 0) == LC_UUID).unwrap();
            assert_eq!(cmds[uuid].len(), 24);
            let at = 32 + cmds[..uuid].iter().map(|c| c.len()).sum::<usize>() + 8;
            let mut unsigned = image[..offset].to_vec();
            unsigned[at..at + 16].fill(0);
            let mut digest = sha256(&unsigned);
            digest[6] = 0x50 | (digest[6] & 15);
            digest[8] = 0x80 | (digest[8] & 63);
            assert_eq!(&cmds[uuid][8..], &digest[..16]);
            let segments: Vec<_> = cmds.iter().filter(|c| word(c, 0) == 0x19).collect();
            if imports.is_empty() {
                assert_eq!(segments.len(), 3);
                assert_eq!(offset, PAGE);
                assert!(!cmds.iter().any(|c| word(c, 0) == LC_DYLD_CHAINED_FIXUPS));
            } else {
                assert_eq!(segments.len(), 4);
                assert_eq!(&segments[2][8..20], b"__DATA_CONST");
                assert_eq!(&segments[2][72..77], b"__got");
                assert!(offset > 2 * PAGE && offset % PAGE != 0);
            }
            let be = |at| word(&image, at).swap_bytes() as usize;
            assert_eq!(be(offset), 0xfade0cc0);
            let dir = offset + be(offset + 16);
            assert_eq!(be(dir), 0xfade0c02);
            assert_eq!(be(dir + 32), offset);
            let page = 1 << image[dir + 39];
            let hashes = &image[dir + be(dir + 16)..];
            assert_eq!(be(dir + 28), offset.div_ceil(page));
            assert_eq!(hashes.len(), be(dir + 28) * 32);
            for (chunk, digest) in image[..offset].chunks(page).zip(hashes.chunks(32)) {
                assert_eq!(digest, sha256(chunk));
            }
        }
    }

    #[test]
    fn chained_fixups_skip_empty_pages_and_restart_at_page_boundaries() {
        let data = vec![0; 2 * PAGE + 8];
        let layout = Layout::new(4, 8, data.len(), &["_write".into(), "_exit".into()]).unwrap();
        let rebases = [(layout.data + 2 * PAGE, layout.text), (layout.data + 8, layout.data),
            (layout.data_const, layout.data), (layout.data + PAGE - 8, layout.text)];
        let image = layout.emit(&[0; 4], &[0; 8], &data, 0, &rebases).unwrap();
        let cmds = commands(&image);
        let segments: Vec<_> = cmds.iter().filter(|c| word(c, 0) == 0x19).collect();
        assert_eq!(segments.len(), 5);
        let ro = segments[2];
        assert_eq!(&ro[8..20], b"__DATA_CONST");
        assert_eq!((word(ro, 56), word(ro, 60), word(ro, 64), word(ro, 68)), (3, 3, 2, SG_READ_ONLY));
        assert_eq!(&ro[72..79], b"__const");
        assert_eq!(&ro[152..157], b"__got");
        assert_eq!(word(ro, 152 + 48) as usize, layout.got(0));
        let rw = segments[3];
        assert_eq!(&rw[8..15], b"__DATA\0");
        assert_eq!((word(rw, 56), word(rw, 60), word(rw, 64), word(rw, 68)), (3, 3, 1, 0));
        let fixups = cmds.iter().find(|c| word(c, 0) == LC_DYLD_CHAINED_FIXUPS).unwrap();
        let head = word(fixups, 8) as usize;
        let starts = head + word(&image, head + 4) as usize;
        assert_eq!(word(&image, starts), 5);
        let constants = starts + word(&image, starts + 12) as usize;
        let writable = starts + word(&image, starts + 16) as usize;
        assert_eq!(&image[constants + 20..constants + 24], &[1, 0, 0, 0]);
        assert_eq!(&image[writable + 20..writable + 28], &[3, 0, 8, 0, 255, 255, 0, 0]);
        let pointer = |at| quad(&image, at);
        assert_eq!(pointer(constants + 8), layout.data_const as u64);
        assert_eq!(pointer(writable + 8), layout.data as u64);
        assert_eq!(pointer(layout.data + 8), layout.data as u64 | (((PAGE - 16) / 4) as u64) << 51);
        assert_eq!(pointer(layout.data + PAGE - 8), layout.text as u64);
        assert_eq!(pointer(layout.data + 2 * PAGE), layout.text as u64);
        assert_eq!(pointer(layout.data_const), layout.data as u64 | (2 << 51));
        assert_eq!(pointer(layout.got(0)), (1 << 63) | (2 << 51));
        assert_eq!(pointer(layout.got(1)), (1 << 63) | 1);
    }

    #[test]
    fn mutable_pointers_without_constants_use_the_first_data_segment() {
        let layout = Layout::new(4, 0, 8, &[]).unwrap();
        let image = layout.emit(&[0; 4], &[], &[0; 8], 0, &[(layout.data, layout.text)]).unwrap();
        let cmds = commands(&image);
        let segments: Vec<_> = cmds.iter().filter(|c| word(c, 0) == 0x19).collect();
        assert_eq!(segments.len(), 4);
        assert_eq!(&segments[2][8..15], b"__DATA\0");
        assert_eq!(&segments[2][72..78], b"__data");
        assert_eq!(quad(segments[2], 48), PAGE as u64);
        let fixups = cmds.iter().find(|c| word(c, 0) == LC_DYLD_CHAINED_FIXUPS).unwrap();
        let head = word(fixups, 8) as usize;
        let starts = head + word(&image, head + 4) as usize;
        assert_eq!(word(&image, starts), 4);
        let seg = starts + word(&image, starts + 12) as usize;
        assert_eq!(word(&image, seg + 8) as usize, layout.data);
        assert_eq!(word(&image, starts + 16), 0);
    }

    #[test]
    fn zero_fill_preserves_vm_addresses_and_skips_file_pages() {
        let mut data = vec![0; PAGE + 8];
        let layout = Layout::new(4, 8, data.len(), &["_write".into()]).unwrap();
        let target = layout.data + PAGE;
        let emit = |data: &[u8]| layout.emit(&[0; 4], &[0; 8], data, 0, &[(layout.data_const, target)]).unwrap();
        let image = emit(&data);
        let cmds = commands(&image);
        let segments: Vec<_> = cmds.iter().filter(|c| word(c, 0) == 0x19).collect();
        let rw = segments[3];
        assert_eq!(&rw[8..15], b"__DATA\0");
        assert_eq!(quad(rw, 24), BASE + layout.data as u64);
        assert_eq!(quad(rw, 32), (2 * PAGE) as u64);
        assert_eq!(quad(rw, 48), 0);
        assert_eq!(&rw[72..77], b"__bss");
        assert_eq!(quad(rw, 72 + 40), data.len() as u64);
        assert_eq!(word(rw, 72 + 48), 0);
        assert_eq!(word(rw, 72 + 64), S_ZEROFILL);
        let link = segments[4];
        assert_eq!(quad(link, 24), quad(rw, 24) + quad(rw, 32));
        assert_eq!(quad(link, 40), layout.data as u64);
        assert_eq!(quad(link, 40) + quad(link, 48), image.len() as u64);
        let fixups = cmds.iter().find(|c| word(c, 0) == LC_DYLD_CHAINED_FIXUPS).unwrap();
        let head = word(fixups, 8) as usize;
        assert_eq!(head, layout.data);
        let starts = head + word(&image, head + 4) as usize;
        assert_eq!(word(&image, starts + 16), 0);
        assert_eq!(quad(&image, layout.data_const), target as u64 | (2 << 51));

        data[PAGE] = 1;
        let backed = emit(&data);
        assert_eq!(backed[target], 1);
        assert_eq!(backed.len() - image.len(), 2 * (PAGE + 32));
    }

    #[test]
    fn rejects_invalid_entry_and_pointer_locations() {
        assert!(Layout::new(4, 0, 0, &["_write\0".into()]).is_err());
        let data = vec![0; PAGE + 8];
        let layout = Layout::new(4, 8, data.len(), &["_write".into()]).unwrap();
        assert!(layout.emit(&[0; 4], &[0; 8], &data, 1, &[]).is_err());
        assert!(layout.emit(&[0; 4], &[0; 8], &data, 4, &[]).is_err());
        for site in [layout.data + 3, layout.data + 4, layout.data + PAGE - 4, layout.data + PAGE + 4,
            layout.text, layout.data_const + 4, layout.got(0), layout.data - 8, usize::MAX - 3] {
            let rebases = [(layout.data, layout.text), (site, layout.text)];
            assert!(layout.emit(&[0; 4], &[0; 8], &data, 0, &rebases).is_err(), "{site}");
        }
    }
}
