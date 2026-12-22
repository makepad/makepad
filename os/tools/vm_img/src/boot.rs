//! Validate the boot formats used by os/vmm/src/boot_linux{,_arm64}.rs.
//! Read only the headers, even when vmlinux contains large debug sections.
use crate::{invalid, regular, Arch, INITRD};
use makepad_os_core::{
    arm64::{ImageHeader, IMAGE_HEADER_LEN},
    elf::{EM_AARCH64, EM_X86_64, ET_EXEC, MAX_ELF_SEGMENTS, PF_X, PT_LOAD},
    hv::HV_MAX_MEM_SLOT_BYTES,
    linux_x86::{initrd_start, BzImage, HEADER_LEN, LOW_RAM_END_MAX},
};
use std::{fs::File, io::{self, Read, Seek, SeekFrom}, path::Path};

fn le16(b: &[u8], at: usize) -> u16 { u16::from_le_bytes(b[at..at + 2].try_into().unwrap()) }
fn le32(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }
fn le64(b: &[u8], at: usize) -> u64 { u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) }

/// vmlinux supports a physical entry and RWX early startup. PID 1 uses
/// virtual addresses and may be PIE. Validate its interpreter in the guest.
pub fn elf(arch: Arch, kernel: bool, len: u64, mut read: impl FnMut(u64, &mut [u8]) -> io::Result<()>)
    -> io::Result<(u64, Option<String>)> {
    let mut header = [0; 64];
    read(0, &mut header)?;
    let machine = match arch { Arch::X86_64 => EM_X86_64, Arch::Aarch64 => EM_AARCH64 };
    if &header[..7] != b"\x7fELF\x02\x01\x01" || le16(&header, 18) != machine {
        return Err(invalid(format!("expected a little-endian {arch:?} ELF64 executable")));
    }
    let kind = le16(&header, 16);
    if kind != ET_EXEC && (kernel || kind != 3) { return Err(invalid("wrong ELF executable type")); }
    let entry = le64(&header, 24);
    let base = le64(&header, 32);
    let count = u64::from(le16(&header, 56));
    if base < 64 || count == 0 || le16(&header, 54) != 56 || base.checked_add(56 * count).is_none_or(|end| end > len) {
        return Err(invalid("invalid ELF program headers"));
    }
    let mut segments = Vec::new();
    let mut executable = false;
    let mut interpreter = None;
    let mut high = 0;
    for i in 0..count {
        let mut ph = [0; 56];
        read(base + i * 56, &mut ph)?;
        let (offset, size, mem) = (le64(&ph, 8), le64(&ph, 32), le64(&ph, 40));
        match le32(&ph, 0) {
            3 => {
                if kernel || interpreter.is_some() || !(2..=4096).contains(&size)
                    || offset.checked_add(size).is_none_or(|end| end > len) {
                    return Err(invalid("invalid ELF interpreter segment"));
                }
                let mut path = vec![0; size as usize];
                read(offset, &mut path)?;
                if path.pop() != Some(0) || path.first() != Some(&b'/') || path.contains(&0) {
                    return Err(invalid("invalid ELF interpreter path"));
                }
                interpreter = Some(String::from_utf8(path).map_err(|_| invalid("non-UTF-8 ELF interpreter"))?);
                continue;
            }
            PT_LOAD => {}
            _ => continue,
        }
        let (virt, phys) = (le64(&ph, 16), le64(&ph, 24));
        if size > mem || offset.checked_add(size).is_none_or(|end| end > len) || virt.checked_add(mem).is_none() {
            return Err(invalid("invalid ELF load segment"));
        }
        if mem == 0 { continue; }
        if kernel {
            // Guest physical addresses must precede the x86 PCI hole.
            let end = phys.checked_add(mem).ok_or_else(|| invalid("kernel address overflow"))?;
            if phys < 0x10_0000 || end > LOW_RAM_END_MAX || segments.len() == MAX_ELF_SEGMENTS
                || segments.iter().any(|&(start, stop)| start < end && phys < stop) {
                return Err(invalid("invalid vmlinux physical memory layout"));
            }
            high = high.max(end);
            segments.push((phys, end));
        }
        let inside = |start| entry >= start && entry - start < size;
        if le32(&ph, 4) & PF_X != 0 && (inside(virt) || kernel && inside(phys)) { executable = true; }
    }
    if !executable { return Err(invalid("ELF entry outside executable file bytes")); }
    Ok((high, interpreter))
}

fn file_elf(file: &mut File, arch: Arch, kernel: bool) -> io::Result<u64> {
    elf(arch, kernel, file.metadata()?.len(), |pos, bytes| {
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(bytes)
    }).map(|(high, _)| high)
}

pub fn init(file: &mut File, arch: Arch) -> io::Result<()> {
    file_elf(file, arch, false).map(|_| ()).map_err(|e| invalid(format!("agent-init: {e}")))
}

pub fn kernel(dir: &Path, arch: Arch) -> io::Result<()> {
    let initrd = match regular(&dir.join(INITRD)) {
        Ok(file) => match file.metadata()?.len() {
            0 => return Err(invalid("empty initrd")),
            n => n,
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    let mut file = regular(&dir.join(arch.kernel()))?;
    let fits = match arch {
        Arch::X86_64 => {
            let mut prefix = [0; HEADER_LEN];
            file.read_exact(&mut prefix[..4])?;
            let (end, top) = if &prefix[..4] == b"\x7fELF" {
                (file_elf(&mut file, arch, true)?, LOW_RAM_END_MAX)
            } else {
                file.read_exact(&mut prefix[4..])?;
                let header = BzImage::parse(&prefix, file.metadata()?.len()).map_err(invalid)?;
                // Every DevHub boot needs these arguments. The VMM checks the
                // full command line and actual guest RAM once devices are known.
                let placed = header.place(LOW_RAM_END_MAX, "makepad.devhub=1 init=/init".len()).map_err(invalid)?;
                (placed.end_gpa, placed.initrd_top)
            };
            initrd == 0 || initrd_start(end, top, initrd).is_ok()
        }
        Arch::Aarch64 => {
            let mut bytes = [0; IMAGE_HEADER_LEN];
            file.read_exact(&mut bytes)?;
            let header = ImageHeader::parse(&bytes).map_err(|_| invalid("invalid arm64 Image magic"))?;
            let size = file.metadata()?.len();
            if header.flags & 1 != 0 || header.image_size == 0 || size <= IMAGE_HEADER_LEN as u64 {
                return Err(invalid("expected a little-endian uncompressed arm64 Image with image_size"));
            }
            // One RAM slot. The DTB occupies the first aligned 2 MiB after BSS.
            header.text_offset.checked_add(header.image_size.max(size))
                .and_then(|end| end.checked_next_multiple_of(2 << 20))
                .and_then(|dtb| dtb.checked_add(2 << 20))
                .and_then(|rd| rd.checked_add(initrd))
                .is_some_and(|end| end <= HV_MAX_MEM_SLOT_BYTES)
        }
    };
    if !fits { return Err(invalid("kernel and initrd exceed the VMM address space")); }
    Ok(())
}
