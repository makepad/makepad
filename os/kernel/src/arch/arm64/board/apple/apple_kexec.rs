//! Validate an Apple Stage-2 Image and its memory handoff before acknowledging the upload.
use alloc::vec::Vec;
use makepad_os_apple_core::apple_adt::MAX_FDT_SIZE;
use makepad_os_apple_core::apple_silicon::{ApplePlatformInfo, WakeMethod, PAGE_SIZE_16K};
use makepad_os_core::arm64::ImageHeader;
use makepad_os_core::dtb::{DtbMemRegion, DtbView, DTB_MAX_REGIONS};
use makepad_os_core::kernel_verify::KEXEC_MAX_BYTES;

type Result<T> = core::result::Result<T, &'static str>;
const PAGE: u64 = PAGE_SIZE_16K as u64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmpKexecHandoff {
    pub park_page: DtbMemRegion,
    pub single_die: bool,
    pub releases: Vec<(u64, u64)>,
}

pub fn boot_mpidr_match_key(mpidr: u64, die_count: u32) -> u64 {
    if die_count <= 1 { mpidr & 0xffff } else { mpidr }
}

pub fn collect_secondary_cpus(info: &ApplePlatformInfo, boot_mpidr: u64) -> Vec<(u64, WakeMethod)> {
    let dies = info.aic.map_or(1, |a| a.die_count);
    let mut cpus = Vec::new();
    let boot = boot_mpidr_match_key(boot_mpidr, dies);
    info.visit_secondary_cpus(boot, |id, wake| {
        if boot_mpidr_match_key(id, dies) != boot { cpus.push((id, wake)); }
    });
    cpus
}

#[derive(Clone, Copy, Debug)]
pub struct AppleKexecPlan {
    pub trampoline_pa: u64,
    pub dst_pa: u64,
    pub src_pa: u64,
    pub copy_len: usize,
    pub dst_size: usize,
    pub fdt_pa: u64,
    pub fdt_len: usize,
    pub fdt_is_override: bool,
}

pub fn parse_stage2_kexec_payload(payload: &[u8]) -> Result<(&[u8], usize, Option<&[u8]>)> {
    let h = ImageHeader::parse(payload).map_err(|_| "invalid ARM64 Image header")?;
    if h.flags & 7 != 4 || h.text_offset & (PAGE - 1) != 0 || !h.code0_is_branch()
        || !(64..=KEXEC_MAX_BYTES as u64).contains(&h.image_size) {
        return Err("expected little-endian 16 KiB ARM64 Image");
    }
    let size = h.image_size as usize;
    let (image, tail) = payload.split_at(size.min(payload.len()));
    if !(4..image.len() as i64).contains(&h.branch_target()) { return Err("Image branch outside file"); }
    Ok((image, size.next_multiple_of(PAGE_SIZE_16K), (!tail.is_empty()).then_some(tail)))
}

fn end(r: DtbMemRegion) -> Result<u64> { r.base.checked_add(r.size).ok_or("physical region overflow") }
fn overlaps(a: DtbMemRegion, b: DtbMemRegion) -> Result<bool> {
    Ok(a.size != 0 && b.size != 0 && a.base < end(b)? && b.base < end(a)?)
}

// The banks may be unordered, adjacent, or overlapping. Advance only through covered bytes.
fn covered(mut cursor: u64, stop: u64, banks: &[DtbMemRegion]) -> bool {
    while cursor < stop {
        let Some(next) = banks.iter().filter(|r| r.base <= cursor).filter_map(|r| r.base.checked_add(r.size))
            .filter(|&hi| hi > cursor).max() else { return false };
        cursor = next;
    }
    true
}

pub fn validate_override_fdt(tail: &[u8], live_chip: u16, live_ram: &[DtbMemRegion], live_reserved: &[DtbMemRegion],
    live_fb: Option<DtbMemRegion>, park_page: Option<DtbMemRegion>) -> Result<([DtbMemRegion; DTB_MAX_REGIONS + 1], usize)> {
    if live_chip == 0 || tail.len() > MAX_FDT_SIZE || tail.get(20..24) != Some(&17u32.to_be_bytes()) {
        return Err("invalid override FDT size, chip or version");
    }
    let dt = DtbView::parse(tail).map_err(|_| "invalid override FDT")?;
    let info = ApplePlatformInfo::from_dtb(&dt).ok_or("expected Apple FDT")?;
    if dt.total_size() != tail.len() || !dt.all_compatibles().any(|c| {
        c.strip_prefix("apple,t").and_then(|s| u16::from_str_radix(s, 16).ok()) == Some(live_chip)
    }) || info.memory.dropped != 0 || info.reserved_memory.dropped != 0 || info.memory.is_empty() {
        return Err("override FDT does not match live hardware");
    }
    let mut avoid = [DtbMemRegion::default(); DTB_MAX_REGIONS + 1];
    let mut count = 0;
    for r in info.reserved_memory.as_slice().iter().copied().chain(info.simplefb.map(|f| DtbMemRegion { base: f.phys_base, size: f.size })) {
        end(r)?;
        avoid[count] = r;
        count += 1;
    }
    for &r in live_ram { end(r)?; }
    for &bank in info.memory.as_slice() {
        let hi = end(bank)?;
        if !covered(bank.base, hi, live_ram) { return Err("override RAM exceeds live RAM"); }
        for r in live_reserved.iter().copied().chain(live_fb) {
            let (lo, stop) = (r.base.max(bank.base), end(r)?.min(hi));
            let reservations = info.reserved_memory.as_slice();
            let kept = match park_page {
                Some(park) => covered(lo, stop.min(park.base), reservations) && covered(lo.max(end(park)?), stop, reservations),
                None => covered(lo, stop, reservations),
            };
            if !kept {
                return Err("override FDT omits a live reservation");
            }
        }
    }
    Ok((avoid, count))
}

// Resolve all CPU properties with the core parser before copying any structure tokens. A
// replacement is indexed by node order, independent of property order and of child nodes.
fn handoff_nodes(dt: &DtbView, h: &SmpKexecHandoff) -> Result<Vec<(usize, u64)>> {
    let mask = if h.single_die { 0xffff } else { u64::MAX };
    let mut matched = alloc::vec![0usize; h.releases.len()];
    let mut nodes = Vec::new();
    let mut error = None;
    let mut ordinal = 0;
    dt.find_node(|n| {
        let mut release = None;
        if n.depth == 2 && n.parent_name() == "cpus" && n.name == "cpu"
            && n.prop("status").is_none_or(|p| matches!(p.as_str(), Some("ok" | "okay"))) {
            if !(1..=2).contains(&n.addr_cells) || n.size_cells > 2 {
                error = Some("invalid CPU register cells");
                return true;
            }
            if let Some((id, _)) = n.reg(0) {
                for (idx, &(mpidr, pa)) in h.releases.iter().enumerate() {
                    if id & mask == mpidr & mask {
                        matched[idx] += 1;
                        if release.replace(pa).is_some() || matched[idx] > 1 {
                            error = Some("duplicate CPU node in handoff FDT");
                            return true;
                        }
                    }
                }
            }
        }
        if let Some(pa) = release { nodes.push((ordinal, pa)); }
        ordinal += 1;
        false
    });
    if let Some(e) = error { return Err(e); }
    if matched.iter().any(|&count| count != 1) { return Err("handoff FDT omits a parked CPU"); }
    Ok(nodes)
}

fn fdt_word(bytes: &[u8], off: usize) -> Result<u32> {
    let b = bytes.get(off..off + 4).ok_or("short FDT word")?;
    Ok(u32::from_be_bytes(b.try_into().unwrap()))
}

fn intern_name(strings: &mut Vec<u8>, nul_name: &[u8]) -> u32 {
    if let Some(i) = strings.windows(nul_name.len()).position(|s| s == nul_name) { return i as u32; }
    let off = strings.len();
    strings.extend_from_slice(nul_name);
    off as u32
}

fn write_prop(out: &mut Vec<u8>, name: u32, data: &[u8]) {
    for word in [3, data.len() as u32, name] { out.extend(word.to_be_bytes()); }
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

pub fn patch_handoff_fdt(src: &[u8], h: &SmpKexecHandoff) -> Result<Vec<u8>> {
    let dt = DtbView::parse(src).map_err(|_| "invalid handoff FDT")?;
    if dt.total_size() > MAX_FDT_SIZE || fdt_word(src, 20)? != 17 { return Err("expected v17 handoff FDT"); }
    let src = &src[..dt.total_size()];
    let park = h.park_page;
    if park.base == 0 || park.base % PAGE != 0 || park.size != PAGE { return Err("invalid park page"); }
    let mut nodes = handoff_nodes(&dt, h)?.into_iter().peekable();
    let mut ordinal = 0;
    let structure = fdt_word(src, 8)? as usize;
    let strings_off = fdt_word(src, 12)? as usize;
    let strings_len = fdt_word(src, 32)? as usize;
    let names = src.get(strings_off..strings_off + strings_len).ok_or("invalid FDT strings")?;
    let mut strings = names.to_vec();
    let method = intern_name(&mut strings, b"enable-method\0");
    let addr = intern_name(&mut strings, b"cpu-release-addr\0");
    let mut out = alloc::vec![0; 40];
    let reserve = fdt_word(src, 16)? as usize;
    if reserve < 40 || reserve % 8 != 0 { return Err("invalid memory reservation block"); }
    let mut reservations = Vec::new();
    let mut entries = src.get(reserve..structure).ok_or("invalid memory reservation block")?.chunks_exact(16);
    loop {
        let entry = entries.next().ok_or("unterminated memory reservations")?;
        let r = DtbMemRegion { base: u64::from_be_bytes(entry[..8].try_into().unwrap()),
            size: u64::from_be_bytes(entry[8..].try_into().unwrap()) };
        if r.base == 0 && r.size == 0 { break; }
        end(r)?;
        reservations.push(r);
        out.extend(entry);
    }
    if !covered(park.base, end(park)?, &reservations) {
        out.extend(park.base.to_be_bytes());
        out.extend(park.size.to_be_bytes());
    }
    out.extend([0; 16]);
    let struct_off = out.len();
    let tokens = &src[structure..structure + fdt_word(src, 36)? as usize]; // Validated by DtbView.
    let mut pos = 0;
    let mut release: Option<u64> = None;
    loop {
        let from = pos;
        let tag = fdt_word(tokens, pos)?;
        pos += 4;
        if matches!(tag, 1 | 2) {
            if let Some(pa) = release.take() {
                write_prop(&mut out, method, b"spin-table\0");
                write_prop(&mut out, addr, &pa.to_be_bytes());
            }
        }
        match tag {
            1 => {
                let nul = tokens[pos..].iter().position(|&b| b == 0).ok_or("unterminated node")?;
                pos = (pos + nul + 1).next_multiple_of(4);
                release = nodes.next_if(|&(index, _)| index == ordinal).map(|(_, pa)| pa);
                ordinal += 1;
            }
            3 => {
                let len = fdt_word(tokens, pos)? as usize;
                let name = fdt_word(tokens, pos + 4)? as usize;
                pos += 8 + len.next_multiple_of(4);
                if release.is_some() && names.get(name..).is_some_and(|s| {
                    s.starts_with(b"enable-method\0") || s.starts_with(b"cpu-release-addr\0")
                }) {
                    continue;
                }
            }
            2 | 4 | 9 => {}
            _ => return Err("invalid FDT token"),
        }
        out.extend(tokens.get(from..pos).ok_or("truncated FDT token")?);
        if tag == 9 { break; }
    }
    let new_strings = out.len();
    out.extend(&strings);
    if out.len() > MAX_FDT_SIZE { return Err("patched FDT too large"); }
    let header = [0xd00dfeed, out.len() as u32, struct_off as u32, new_strings as u32, 40, 17, 16,
        fdt_word(src, 28)?, strings.len() as u32, (new_strings - struct_off) as u32];
    for (dst, v) in out[..40].chunks_exact_mut(4).zip(header) { dst.copy_from_slice(&v.to_be_bytes()); }
    let patched = DtbView::parse(&out).map_err(|_| "invalid patched FDT")?;
    if patched.reserved_regions().dropped != 0 { return Err("too many handoff reservations"); }
    Ok(out)
}

pub fn select_disjoint_slot(size: u64, align: u64, usable: &[DtbMemRegion], occupied: &[DtbMemRegion]) -> Option<u64> {
    if size == 0 || !align.is_power_of_two() { return None; }
    for &r in usable {
        let hi = end(r).ok()?;
        let Some(mut lo) = r.base.max(1).checked_next_multiple_of(align) else { continue };
        while hi.checked_sub(lo).is_some_and(|available| available >= size) {
            let candidate = DtbMemRegion { base: lo, size };
            let mut next = lo;
            for &used in occupied {
                if overlaps(candidate, used).ok()? { next = next.max(end(used).ok()?); }
            }
            if next == lo { return Some(lo); }
            let Some(aligned) = next.checked_next_multiple_of(align) else { break };
            lo = aligned;
        }
    }
    None
}

pub fn verify_plan_disjoint(p: &AppleKexecPlan, kernel: DtbMemRegion, reserved: &[DtbMemRegion]) -> Result<()> {
    if p.trampoline_pa == 0 || p.dst_pa == 0 || (p.trampoline_pa | p.dst_pa) & (PAGE - 1) != 0
        || p.src_pa == 0 || p.fdt_pa == 0 || p.fdt_pa & 7 != 0 || !(64..=p.dst_size).contains(&p.copy_len)
        || p.dst_size > KEXEC_MAX_BYTES || !(1..=MAX_FDT_SIZE).contains(&p.fdt_len) || kernel.size == 0 {
        return Err("invalid kexec placement");
    }
    let base = kernel.base & !(PAGE - 1);
    let hi = end(kernel)?.checked_next_multiple_of(PAGE).ok_or("kernel end overflow")?;
    let ranges = [DtbMemRegion { base: p.dst_pa, size: p.dst_size as u64 },
        DtbMemRegion { base: p.fdt_pa, size: p.fdt_len as u64 },
        DtbMemRegion { base: p.trampoline_pa, size: PAGE },
        DtbMemRegion { base: p.src_pa, size: p.copy_len as u64 },
        DtbMemRegion { base, size: hi - base }];
    for (i, &r) in ranges.iter().enumerate() {
        end(r)?;
        for &s in &ranges[..i] { if overlaps(r, s)? { return Err("kexec objects overlap"); } }
        if i < 3 {
            for &s in reserved { if overlaps(r, s)? { return Err("kexec object intersects reserved memory"); } }
        }
    }
    Ok(())
}

#[cfg(all(target_arch = "aarch64", target_os = "none"))]
pub(super) use hardware::{exec_arm64_image, Prepared};
#[cfg(all(target_arch = "aarch64", target_os = "none"))]
mod hardware {
    use super::*;
    use super::super::{apple_boot::{apple_hw::{dcache_clean_range, dma_sync}, KexecRx}, apple_mmu, mm_heap, mmu::phys_to_virt, timer};
    use alloc::vec::Vec;
    use core::arch::{asm, global_asm};
    use core::mem::ManuallyDrop;
    use makepad_os_core::hal::HalError;

    struct Block { pa: u64, order: usize }
    impl Drop for Block {
        fn drop(&mut self) { mm_heap::free_frames(self.pa, self.order); }
    }

    fn alloc_disjoint_buddy(order: usize, avoid: &[DtbMemRegion], check_ttbr0: bool) -> Result<Block> {
        let size = (mm_heap::PAGE << order) as u64;
        let mut skipped: Vec<Block> = Vec::new();
        for _ in 0..4096 {
            let pa = mm_heap::alloc_frames(order).ok_or("no disjoint buddy block")?;
            let block = Block { pa, order };
            if select_disjoint_slot(size, PAGE, &[DtbMemRegion { base: pa, size }], avoid) == Some(pa) {
                if !check_ttbr0 { return Ok(block); }
                unsafe { core::ptr::write_bytes(phys_to_virt(pa) as *mut u8, 0, PAGE_SIZE_16K); }
                match apple_mmu::map_ttbr0_trampoline(pa) {
                    Ok(()) => return Ok(block),
                    Err(HalError::AlreadyMapped) => {}
                    Err(_) => return Err("cannot install identity trampoline"),
                }
            }
            skipped.try_reserve(1).map_err(|_| "no memory for disjoint placement search")?;
            skipped.push(block);
        }
        Err("no disjoint kexec placement")
    }

    extern "C" { static apple_kexec_trampoline: u8; static apple_kexec_trampoline_end: u8; }

    pub struct Prepared {
        plan: AppleKexecPlan,
        src_order: usize,
        dst_order: usize,
        fdt_order: Option<usize>,
    }

    impl Prepared {
        /// Staging stays RAII-owned across every validation and allocation failure.
        pub fn new(mut staging: KexecRx, chip: u16, ram: &[DtbMemRegion], reserved: &[DtbMemRegion],
            fb: Option<DtbMemRegion>, smp_handoff: Option<&SmpKexecHandoff>) -> Result<Self> {
            let src_pa = staging.pa();
            let (image, dst_size, override_fdt) = parse_stage2_kexec_payload(staging.bytes())?;
            let park = smp_handoff.map(|h| h.park_page);
            let (avoid, n) = match override_fdt {
                Some(tail) => validate_override_fdt(tail, chip, ram, reserved, fb, park)?,
                None => ([DtbMemRegion::default(); DTB_MAX_REGIONS + 1], 0),
            };
            let mut avoided = avoid[..n].to_vec();
            avoided.extend(park);
            let avoid = avoided.as_slice();
            let patched = smp_handoff.map(|h| {
                let live_or_override = override_fdt.unwrap_or_else(|| unsafe {
                    core::slice::from_raw_parts(apple_mmu::fdt_va() as *const u8, apple_mmu::fdt_region().size as usize)
                });
                patch_handoff_fdt(live_or_override, h)
            }).transpose()?;
            let override_fdt = patched.as_deref().or(override_fdt);
            let dst = alloc_disjoint_buddy(mm_heap::order_for(dst_size, PAGE_SIZE_16K), avoid, false)?;
            let fdt = override_fdt.map(|tail| {
                let b = alloc_disjoint_buddy(mm_heap::order_for(tail.len(), PAGE_SIZE_16K), avoid, false)?;
                unsafe { core::ptr::copy_nonoverlapping(tail.as_ptr(), phys_to_virt(b.pa) as *mut u8, tail.len()) };
                Ok::<_, &'static str>(b)
            }).transpose()?;
            let tree = fdt.as_ref().zip(override_fdt).map_or_else(apple_mmu::fdt_region, |(b, tail)| DtbMemRegion {
                base: b.pa, size: tail.len() as u64,
            });
            let start = core::ptr::addr_of!(apple_kexec_trampoline);
            let len = (core::ptr::addr_of!(apple_kexec_trampoline_end) as usize).checked_sub(start as usize)
                .filter(|&n| n != 0 && n <= PAGE_SIZE_16K).ok_or("invalid trampoline size")?;
            let tramp = alloc_disjoint_buddy(apple_mmu::PAGE_16K_ORDER, avoid, true)?;
            let plan = AppleKexecPlan { trampoline_pa: tramp.pa, dst_pa: dst.pa, dst_size, src_pa,
                copy_len: image.len(), fdt_pa: tree.base, fdt_len: tree.size as usize, fdt_is_override: fdt.is_some() };
            let kernel = DtbMemRegion { base: apple_mmu::kernel_pa(), size: apple_mmu::kernel_image_len() };
            let verified = verify_plan_disjoint(&plan, kernel, reserved).and_then(|_| verify_plan_disjoint(&plan, kernel, avoid))
                .and_then(|_| verify_plan_disjoint(&plan, kernel, fb.as_slice()));
            if let Err(e) = verified {
                assert_eq!(apple_mmu::unmap_page(tramp.pa), Ok(tramp.pa));
                return Err(e);
            }
            let va = phys_to_virt(tramp.pa);
            unsafe {
                // A flat Image can omit its BSS. Leave the entire runtime extent initialized.
                core::ptr::write_bytes((phys_to_virt(dst.pa) as *mut u8).add(image.len()), 0, dst_size - image.len());
                core::ptr::copy_nonoverlapping(start, va as *mut u8, len);
            }
            // TTBR0 walks are disabled until handoff. Sync through the live alias now;
            // the final IALLU below also invalidates the future identity alias.
            apple_mmu::sync_jit_icache(va, va, len);
            let (_, src_order, _) = staging.into_raw();
            let prepared = Self { plan, src_order, dst_order: dst.order, fdt_order: fdt.as_ref().map(|b| b.order) };
            core::mem::forget((tramp, dst, fdt));
            Ok(prepared)
        }

        fn into_raw(self) -> AppleKexecPlan { ManuallyDrop::new(self).plan }
    }

    impl Drop for Prepared {
        fn drop(&mut self) {
            let p = self.plan;
            assert_eq!(apple_mmu::unmap_page(p.trampoline_pa), Ok(p.trampoline_pa));
            mm_heap::free_frames(p.trampoline_pa, apple_mmu::PAGE_16K_ORDER);
            mm_heap::free_frames(p.dst_pa, self.dst_order);
            if let Some(o) = self.fdt_order { mm_heap::free_frames(p.fdt_pa, o); }
            mm_heap::free_frames(p.src_pa, self.src_order);
        }
    }

    pub fn exec_arm64_image(prepared: Prepared) -> ! {
        let p = prepared.into_raw();
        timer::stop();
        unsafe { asm!("msr daifset, #0xf", "isb", options(nostack)) };
        dma_sync(phys_to_virt(p.src_pa), p.copy_len);
        dma_sync(phys_to_virt(p.dst_pa), p.dst_size);
        dma_sync(phys_to_virt(p.trampoline_pa), PAGE_SIZE_16K);
        if p.fdt_is_override { dma_sync(phys_to_virt(p.fdt_pa), p.fdt_len); }
        else { dcache_clean_range(apple_mmu::fdt_va(), p.fdt_len); }
        unsafe {
            asm!("mrs x9, tcr_el1", "bic x9, x9, #0x80", "msr tcr_el1, x9", "isb", "tlbi vmalle1",
                "ic iallu", "dsb sy", "isb", "br x4", in("x0") p.dst_pa, in("x1") p.src_pa,
                in("x2") p.copy_len, in("x3") p.fdt_pa, in("x4") p.trampoline_pa, options(noreturn));
        }
    }

    // Only relative branches and registers from here through the destination's entry.
    global_asm!(r#"
        .text
        .balign 64
        .global apple_kexec_trampoline
    apple_kexec_trampoline:
        mov x8, x0
        mov x9, x2
        mrs x4, sctlr_el1
        bic x4, x4, #1
        bic x4, x4, #4
        bic x4, x4, #0x1000
        dsb sy
        msr sctlr_el1, x4
        isb
        tlbi vmalle1
        dsb sy
        isb
        orr x4, x0, x1
        tst x4, #7
        b.ne 2f
    1:  cmp x2, #8
        b.lo 2f
        ldr x4, [x1], #8
        str x4, [x0], #8
        sub x2, x2, #8
        b 1b
    2:  cbz x2, 4f
    3:  ldrb w4, [x1], #1
        strb w4, [x0], #1
        subs x2, x2, #1
        b.ne 3b
    4:  dsb sy
        mrs x5, ctr_el0
        ubfx x5, x5, #16, #4
        mov x6, #4
        lsl x6, x6, x5
        sub x4, x6, #1
        bic x5, x8, x4
        add x7, x8, x9
    5:  dc civac, x5
        add x5, x5, x6
        cmp x5, x7
        b.lo 5b
        dsb sy
        ic iallu
        dsb sy
        isb
        mov x0, x3
        mov x1, xzr
        mov x2, xzr
        mov x3, xzr
        br x8
        .global apple_kexec_trampoline_end
    apple_kexec_trampoline_end:
    "#);
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::arm64::branch_to;

    // A v17 tree with one bank and two header reservations (the latter represent an
    // extra reservation in the override). Keep the fixture independent of board firmware.
    fn tree(bank: DtbMemRegion, protected: &[DtbMemRegion]) -> Vec<u8> {
        tree_with_cpus(bank, protected, &[], 2)
    }

    fn tree_with_cpus(bank: DtbMemRegion, protected: &[DtbMemRegion], cpus: &[(u64, &str)], cells: u32) -> Vec<u8> {
        fn word(bytes: &mut Vec<u8>, value: u32) { bytes.extend(value.to_be_bytes()); }
        fn node(bytes: &mut Vec<u8>, name: &str) {
            word(bytes, 1);
            bytes.extend(name.as_bytes());
            bytes.push(0);
            bytes.resize(bytes.len().next_multiple_of(4), 0);
        }
        let mut b = vec![0; 40];
        for r in protected { b.extend(r.base.to_be_bytes()); b.extend(r.size.to_be_bytes()); }
        b.extend([0; 16]);
        let structure = b.len();
        let mut names = Vec::new();
        let mut prop = |b: &mut Vec<u8>, name: &str, data: &[u8]| {
            word(b, 3);
            word(b, data.len() as u32);
            word(b, names.len() as u32);
            names.extend(name.as_bytes());
            names.push(0);
            b.extend(data);
            b.resize(b.len().next_multiple_of(4), 0);
        };
        node(&mut b, "");
        prop(&mut b, "compatible", b"apple,t8132\0");
        prop(&mut b, "#address-cells", &2u32.to_be_bytes());
        prop(&mut b, "#size-cells", &2u32.to_be_bytes());
        node(&mut b, "memory");
        prop(&mut b, "device_type", b"memory\0");
        prop(&mut b, "reg", &[bank.base.to_be_bytes(), bank.size.to_be_bytes()].concat());
        word(&mut b, 2);
        if !cpus.is_empty() {
            node(&mut b, "cpus");
            prop(&mut b, "#address-cells", &cells.to_be_bytes());
            prop(&mut b, "#size-cells", &0u32.to_be_bytes());
            for &(id, status) in cpus {
                node(&mut b, &format!("cpu@{id:x}"));
                prop(&mut b, "device_type", b"cpu\0");
                // The native override has no spin-table strings or release addresses.
                prop(&mut b, "reg", &id.to_be_bytes()[8 - 4 * cells as usize..]);
                if !status.is_empty() { prop(&mut b, "status", &[status.as_bytes(), &[0]].concat()); }
                if id == 0 { node(&mut b, "cache"); word(&mut b, 2); }
                word(&mut b, 2);
            }
            word(&mut b, 2);
        }
        for v in [2, 9] { word(&mut b, v); }
        let strings = b.len();
        b.extend(&names);
        let header = [0xd00dfeed, b.len() as u32, structure as u32, strings as u32, 40, 17, 16, 0, names.len() as u32,
            (strings - structure) as u32];
        for (dst, v) in b.chunks_exact_mut(4).zip(header) { dst.copy_from_slice(&v.to_be_bytes()); }
        b
    }

    #[test]
    fn m2_smp_aff2_single_die_filter_skips_cpu6_and_yields_nine_secondaries() {
        let ids = [0, 1, 2, 3, 4, 5, 0x100, 0x101, 0x102, 0x103];
        let tree = tree_with_cpus(DtbMemRegion { base: PAGE, size: 16 * PAGE }, &[], &ids.map(|id| (id, "")), 2);
        let dt = DtbView::parse(&tree).unwrap();
        let info = ApplePlatformInfo::from_dtb(&dt).unwrap();
        let boot = 0x8001_0100 & 0xff_00ff_ffff;
        assert_eq!(boot_mpidr_match_key(boot, 1), 0x100);
        assert_eq!(boot_mpidr_match_key(boot, 2), 0x1_0100);
        let cpus = collect_secondary_cpus(&info, boot);
        assert_eq!(cpus.iter().map(|&(id, _)| id).collect::<Vec<_>>(), [0, 1, 2, 3, 4, 5, 0x101, 0x102, 0x103]);
    }

    #[test]
    fn m2_kexec_override_allows_omitted_park_page_but_rejects_missing_firmware_carveout() {
        let r = |i, n| DtbMemRegion { base: PAGE * i, size: PAGE * n };
        let bank = r(1, 16);
        let protected = r(2, 3);
        let park = r(3, 1);
        let check = |regions: &[DtbMemRegion], park| validate_override_fdt(&tree(bank, regions), 0x8132, &[bank], &[protected], None, park);
        assert!(check(&[r(2, 1), r(4, 1)], Some(park)).is_ok());
        assert!(check(&[r(2, 1), r(4, 1)], None).is_err());
        assert!(check(&[r(4, 1)], Some(park)).is_err());
        assert!(check(&[r(2, 1)], Some(park)).is_err());
    }

    #[test]
    fn m2_kexec_patch_handoff_fdt_idempotent_across_multi_kexec() {
        let bank = DtbMemRegion { base: PAGE, size: 32 * PAGE };
        let park = DtbMemRegion { base: 4 * PAGE, size: PAGE };
        let release = park.base + 0x1008;
        let h = SmpKexecHandoff { park_page: park, single_die: true, releases: vec![(0, release), (0x101, release + 8)] };
        for cells in [1, 2] {
            let peers = [(0x100, ""), (0, "okay"), (0x1_0101, "ok")];
            let fresh = tree_with_cpus(bank, &[], &peers, cells);
            let one = patch_handoff_fdt(&fresh, &h).unwrap();
            let two = patch_handoff_fdt(&one, &h).unwrap();
            let reordered = tree_with_cpus(bank, &[], &[peers[2], peers[0], peers[1]], cells);
            let three = patch_handoff_fdt(&reordered, &h).unwrap();
            // A reordered boot can assign different slot numbers. Replace both old addresses.
            let mut swapped = h.clone();
            swapped.releases[0].1 = release + 8;
            swapped.releases[1].1 = release;
            let changed = patch_handoff_fdt(&one, &swapped).unwrap();
            assert_eq!(patch_handoff_fdt(&changed, &h).unwrap(), one);
            assert_ne!(changed, one);
            assert_eq!(one, two, "repeated keep-FDT is byte-identical");
            assert_eq!(two.len(), three.len(), "fresh override needs the same space");
            for image in [&one, &two, &three] {
                let dt = DtbView::parse(image).unwrap();
                assert_eq!(dt.reserved_regions().as_slice(), [park]);
                let cpu = |id| dt.find_node(|n| n.name == "cpu" && n.reg(0) == Some((id, 0))).unwrap();
                assert!(cpu(0x100).prop("cpu-release-addr").is_none());
                assert_eq!(WakeMethod::from_cpu_node(&cpu(0)), WakeMethod::SpinTable { release_pa: release });
                assert_eq!(WakeMethod::from_cpu_node(&cpu(0x1_0101)), WakeMethod::SpinTable { release_pa: release + 8 });
            }
        }
        for missing in [&[][..], &[(0, ""), (0x101, "disabled")]] {
            assert_eq!(patch_handoff_fdt(&tree_with_cpus(bank, &[], missing, 2), &h), Err("handoff FDT omits a parked CPU"));
        }
        let duplicate = tree_with_cpus(bank, &[], &[(0, ""), (0x101, ""), (0x1_0101, "")], 2);
        assert_eq!(patch_handoff_fdt(&duplicate, &h), Err("duplicate CPU node in handoff FDT"));
        let mut repeated_release = h.clone();
        repeated_release.releases.push((0x1_0000, release + 16));
        assert!(patch_handoff_fdt(&duplicate, &repeated_release).is_err());
        let plan = AppleKexecPlan { trampoline_pa: 2 * PAGE, dst_pa: park.base, src_pa: 6 * PAGE, copy_len: 64,
            dst_size: PAGE as usize, fdt_pa: 7 * PAGE, fdt_len: 200, fdt_is_override: true };
        let kernel = DtbMemRegion { base: 8 * PAGE, size: PAGE };
        assert!(verify_plan_disjoint(&plan, kernel, &[]).is_ok());
        assert!(verify_plan_disjoint(&plan, kernel, &[park]).is_err());
    }

    #[test]
    fn m1_kexec_slot_selection_disjoint_from_kernel_src_fdt_trampoline_and_carveouts() {
        let base = 1 << 40;
        let r = |i: u64, n| DtbMemRegion { base: base + i * PAGE, size: n * PAGE };
        let ram = [r(4, 12), r(0, 4)];
        let kernel = r(0, 2);
        let protected = [r(7, 1), r(8, 1)];
        let blob = tree(r(0, 16), &protected);
        let check = |data: &[u8], chip, banks: &[DtbMemRegion]| validate_override_fdt(data, chip, banks, &protected[..1], None, None);
        let (avoid, n) = check(&blob, 0x8132, &ram).unwrap();
        assert_eq!(&avoid[..n], protected.as_slice());
        assert!(check(&blob, 0, &ram).is_err());
        assert!(check(&blob, 0x8112, &ram).is_err());
        assert!(check(&blob, 0x8132, &ram[..1]).is_err());
        assert!(check(&tree(r(0, 16), &protected[1..]), 0x8132, &ram).is_err());
        assert!(validate_override_fdt(&blob, 0x8132, &ram, &protected, Some(r(10, 1)), None).is_err());
        assert!(check(&vec![0; MAX_FDT_SIZE + 1], 0x8132, &ram).is_err());

        let h = ImageHeader { code0: branch_to(4), text_offset: 0, image_size: 80, flags: 4 };
        let mut file = h.encode().to_vec();
        let (short, capacity, tail) = parse_stage2_kexec_payload(&file).unwrap();
        assert_eq!((short.len(), capacity, tail), (64, PAGE_SIZE_16K, None));
        file.resize(80, 0);
        file.extend(&blob);
        let (image, capacity, tail) = parse_stage2_kexec_payload(&file).unwrap();
        assert_eq!((image.len(), capacity, tail), (80, PAGE_SIZE_16K, Some(blob.as_slice())));
        for invalid in [ImageHeader { code0: branch_to(64), ..h }, ImageHeader { flags: 2, ..h },
            ImageHeader { text_offset: 4, ..h }, ImageHeader { code0: 0, ..h },
            ImageHeader { image_size: KEXEC_MAX_BYTES as u64 + 1, ..h }] {
            assert!(parse_stage2_kexec_payload(&invalid.encode()).is_err());
        }

        let dst = select_disjoint_slot(PAGE, PAGE, &[r(0, 16)], &[r(0, 2), r(3, 2), r(2, 1)]).unwrap();
        assert_eq!(dst, r(5, 1).base);
        let p = AppleKexecPlan { dst_pa: dst, dst_size: PAGE_SIZE_16K, src_pa: r(2, 1).base, copy_len: 80,
            fdt_pa: r(3, 1).base + 8, fdt_len: blob.len(), trampoline_pa: r(4, 1).base, fdt_is_override: true };
        assert!(p.fdt_is_override);
        verify_plan_disjoint(&p, kernel, &avoid[..n]).unwrap();
        for bad in [AppleKexecPlan { dst_pa: dst + 4096, ..p }, AppleKexecPlan { trampoline_pa: dst + 4096, ..p },
            AppleKexecPlan { dst_pa: kernel.base, ..p }, AppleKexecPlan { dst_pa: p.src_pa, ..p },
            AppleKexecPlan { dst_pa: p.fdt_pa - 8, ..p }, AppleKexecPlan { dst_pa: p.trampoline_pa, ..p },
            AppleKexecPlan { src_pa: p.trampoline_pa + PAGE - 16, ..p }, AppleKexecPlan { fdt_pa: u64::MAX - 7, ..p },
            AppleKexecPlan { dst_pa: protected[0].base, ..p }, AppleKexecPlan { dst_pa: protected[1].base, ..p }] {
            assert!(verify_plan_disjoint(&bad, kernel, &avoid[..n]).is_err(), "{bad:?}");
        }
    }
}
