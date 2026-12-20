//! CPU-owned upload staging, Image/FDT placement, and the final AArch64 handoff.
use crate::{arch, dart_hw::Result, reach};
use core::arch::asm;
use makepad_os_core::{
    arm64::ImageHeader,
    dtb::{DtbMemRegion as Region, DtbView, DTB_MAX_REGIONS},
    kernel_verify::KEXEC_MAX_BYTES,
};
use makepad_os_apple_core::{
    apple_adt::{
        choose_chainload_placement, synthesize_apple_fdt_for_stage1, AdtBootFb,
        AdtHardwareSummary, AdtView, Stage1Chosen, Stage1SmpHandoff, MAX_FDT_SIZE,
    },
    apple_boot_args::{AppleBootArgs, BOOT_ARGS_MIN_LEN},
    apple_silicon::ApplePlatformInfo,
};

/// Where the kernel handed off to came from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The embedded Stage-2, which may defer to the store's A/B slot kernel.
    Embedded,
    /// A `KernelKexec` upload over USB-C: marked `makepad,usb-hotload` under `/chosen`.
    UsbHotload,
}

pub struct Boot<'a> {
    pub args: &'a AppleBootArgs<'a>,
    pub hw: AdtHardwareSummary,
    pub adt: AdtView<'a>,
    pub stage1: Region,
    pub args_addr: u64,
}

fn contains(r: Region, base: u64, size: u64) -> bool {
    size != 0
        && r.base.checked_add(r.size).is_some()
        && base.checked_sub(r.base).and_then(|d| d.checked_add(size)).is_some_and(|end| end <= r.size)
}
fn overlap_end(base: u64, end: u64, r: Region) -> Option<u64> {
    let stop = r.base.checked_add(r.size)?;
    (r.size != 0 && r.base < end && base < stop).then_some(stop)
}

// An override can reserve extra memory. Where it advertises RAM it must
// preserve the live firmware and scan-out reservations, including split ranges.
fn check_memory(info: &ApplePlatformInfo, dram: Region, protected: impl Iterator<Item = Region>) -> Result<()> {
    let ram = info.memory.as_slice();
    let reserved = info.reserved_memory.as_slice();
    if ram.is_empty()
        || info.memory.dropped != 0
        || info.reserved_memory.dropped != 0
        || ram.iter().any(|r| !contains(dram, r.base, r.size))
        || reserved.iter().any(|r| r.base.checked_add(r.size).is_none())
    {
        return Err("invalid override FDT memory map");
    }
    for r in protected {
        let end = r.base.checked_add(r.size).ok_or("invalid live reservation")?;
        for bank in ram {
            let mut cursor = r.base.max(bank.base);
            let stop = end.min(bank.base + bank.size);
            while cursor < stop {
                cursor = reserved
                    .iter()
                    .filter(|s| s.base <= cursor && cursor < s.base + s.size)
                    .map(|s| s.base + s.size)
                    .max()
                    .ok_or("override FDT omits a firmware reservation")?;
            }
        }
    }
    Ok(())
}

impl Boot<'_> {
    /// Flat physical DRAM supplied by iBoot. An explicit chip:board:firmware:base:size
    /// override further restricts the arena and must match this boot.
    pub fn arena(&self) -> Result<Region> {
        if arch::current_el() != 2 || arch::mmu_on() {
            return Err("hotload requires EL2 with MMU off");
        }
        let dram = Region { base: self.args.phys_base, size: self.args.mem_size };
        let end = dram.base.checked_add(dram.size).ok_or("invalid DRAM span")?;
        if dram.base == 0 || dram.size == 0 || self.adt.find_path("/chosen/memory-map").is_none() {
            return Err("hotload refused: invalid DRAM or missing memory-map");
        }
        let mut records =
            self.args.command_line.split_ascii_whitespace().filter_map(|s| s.strip_prefix("makepad.stage1-rwx="));
        let Some(record) = records.next() else {
            let start = self.args.top_of_kernel_data;
            if !(dram.base..end).contains(&start) { return Err("hotload refused: top_of_kernel_data outside DRAM"); }
            return Ok(Region { base: start, size: end - start });
        };
        let mut fields = record.split(':');
        let hex = |s: Option<&str>| s.and_then(|s| u64::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16).ok());
        let chip = hex(fields.next());
        let board = hex(fields.next());
        let qualified_fw = fields.next().filter(|v| !v.is_empty());
        let chosen = self.adt.find_path("/chosen").ok_or("missing /chosen")?;
        let fw = chosen.prop("firmware-version").and_then(|v| core::str::from_utf8(v.split(|b| *b == 0).next()?).ok());
        if records.next().is_some()
            || chip != Some(self.hw.chip_id.into())
            || chosen.prop("board-id").and_then(|v| crate::cell(v)) != board
            || board.is_none()
            || qualified_fw.is_none()
            || qualified_fw != fw
        {
            return Err("hotload refused: board or firmware qualification mismatch");
        }
        let base = hex(fields.next()).ok_or("invalid qualified DRAM base")?;
        let size = hex(fields.next()).ok_or("invalid qualified DRAM size")?;
        if fields.next().is_some() || base == 0 || !contains(dram, base, size) {
            return Err("hotload refused: invalid DRAM or missing memory-map");
        }
        let start = base.max(self.args.top_of_kernel_data);
        if start >= base + size {
            return Err("no free qualified DRAM");
        }
        Ok(Region { base: start, size: base + size - start })
    }

    pub fn refusal(&self) -> Option<&'static str> {
        self.arena().err()
    }

    fn adt_region(&self) -> Result<Region> {
        Ok(Region {
            base: self.args.device_tree_pa().ok_or("invalid ADT address")?,
            size: self.args.device_tree_len.into(),
        })
    }
    fn framebuffer(&self) -> Result<Option<Region>> {
        let v = self.args.video;
        if v.base_addr == 0 {
            return Ok(None);
        }
        let size = v.height.checked_mul(v.row_bytes).filter(|n| *n != 0).ok_or("unknown framebuffer span")?;
        v.base_addr.checked_add(size).ok_or("invalid framebuffer end")?;
        Ok(Some(Region { base: v.base_addr, size }))
    }
    fn boot_args(&self) -> Result<Region> {
        if self.hw.chip_id == 0x8132 {
            return self.args.boot_data_region(self.args_addr).ok_or("invalid boot data bounds");
        }
        Ok(Region { base: self.args_addr, size: BOOT_ARGS_MIN_LEN as u64 })
    }

    /// Find a scratch span only for this frame; it is never mapped by DART.
    pub fn staging(&self, len: usize) -> Result<Region> {
        if len < 64 || len > KEXEC_MAX_BYTES + MAX_FDT_SIZE {
            return Err("invalid kernel upload length");
        }
        let arena = self.arena()?;
        let live = [Some(self.stage1), Some(self.adt_region()?), self.framebuffer()?, Some(self.boot_args()?)];
        let mut cursor = arena.base;
        loop {
            let base = cursor.checked_next_multiple_of(16384).ok_or("staging overflow")?;
            if !contains(arena, base, len as u64) {
                return Err("no staging span in qualified DRAM");
            }
            let end = base + len as u64;
            let next = live
                .iter()
                .flatten()
                .chain(self.hw.reserved.as_slice())
                .filter_map(|&r| overlap_end(base, end, r))
                .max();
            if let Some(after) = next {
                cursor = after;
                continue;
            }
            if reach(base, len as u64, true, Some(self.args), false).addr().is_none() {
                return Err("staging not writable");
            }
            return Ok(Region { base, size: len as u64 });
        }
    }

    /// The caller has checked the exact frame length and SHA-256. Keep scratch
    /// excluded while copying, including any override at the tail of the frame.
    /// An override FDT reaches the kernel unchanged, without the `origin` marker.
    pub fn prepare(&self, payload: &[u8], scratch: Region, origin: Origin) -> Result<Handoff> {
        let arena = self.arena()?;
        let h = ImageHeader::parse(payload).map_err(|_| "invalid ARM64 Image header")?;
        let len = h.image_size as usize;
        if h.flags & 7 != 4
            || h.text_offset & 0x3fff != 0
            || !h.code0_is_branch()
            || !(64..=KEXEC_MAX_BYTES).contains(&len)
        {
            return Err("expected little-endian 16 KiB ARM64 Image");
        }
        let (image, tail) = payload.split_at(len.min(payload.len()));
        if !(4..image.len() as i64).contains(&h.branch_target()) {
            return Err("Image branch outside file");
        }
        let boot_args = self.boot_args()?;
        let tree = if tail.is_empty() {
            None
        } else {
            if tail.len() > MAX_FDT_SIZE || tail.get(20..24) != Some(&17u32.to_be_bytes()) {
                return Err("invalid FDT v17 size/version");
            }
            let dt = DtbView::parse(tail).map_err(|_| "invalid FDT")?;
            let info = ApplePlatformInfo::from_dtb(&dt).ok_or("expected Apple FDT")?;
            if dt.total_size() != tail.len()
                || !dt.all_compatibles().any(|c| {
                    c.strip_prefix("apple,t").and_then(|s| u32::from_str_radix(s, 16).ok()) == Some(self.hw.chip_id)
                })
                || info.reserved_memory.dropped != 0
            {
                return Err("override FDT does not match hardware");
            }
            check_memory(
                &info,
                Region { base: self.args.phys_base, size: self.args.mem_size },
                self.hw.reserved.as_slice().iter().copied().chain(self.framebuffer()?)
                    .chain((self.hw.chip_id == 0x8132).then_some(boot_args)),
            )?;
            Some(info)
        };
        let mut occupied = [Region::default(); 2 * DTB_MAX_REGIONS + 2];
        let mut count = 0;
        for &r in self
            .hw
            .reserved
            .as_slice()
            .iter()
            .chain(tree.as_ref().into_iter().flat_map(|t| t.reserved_memory.as_slice()))
        {
            occupied[count] = r;
            count += 1;
        }
        occupied[count..count + 2].copy_from_slice(&[scratch, boot_args]);
        let fdt_capacity = if tail.is_empty() { MAX_FDT_SIZE } else { tail.len() };
        let at = choose_chainload_placement(
            arena,
            h.image_size,
            fdt_capacity as u64,
            self.stage1,
            self.adt_region()?,
            self.framebuffer()?,
            &occupied[..count + 2],
        )
        .map_err(|_| "no disjoint Image/FDT placement")?;
        for (pa, size) in [(at.kernel_pa, len), (at.fdt_pa, fdt_capacity)] {
            if reach(pa, size as u64, true, Some(self.args), false).addr().is_none() {
                return Err("chainload destination not writable");
            }
        }
        // Both destinations are within the qualified arena; neither aliases a live object or one another.
        let fdt = unsafe { core::slice::from_raw_parts_mut(at.fdt_pa as *mut u8, fdt_capacity) };
        let fdt_size = if tail.is_empty() {
            let fb = self.args.simple_framebuffer().map(|f| AdtBootFb {
                phys_base: f.phys_base,
                width: f.width,
                height: f.height,
                stride: f.stride,
                format: f.format,
            });
            let (secondary_entry_pa, secondary_park_pa) = crate::entry::secondary_handoff_pas();
            synthesize_apple_fdt_for_stage1(
                &self.adt,
                fb,
                self.args.phys_base,
                self.args.mem_size,
                &[self.stage1, self.adt_region()?, boot_args],
                Stage1Chosen {
                    smp: Some(Stage1SmpHandoff { secondary_entry_pa, secondary_park_pa }),
                    usb_hotload: origin == Origin::UsbHotload,
                },
                fdt,
            )
            .map_err(|_| "FDT synthesis failed")?
        } else {
            fdt.copy_from_slice(tail);
            tail.len()
        };
        let kernel = unsafe { core::slice::from_raw_parts_mut(at.kernel_pa as *mut u8, len) };
        kernel[..image.len()].copy_from_slice(image);
        kernel[image.len()..].fill(0);
        Ok(Handoff { kernel: at.kernel_pa, fdt: at.fdt_pa, len, fdt_size })
    }
}

pub struct Handoff {
    kernel: u64,
    fdt: u64,
    len: usize,
    fdt_size: usize,
}
impl Handoff {
    /// Called only on the matching successful Bulk IN completion, after DWC3 halt and DART flush.
    pub unsafe fn enter(self) -> ! {
        asm!("msr daifset, #0xf", options(nostack));
        let line = 4 << ((arch::ctr_el0() >> 16) & 15);
        for (base, size) in [(self.kernel, self.len), (self.fdt, self.fdt_size)] {
            let start = base & !(line as u64 - 1);
            for at in (start..base + size as u64).step_by(line) {
                asm!("dc civac, {}", in(reg) at, options(nostack));
            }
        }
        asm!("dsb sy", "ic iallu", "dsb sy", "isb", "br x4",
            in("x0") self.fdt, in("x1") 0u64, in("x2") 0u64, in("x3") 0u64, in("x4") self.kernel, options(noreturn));
    }
}
