//! Headless ARM64 direct-entry scaffold. The wire fields follow
//! `docs/hw-specs/apple-m4-el2-gxf-sptm.md` §5.5 and §9.2. The MMU-off
//! entry convention here is for a prepared image, distinct from an SPTM
//! handoff. No firmware, authentication, rebasing or fileset linking.
#![forbid(unsafe_code)]

use super::vma2_adt::Adt;
use crate::boot_linux_arm64::boot_regs;
use crate::VmmError::{BadKernel, Layout};
use crate::{GuestMemory, VcpuRegsArm64, VmmError};
use makepad_os_core::dtb::DtbMemRegion;

const PAGE: u64 = 16 * 1024;
const BOOT_ARGS_LEN: usize = 0x480;
const MH_MAGIC_64: u32 = 0xfeed_facf;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const MH_EXECUTE: u32 = 2;
const MH_FILESET: u32 = 12;
const LC_SEGMENT_64: u32 = 0x19;
const LC_UNIXTHREAD: u32 = 5;
const LC_REQ_DYLD: u32 = 1 << 31;
const LC_FILESET_ENTRY: u32 = LC_REQ_DYLD | 0x35;
const VM_PROT_EXECUTE: u32 = 4;
const ARM_THREAD_STATE64: u32 = 6;
const THREAD_WORDS: u32 = 68;

/// One linear bank of RAM. The image's virtual addresses are relative to
/// `virt_base`, which corresponds to `ram.base` in the guest.
pub struct BootArgs<'a> {
    pub ram: DtbMemRegion,
    pub virt_base: u64,
    pub machine_type: u32,
    pub command_line: &'a str,
    pub boot_flags: u64,
}

impl BootArgs<'_> {
    /// Revision 3, version 2. The tree pointer is virtual. The high water
    /// mark is physical and includes the tree and boot arguments themselves.
    pub fn encode(&self, tree: DtbMemRegion, top: u64) -> Result<[u8; BOOT_ARGS_LEN], VmmError> {
        let ram = self.ram;
        if (ram.base | ram.size | self.virt_base | top) % PAGE != 0
            || self.virt_base.checked_add(ram.size).is_none()
            || ram.base.checked_add(ram.size).is_none_or(|end| top > end)
            || tree.base < ram.base || tree.size == 0
            || tree.base.checked_add(tree.size).is_none_or(|end| end > top)
        {
            return Err(Layout("invalid ARM64 boot data range"));
        }
        let tree_va = self.virt_base + (tree.base - ram.base);
        let len = u32::try_from(tree.size).map_err(|_| Layout("ADT exceeds u32"))?;
        if tree_va == 0 || self.command_line.len() >= 1024 || self.command_line.contains('\0') {
            return Err(Layout("null ADT or invalid boot command line"));
        }
        let mut out = [0; BOOT_ARGS_LEN];
        out[..2].copy_from_slice(&3u16.to_le_bytes());
        out[2..4].copy_from_slice(&2u16.to_le_bytes());
        out[8..16].copy_from_slice(&self.virt_base.to_le_bytes());
        out[0x10..0x18].copy_from_slice(&ram.base.to_le_bytes());
        out[0x18..0x20].copy_from_slice(&ram.size.to_le_bytes());
        out[0x20..0x28].copy_from_slice(&top.to_le_bytes());
        // All six video fields stay zero.
        out[0x58..0x5c].copy_from_slice(&self.machine_type.to_le_bytes());
        out[0x60..0x68].copy_from_slice(&tree_va.to_le_bytes());
        out[0x68..0x6c].copy_from_slice(&len.to_le_bytes());
        out[0x6c..0x6c + self.command_line.len()].copy_from_slice(self.command_line.as_bytes());
        out[0x470..0x478].copy_from_slice(&self.boot_flags.to_le_bytes());
        out[0x478..].copy_from_slice(&ram.size.to_le_bytes());
        Ok(out)
    }
}

struct Segment<'a> {
    offset: u64,
    size: u64,
    data: &'a [u8],
    executable: bool,
}

struct Kernel<'a> {
    segments: Vec<Segment<'a>>,
    entry: u64,
    end: u64,
}

fn field<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], VmmError> {
    bytes.get(at..).and_then(|b| b.first_chunk()).copied().ok_or(BadKernel("short Mach-O field"))
}

impl<'a> Kernel<'a> {
    /// Only top-level segments and a single ARM_THREAD_STATE64. Validate
    /// every source and destination, including BSS, before touching RAM.
    fn parse(image: &'a [u8], args: &BootArgs<'_>) -> Result<Self, VmmError> {
        let u32_at = |b: &[u8], at| field(b, at).map(u32::from_le_bytes);
        let u64_at = |b: &[u8], at| field(b, at).map(u64::from_le_bytes);
        let file_type = u32_at(image, 12)?;
        if u32_at(image, 0)? != MH_MAGIC_64 || u32_at(image, 4)? != CPU_TYPE_ARM64
            || !matches!(file_type, MH_EXECUTE | MH_FILESET)
        {
            return Err(BadKernel("expected an ARM64 Mach-O executable or fileset"));
        }
        let ncmds = u32_at(image, 16)?;
        let command_bytes = u32_at(image, 20)?;
        let mut commands = image.get(32..).and_then(|b| b.get(..command_bytes as usize)).ok_or(BadKernel("short load commands"))?;
        let mut segments = Vec::new();
        let mut entry = None;
        for _ in 0..ncmds {
            let kind = u32_at(commands, 0)?;
            let len = u32_at(commands, 4)? as usize;
            if len < 8 || len % 8 != 0 { return Err(BadKernel("invalid load command size")); }
            let (cmd, rest) = commands.split_at_checked(len).ok_or(BadKernel("truncated load command"))?;
            commands = rest;
            match kind {
                LC_SEGMENT_64 => {
                    let sections = u32_at(cmd, 64)?;
                    if len as u64 != 72 + 80 * u64::from(sections) {
                        return Err(BadKernel("invalid segment section table"));
                    }
                    let va = u64_at(cmd, 24)?;
                    let size = u64_at(cmd, 32)?;
                    let file = u64_at(cmd, 40)?;
                    let bytes = u64_at(cmd, 48)?;
                    let prot = u32_at(cmd, 60)?;
                    if bytes > size || file.checked_add(bytes).is_none_or(|end| end > image.len() as u64) {
                        return Err(BadKernel("invalid segment file range"));
                    }
                    if size == 0 || (bytes == 0 && prot == 0 && &cmd[8..19] == b"__PAGEZERO\0") {
                        continue;
                    }
                    let offset = va.checked_sub(args.virt_base).ok_or(Layout("segment below RAM"))?;
                    if offset.checked_add(size).is_none_or(|end| end > args.ram.size) {
                        return Err(Layout("segment exceeds RAM"));
                    }
                    let data = &image[file as usize..(file + bytes) as usize];
                    segments.push(Segment { offset, size, data, executable: prot & VM_PROT_EXECUTE != 0 });
                }
                LC_UNIXTHREAD => {
                    if entry.is_some() || len != 16 + 4 * THREAD_WORDS as usize
                        || u32_at(cmd, 8)? != ARM_THREAD_STATE64 || u32_at(cmd, 12)? != THREAD_WORDS
                    {
                        return Err(BadKernel("invalid ARM64 thread state"));
                    }
                    // x0..28, fp, lr, sp precede pc.
                    let pc = u64_at(cmd, 16 + 32 * 8)?;
                    entry = Some(pc.checked_sub(args.virt_base).ok_or(BadKernel("entry below RAM"))?);
                }
                LC_FILESET_ENTRY => {
                    // The segments already cover the embedded images. Check the
                    // directory record without recursively loading its contents.
                    let file = u64_at(cmd, 16)?;
                    let id = u32_at(cmd, 24)? as usize;
                    if file_type != MH_FILESET || id < 32 || id >= len || cmd[id] == 0 || !cmd[id..].contains(&0)
                        || file < 32 + u64::from(command_bytes)
                        || file.checked_add(32).is_none_or(|end| end > image.len() as u64)
                        || u32_at(image, file as usize)? != MH_MAGIC_64
                        || u32_at(image, file as usize + 4)? != CPU_TYPE_ARM64
                    {
                        return Err(BadKernel("invalid fileset entry"));
                    }
                }
                _ if kind & LC_REQ_DYLD != 0 => return Err(BadKernel("unsupported required Mach-O command")),
                _ => {}
            }
        }
        if !commands.is_empty() { return Err(BadKernel("unused load command bytes")); }
        let entry = entry.ok_or(BadKernel("missing thread entry"))?;
        segments.sort_unstable_by_key(|s| s.offset);
        let mut end = 0;
        let mut found = false;
        for s in &segments {
            if s.offset < end { return Err(BadKernel("overlapping segments")); }
            end = s.offset + s.size;
            if s.executable && s.offset <= entry && entry.checked_add(4).is_some_and(|pc| pc <= s.offset + s.data.len() as u64) {
                found = true;
            }
        }
        if !found || entry % 4 != 0 { return Err(BadKernel("entry outside executable file data or misaligned")); }
        Ok(Self { segments, entry, end })
    }
}

/// A real boot requires a trusted `board-apple` host check and authorization
/// for the guest. The current PAL reports only generic ARM64 EL2 capability.
/// Keep construction private until it can supply that proof. A caller-provided
/// board name, guest ADT or target architecture cannot authorize a boot.
///
/// ```compile_fail
/// use makepad_os_vmm::arm64::vma2_boot::AppleBootPermit;
/// let permit = AppleBootPermit { _private: () };
/// ```
pub struct AppleBootPermit {
    _private: (),
}

impl AppleBootPermit {
    /// Place the ADT and boot arguments on separate 16 KiB boundaries above
    /// the last segment. Return the boot CPU at the physical entry, MMU off.
    pub fn load(self, mem: &mut GuestMemory, image: &[u8], adt: &mut Adt<'_>, args: &BootArgs<'_>) -> Result<VcpuRegsArm64, VmmError> {
        let ram = args.ram;
        if !mem.contains(ram.base, ram.size) { return Err(Layout("guest RAM bank is not mapped")); }
        let kernel = Kernel::parse(image, args)?;
        let after = |start: u64, size| {
            start.checked_add(size).and_then(|end| end.checked_next_multiple_of(PAGE)).ok_or(Layout("boot data wraps"))
        };
        let tree = DtbMemRegion { base: after(ram.base, kernel.end)?, size: adt.bytes().len() as u64 };
        let x0 = after(tree.base, tree.size)?;
        let encoded = args.encode(tree, after(x0, BOOT_ARGS_LEN as u64)?)?;
        adt.set_boot(ram, args.command_line).map_err(|_| Layout("incompatible ADT memory or boot-args"))?;

        for s in kernel.segments {
            let pa = ram.base + s.offset;
            let file_size = s.data.len() as u64;
            mem.write_bytes(pa, s.data)?;
            mem.fill(pa + file_size, s.size - file_size, 0)?;
        }
        mem.write_bytes(tree.base, adt.bytes())?;
        mem.write_bytes(x0, &encoded)?;
        Ok(boot_regs(0, ram.base + kernel.entry, x0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm64::vma2_adt::tests::tree;
    use makepad_os_core::arm64::SCTLR_EL1_MMU_OFF;

    const PA: u64 = 0x8_0000_0000;
    const VA: u64 = 0xffff_fe00_0000_0000;
    const DATA: usize = 32;
    const TEXT: usize = DATA + 72;
    const THREAD: usize = TEXT + 72;
    const PC: usize = THREAD + 16 + 32 * 8;
    const FILE: usize = THREAD + 288;

    fn args() -> BootArgs<'static> {
        BootArgs {
            ram: DtbMemRegion { base: PA, size: PAGE * 6 },
            virt_base: VA, machine_type: 7, command_line: "-v", boot_flags: 3,
        }
    }

    fn image() -> Vec<u8> {
        let mut b = vec![0u8; FILE];
        for (i, v) in [MH_MAGIC_64, CPU_TYPE_ARM64, 0, MH_FILESET, 3, (FILE - 32) as u32].into_iter().enumerate() {
            b[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        // Deliberately put the higher segment first.
        for (at, va, file, prot) in [(DATA, VA + 3 * PAGE, FILE + 8, 3u32), (TEXT, VA + PAGE, FILE, 5)] {
            b[at..at + 4].copy_from_slice(&LC_SEGMENT_64.to_le_bytes());
            b[at + 4..at + 8].copy_from_slice(&72u32.to_le_bytes());
            b[at + 24..at + 32].copy_from_slice(&va.to_le_bytes());
            b[at + 32..at + 40].copy_from_slice(&32u64.to_le_bytes());
            b[at + 40..at + 48].copy_from_slice(&(file as u64).to_le_bytes());
            b[at + 48..at + 56].copy_from_slice(&8u64.to_le_bytes());
            b[at + 56..at + 60].copy_from_slice(&prot.to_le_bytes());
            b[at + 60..at + 64].copy_from_slice(&prot.to_le_bytes());
        }
        for (i, v) in [LC_UNIXTHREAD, 288, 6, 68].into_iter().enumerate() {
            b[THREAD + i * 4..THREAD + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        b[PC..PC + 8].copy_from_slice(&(VA + PAGE + 4).to_le_bytes());
        b.extend_from_slice(b"codehereDATAhere");
        b
    }

    fn memory() -> GuestMemory {
        let mut mem = GuestMemory::new();
        mem.add_slot(PA, Box::new(vec![0xcc; args().ram.size as usize])).unwrap();
        mem
    }

    #[test]
    fn segments_bss_tree_and_physical_entry_in_shared_memory() {
        let mut mem = memory();
        let other = mem.shared_view();
        let mut blob = tree();
        let mut adt = Adt::parse(&mut blob).unwrap();
        let permit = AppleBootPermit { _private: () };
        let regs = permit.load(&mut mem, &image(), &mut adt, &args()).unwrap();
        assert_eq!((regs.pc, regs.pstate, regs.mpidr_el1), (PA + PAGE + 4, 0x3c5, 1 << 31));
        assert_eq!(regs.sctlr_el1, SCTLR_EL1_MMU_OFF);
        assert_eq!(regs.sctlr_el1 & 1, 0);
        assert!(regs.x[1..].iter().all(|&x| x == 0));
        for (pa, data) in [(PA + PAGE, b"codehere"), (PA + 3 * PAGE, b"DATAhere")] {
            let mut segment = [0; 33];
            other.read_bytes(pa, &mut segment).unwrap();
            assert_eq!(&segment[..8], data);
            assert_eq!(&segment[8..32], &[0; 24]);
            assert_eq!(segment[32], 0xcc);
        }
        let x0 = regs.x[0];
        assert_eq!(x0, PA + 5 * PAGE);
        assert_eq!(other.read_u32(x0).unwrap(), 0x0002_0003);
        assert_eq!(other.read_u64(x0 + 8).unwrap(), VA);
        assert_eq!(other.read_u64(x0 + 0x10).unwrap(), PA);
        assert_eq!(other.read_u64(x0 + 0x18).unwrap(), PAGE * 6);
        assert_eq!(other.read_u64(x0 + 0x20).unwrap(), PA + PAGE * 6);
        for at in (0x28..0x58).step_by(8) { assert_eq!(other.read_u64(x0 + at).unwrap(), 0); }
        assert_eq!(other.read_u32(x0 + 0x58).unwrap(), 7);
        assert_eq!(other.read_u64(x0 + 0x60).unwrap(), VA + 4 * PAGE);
        assert_eq!(other.read_u32(x0 + 0x68).unwrap() as usize, adt.bytes().len());
        assert_eq!(other.read_u32(x0 + 0x6c).unwrap().to_le_bytes(), *b"-v\0\0");
        assert_eq!(other.read_u64(x0 + 0x470).unwrap(), 3);
        assert_eq!(other.read_u64(x0 + 0x478).unwrap(), PAGE * 6);
        let mut copy = vec![0; adt.bytes().len()];
        other.read_bytes(PA + 4 * PAGE, &mut copy).unwrap();
        assert_eq!(copy, adt.bytes());
        assert_eq!(&adt.property("/chosen", "boot-args").unwrap()[..3], b"-v\0");
        assert_eq!(&adt.property("/memory", "reg").unwrap()[..8], PA.to_le_bytes());
    }

    #[test]
    fn fileset_metadata_is_bounded_and_does_not_replace_the_outer_entry() {
        let mut b = image();
        let data = b.split_off(FILE);
        let child = FILE + 40 + data.len();
        b[16..20].copy_from_slice(&4u32.to_le_bytes());
        b[20..24].copy_from_slice(&((FILE + 40 - 32) as u32).to_le_bytes());
        b[TEXT + 40..TEXT + 48].copy_from_slice(&((FILE + 40) as u64).to_le_bytes());
        b[DATA + 40..DATA + 48].copy_from_slice(&((FILE + 48) as u64).to_le_bytes());
        b[DATA + 32..DATA + 40].copy_from_slice(&40u64.to_le_bytes());
        b[DATA + 48..DATA + 56].copy_from_slice(&40u64.to_le_bytes());
        b.extend_from_slice(&LC_FILESET_ENTRY.to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&(VA + 3 * PAGE + 8).to_le_bytes());
        b.extend_from_slice(&(child as u64).to_le_bytes());
        b.extend_from_slice(&32u32.to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(b"fixture\0");
        b.extend_from_slice(&data);
        b.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
        b.extend_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
        b.resize(child + 32, 0);
        let kernel = Kernel::parse(&b, &args()).unwrap();
        assert_eq!((kernel.segments.len(), kernel.entry), (2, PAGE + 4));
        for at in [FILE + 16, FILE + 24, FILE + 39, child, child + 4] {
            let mut bad = b.clone();
            bad[at] = 0xff;
            assert!(Kernel::parse(&bad, &args()).is_err());
        }
    }

    #[test]
    fn command_line_terminator_and_linear_address_limits() {
        let mut a = args();
        let dt = DtbMemRegion { base: PA, size: 64 };
        let top = PA + PAGE;
        let long = "x".repeat(1024);
        a.command_line = &long[..1023];
        let b = a.encode(dt, top).unwrap();
        assert_eq!(&b[0x46a..0x470], b"x\0\0\0\0\0");
        a.command_line = &long;
        assert!(a.encode(dt, top).is_err());
        a.command_line = "a\0b";
        assert!(a.encode(dt, top).is_err());
        a.command_line = "";
        assert!(a.encode(dt, PA).is_err());
        assert!(a.encode(DtbMemRegion { base: PA - 1, size: 1 }, top).is_err());
        assert!(a.encode(DtbMemRegion { base: PA, size: u64::MAX }, top).is_err());
        a.virt_base = u64::MAX - PAGE + 1;
        assert!(a.encode(dt, top).is_err());
    }

    #[test]
    fn reject_bad_commands_segments_and_entry_before_writes() {
        let mut mem = memory();
        let mut blob = tree();
        let mut adt = Adt::parse(&mut blob).unwrap();
        let mut reject = |image: &[u8], args: &BootArgs<'_>| {
            let permit = AppleBootPermit { _private: () };
            assert!(permit.load(&mut mem, image, &mut adt, args).is_err());
        };
        let good = image();
        for n in 0..good.len() { reject(&good[..n], &args()); }
        for (at, value) in [
            (0, 0), (4, 0x0100_0007), (12, 1), (16, 2), (16, u32::MAX), (20, u32::MAX),
            (DATA, LC_REQ_DYLD | 0x28), (DATA + 4, 0), (DATA + 4, 71), (TEXT + 64, 1), (TEXT + 60, 3),
            (THREAD, 1), (THREAD + 8, 1), (THREAD + 12, 67),
        ] {
            let mut bad = good.clone();
            bad[at..at + 4].copy_from_slice(&value.to_le_bytes());
            reject(&bad, &args());
        }
        for (at, value) in [
            (DATA + 24, VA + PAGE + 16), (TEXT + 24, VA - 1), (DATA + 32, u64::MAX),
            (TEXT + 40, u64::MAX), (DATA + 48, 33), (PC, VA + PAGE + 2), (PC, VA + PAGE + 8),
            (PC, VA + 3 * PAGE), (PC, u64::MAX),
        ] {
            let mut bad = good.clone();
            bad[at..at + 8].copy_from_slice(&value.to_le_bytes());
            reject(&bad, &args());
        }
        for pages in [0, 3, 5, 7] {
            let mut a = args();
            a.ram.size = pages * PAGE;
            reject(&good, &a);
        }
        reject(&good, &BootArgs { command_line: "too long for ADT", ..args() });
        assert_eq!(adt.bytes(), tree());
        assert!(mem.slice(PA, args().ram.size).unwrap().iter().all(|&b| b == 0xcc));
    }
}
