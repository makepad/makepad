//! Immutable recovery entry for the DHO900. Core 0 owns all hardware until handoff.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod entry;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
use bare::stage1_main;

#[cfg(not(target_os = "none"))]
fn main() {
    eprintln!("Build makepados-stage1 for aarch64-unknown-none to produce the boot image.");
}

#[cfg(all(target_os = "none", target_arch = "aarch64"))]
mod bare {
    extern crate alloc;
    use alloc::vec::Vec;
    use core::{
        alloc::{GlobalAlloc, Layout},
        arch::asm,
        cell::UnsafeCell,
        fmt::{self, Write},
        panic::PanicInfo,
        ptr, slice,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use dho900_input::frontpanel::{Leds, BAUD};
    use dho900_stage1::{
        configure_uart0_panel, mkplz4_container_len, mkplz4_table_end, patch_stage2_dtb, poll_front_panel_escape, range_in_ram_outside_tz,
        readable_dtb, select_patched_dtb_pa, stage1_rx_range, stage2_slot_in_ram, FALLBACK_RAMDISK_PA, MMIO_START,
        STAGE2_MAX_BYTES, TRUSTZONE_BASE, TRUSTZONE_END,
    };
    use makepad_os_core::{
        arm64::{ImageHeader, IMAGE_HEADER_LEN, PAGE_SIZE, PSCI_SYSTEM_RESET},
        dtb::{DtbMemRegion, DtbView},
        lz4_boot::{decompress_image, parse_header, MKPLZ4_HEADER_LEN},
    };
    use makepad_os_rk3399_soc::{
        boot_control::{self, BootReason, StrikeOutcome},
        dwmmc::{DwMmc, ParmTable, SDMMC_BASE},
        gpio::{dho900, Gpio},
        mmio::MmioSpace,
        tsadc_pwm_wdt::{beep, Watchdog, WDT_BASE, WDT_CCVR},
        uart::{Uart, LSR, LSR_THRE, RBR_THR_DLL, UART0_BASE, UART2_BASE, UART_CLK_HZ},
    };

    const HEAP_BYTES: usize = 256 << 10;
    #[repr(align(16))]
    struct Heap(UnsafeCell<[u8; HEAP_BYTES]>);
    // Each successful reservation grants exclusive access to a disjoint range for this boot.
    unsafe impl Sync for Heap {}
    static HEAP: Heap = Heap(UnsafeCell::new([0; HEAP_BYTES]));
    struct Bump(AtomicUsize);
    #[global_allocator]
    static ALLOCATOR: Bump = Bump(AtomicUsize::new(0));

    unsafe impl GlobalAlloc for Bump {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let base = HEAP.0.get().cast::<u8>();
            let mut start = 0;
            let reserved = self.0.try_update(Ordering::Relaxed, Ordering::Relaxed, |offset| {
                start = (base as usize + offset).checked_next_multiple_of(layout.align())? - base as usize;
                start.checked_add(layout.size()).filter(|&end| end <= HEAP_BYTES)
            });
            if reserved.is_ok() {
                base.add(start)
            } else {
                ptr::null_mut()
            }
        }
        unsafe fn dealloc(&self, _: *mut u8, _: Layout) {}
    }

    #[derive(Copy, Clone)]
    struct PhysMmio;
    impl PhysMmio {
        fn ticks(self) -> u64 {
            let value;
            unsafe {
                asm!("isb", "mrs {}, cntvct_el0", out(reg) value, options(nomem, nostack, preserves_flags));
            }
            value
        }
        fn hz(self) -> u64 {
            let value: u64;
            unsafe {
                asm!("mrs {}, cntfrq_el0", out(reg) value, options(nomem, nostack, preserves_flags));
            }
            value
        }
    }
    impl MmioSpace for PhysMmio {
        fn read32(&self, addr: u64) -> u32 {
            // All callers are fixed RK3399 drivers in the TTBR0 device window.
            unsafe { (addr as *const u32).read_volatile() }
        }
        fn write32(&self, addr: u64, value: u32) {
            unsafe {
                (addr as *mut u32).write_volatile(value);
            }
        }
        fn now_us(&self) -> u64 {
            let ticks = self.ticks();
            let hz = self.hz();
            (ticks / hz) * 1_000_000 + (ticks % hz) * 1_000_000 / hz
        }
        fn delay_us(&self, us: u64) {
            let start = self.ticks();
            let wait = self.hz().saturating_mul(us).div_ceil(1_000_000);
            while self.ticks().wrapping_sub(start) < wait {
                core::hint::spin_loop();
            }
        }
    }

    // UART2 inherits its clock, pins and console baud from the loader. Neither a
    // missing UART nor a wedged transmitter may hold a safety action open.
    struct Tx {
        base: u64,
        since: u64,
    }
    impl Tx {
        fn new(base: u64) -> Self {
            Self {
                base,
                since: PhysMmio.now_us(),
            }
        }
        fn byte(&self, b: u8) -> fmt::Result {
            while PhysMmio.read32(self.base + LSR) & LSR_THRE == 0 {
                if PhysMmio.now_us().wrapping_sub(self.since) >= 20_000 {
                    return Err(fmt::Error);
                }
            }
            PhysMmio.write32(self.base + RBR_THR_DLL, b.into());
            Ok(())
        }
    }
    impl Write for Tx {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            for b in s.bytes() {
                self.byte(b)?;
            }
            Ok(())
        }
    }
    macro_rules! log {
        ($($arg:tt)*) => { let _ = writeln!(Tx::new(UART2_BASE), "[stage1] {}", format_args!($($arg)*)); }
    }

    static USE_HVC: AtomicBool = AtomicBool::new(false);
    fn psci_system_reset() -> ! {
        // If firmware returns unexpectedly, leave the armed hardware watchdog running.
        unsafe {
            let fid = u64::from(PSCI_SYSTEM_RESET);
            if USE_HVC.load(Ordering::Relaxed) {
                asm!("hvc #0", inout("x0") fid => _, inout("x1") 0u64 => _, inout("x2") 0u64 => _,
                     inout("x3") 0u64 => _, clobber_abi("C"), options(nostack));
            } else {
                asm!("smc #0", inout("x0") fid => _, inout("x1") 0u64 => _, inout("x2") 0u64 => _,
                     inout("x3") 0u64 => _, clobber_abi("C"), options(nostack));
            }
            loop {
                asm!("wfi", options(nomem, nostack));
            }
        }
    }

    #[panic_handler]
    fn panic(_: &PanicInfo) -> ! {
        psci_system_reset()
    }

    fn arm_watchdog(io: PhysMmio) -> Option<(Watchdog<PhysMmio>, u64)> {
        let wdt = Watchdog::new(io);
        wdt.start(1_000_000_000, 30_000).ok()?;
        wdt.kick();
        let freq = io.hz();
        if freq == 0 {
            return None;
        }
        let t0 = io.ticks();
        let count = io.read32(WDT_BASE + WDT_CCVR);
        io.delay_us(1000);
        let ticks = count.wrapping_sub(io.read32(WDT_BASE + WDT_CCVR));
        let elapsed = io.ticks().wrapping_sub(t0);
        if ticks == 0 || !wdt.is_running() {
            return None;
        }
        let measured_hz = (u64::from(ticks) * freq).checked_div(elapsed)?;
        let ms = wdt.start(measured_hz, 21_500).ok()?;
        wdt.kick();
        Some((wdt, ms))
    }

    fn panel_leds(panel: &mut Uart<PhysMmio>, leds: Leds) {
        let tx = Tx::new(UART0_BASE);
        for b in leds.frames().into_iter().flatten() {
            panel.tx.push(b);
        }
        while let Some(b) = panel.tx.pop() {
            if tx.byte(b).is_err() {
                break;
            }
        }
    }

    fn revert_and_reset(
        mmc: &mut DwMmc<PhysMmio>,
        table: &ParmTable,
        reason: BootReason,
        io: &PhysMmio,
        panel: Option<&mut Uart<PhysMmio>>,
    ) -> ! {
        let reverted = boot_control::revert_to_stock_android(mmc, table, reason, 0);
        if let Some(panel) = panel {
            panel_leds(panel, Leds(Leds::STOP));
        }
        let gpio = Gpio::new(*io);
        for i in 0..3 {
            let _ = beep(&gpio, io, 2000, 40);
            if i < 2 {
                io.delay_us(40_000);
            }
        }
        match reverted {
            Ok(_) => {
                log!("REVERTED TO STOCK RIGOL ANDROID");
            }
            Err(error) => {
                log!("stock revert failed: {error:?}");
            }
        }
        psci_system_reset()
    }

    type Span = (u64, u64);
    fn disjoint(a: Span, b: Span) -> bool {
        a.1 <= b.0 || b.1 <= a.0
    }

    extern "C" {
        static __kernel_start: u8;
        static __kernel_end: u8;
        fn stage1_kexec_trampoline();
    }

    // The firmware contract supplies a readable DTB in RAM. Before reading even the
    // header, exclude Stage-1 and every address the identity map treats as MMIO or TZ.
    unsafe fn firmware_dtb(pa: u64, stage1: Span) -> Option<&'static [u8]> {
        let readable = |len| {
            let end = pa.checked_add(len)?;
            (pa != 0
                && pa % 8 == 0
                && end <= MMIO_START
                && disjoint((pa, end), stage1)
                && disjoint((pa, end), (TRUSTZONE_BASE, TRUSTZONE_END)))
            .then_some(())
        };
        readable(8)?;
        let header = slice::from_raw_parts(pa as *const u8, 8);
        if header[..4] != 0xd00dfeedu32.to_be_bytes() {
            return None;
        }
        let len = u64::from(u32::from_be_bytes(header[4..8].try_into().ok()?));
        readable(len)?;
        (len >= 36).then(|| slice::from_raw_parts(pa as *const u8, len as usize))
    }

    // Read header, table and payload in that order. Never create a slice over a
    // guessed 48 MiB window, which could alias live memory or cross a RAM bank.
    unsafe fn factory_ramdisk<'a>(
        dtb: &DtbView,
        banks: &[DtbMemRegion],
        stage1: Span,
        input_dtb: Span,
    ) -> Result<(&'a [u8], Span), &'static str> {
        let declared = dtb.chosen_initrd();
        let chosen = dtb.top_level("chosen");
        if declared.is_none()
            && chosen.is_some_and(|n| n.prop("linux,initrd-start").is_some() || n.prop("linux,initrd-end").is_some())
        {
            return Err("invalid chosen initrd range");
        }
        let base = declared.map_or(FALLBACK_RAMDISK_PA, |r| r.0);
        let read = |len: usize| {
            let end = base.checked_add(len as u64)?;
            (base != 0
                && len as u64 <= STAGE2_MAX_BYTES
                && declared.is_none_or(|d| end <= d.1)
                && range_in_ram_outside_tz(base, len as u64, banks)
                && disjoint((base, end), stage1)
                && disjoint((base, end), input_dtb))
            .then(|| slice::from_raw_parts(base as *const u8, len))
        };
        let header = read(MKPLZ4_HEADER_LEN).ok_or("ramdisk header outside RAM")?;
        let table_end = mkplz4_table_end(header).ok_or("invalid MKPLZ401 header")?;
        let prefix = read(table_end).ok_or("ramdisk table outside RAM")?;
        let len = mkplz4_container_len(prefix).ok_or("invalid MKPLZ401 length")?;
        let image = read(len).ok_or("ramdisk payload outside RAM")?;
        let mut end = base + len as u64;
        if let Some((_, limit)) = declared {
            let padded = limit - base;
            if padded != len as u64 {
                if padded != (len as u64).next_multiple_of(4)
                    || read(padded as usize).is_none_or(|s| s[len..].iter().any(|&b| b != 0))
                {
                    return Err("invalid ramdisk padding");
                }
                end = limit;
            }
        }
        Ok((image, (base, end)))
    }

    struct Handoff {
        image: u64,
        ram_len: u64,
        dtb: u64,
        dtb_len: u64,
    }

    unsafe fn prepare_handoff(
        dtb: &DtbView,
        dtb_bytes: &[u8],
        stage1: Span,
        input_dtb: Span,
        strikes: u8,
        safe: bool,
    ) -> Result<Handoff, &'static str> {
        let banks = dtb.memory_regions();
        let reserved = dtb.reserved_regions();
        if reserved.dropped != 0 {
            return Err("incomplete DTB reserved-memory map");
        }
        let banks = banks.as_slice();
        let (compressed, ramdisk) = factory_ramdisk(dtb, banks, stage1, input_dtb)?;
        let file_len = parse_header(compressed, STAGE2_MAX_BYTES)
            .map_err(|_| "invalid MKPLZ401 table")?
            .uncompressed_len;
        if file_len < IMAGE_HEADER_LEN as u64 {
            return Err("short Stage-2 Image");
        }

        let rx = stage1_rx_range(stage1.0, stage1.1 - stage1.0).ok_or("invalid Stage-1 extent")?;
        let mut excluded = Vec::new();
        excluded
            .try_reserve_exact(reserved.len() + 8)
            .map_err(|_| "no memory for range list")?;
        excluded.extend([rx, input_dtb, ramdisk, (TRUSTZONE_BASE, TRUSTZONE_END)]);
        for r in reserved.as_slice() {
            excluded.push((r.base, r.base.checked_add(r.size).ok_or("invalid memory reservation")?));
        }

        let first = stage2_slot_in_ram(file_len, banks, &mut excluded).ok_or("no writable Stage-2 file slot")?;
        // This complete file span is in a writable RAM bank and disjoint from all
        // live inputs, including the allocator, the stack and the source container.
        let image = slice::from_raw_parts_mut(first as *mut u8, file_len as usize);
        decompress_image(compressed, image, STAGE2_MAX_BYTES).map_err(|_| "Stage-2 decompression or digest failed")?;
        let h = ImageHeader::parse(image).map_err(|_| "invalid ARM64 Image header")?;
        if h.text_offset != 0
            || !h.code0_is_branch()
            || !(64..file_len as i64).contains(&h.branch_target())
            || h.flags & 1 != 0
            || !(file_len..=STAGE2_MAX_BYTES).contains(&h.image_size)
        {
            return Err("invalid Stage-2 entry or RAM footprint");
        }
        // The flat Image omits BSS. If the verified header's full footprint
        // changes the choice, move the verified file between the disjoint slots.
        let pa = stage2_slot_in_ram(h.image_size, banks, &mut excluded).ok_or("no writable Stage-2 RAM slot")?;
        if pa != first {
            ptr::copy_nonoverlapping(image.as_ptr(), pa as *mut u8, image.len());
        }
        excluded.push((pa, pa + h.image_size.next_multiple_of(PAGE_SIZE)));

        let patched = patch_stage2_dtb(dtb_bytes, strikes, safe).ok_or("DTB patch failed")?;
        let dtb_len = patched.len() as u64;
        let dest = select_patched_dtb_pa(dtb_len, banks, &excluded).ok_or("no writable RAM for patched DTB")?;
        ptr::copy_nonoverlapping(patched.as_ptr(), dest as *mut u8, patched.len());
        Ok(Handoff {
            image: pa,
            ram_len: h.image_size,
            dtb: dest,
            dtb_len,
        })
    }

    unsafe fn clean_invalidate(pa: u64, len: u64) {
        let ctr: u64;
        asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
        let line = 4 << ((ctr >> 16) & 15);
        let mut at = pa & !(line - 1);
        while at < pa + len {
            asm!("dc civac, {}", in(reg) at, options(nostack, preserves_flags));
            at += line;
        }
    }

    pub(super) extern "C" fn stage1_main(dtb_pa: u64, stage1_pa: u64) -> ! {
        let io = PhysMmio;
        Gpio::new(io).set_output(dho900::FAN_POWER, true);
        let Some((wdt, ms)) = arm_watchdog(io) else {
            psci_system_reset()
        };
        log!("watchdog {ms} ms");
        let start = ptr::addr_of!(__kernel_start) as u64;
        let size = ptr::addr_of!(__kernel_end) as u64 - start;
        let stage1 = (stage1_pa, stage1_pa + size);
        let Some(input) = (unsafe { firmware_dtb(dtb_pa, stage1) }) else {
            log!("invalid firmware DTB address or header");
            psci_system_reset()
        };
        let Some(bytes) = readable_dtb(input) else {
            log!("invalid firmware DTB");
            psci_system_reset()
        };
        let Ok(dtb) = DtbView::parse(&bytes) else {
            log!("DTB parse failed");
            psci_system_reset()
        };
        let method = dtb
            .top_level("psci")
            .and_then(|n| n.prop("method"))
            .and_then(|p| p.as_str());
        USE_HVC.store(method == Some("hvc"), Ordering::Relaxed);

        let mut mmc = DwMmc::new(io, SDMMC_BASE, 200_000_000);
        if let Err(e) = mmc.init_card(25_000_000) {
            log!("SDMMC init failed: {e:?}");
            psci_system_reset();
        }
        let table = mmc.read_parm_table().unwrap_or_else(|e| {
            log!("PARM read failed: {e:?}");
            psci_system_reset()
        });
        if let Err(e) = boot_control::verify_dho900_for_boot_control(&table) {
            log!("PARM boot layout refused: {e:?}");
            psci_system_reset()
        }

        configure_uart0_panel(&io);
        let mut uart = Uart::new(io, UART0_BASE);
        let mut panel = uart.init(UART_CLK_HZ, u64::from(BAUD)).ok().map(|_| &mut uart);
        if let Some(p) = panel.as_deref_mut() {
            panel_leds(p, Leds(Leds::SINGLE_ORANGE));
            if poll_front_panel_escape(p, &io, 200_000) {
                log!("front-panel Default pressed");
                revert_and_reset(&mut mmc, &table, BootReason::FrontPanelEscape, &io, Some(p))
            }
        }
        let (strikes, safe) = match boot_control::begin_boot_attempt(&mut mmc, &table, 0) {
            Ok(StrikeOutcome::Proceed {
                strikes,
                max_strikes,
                safe_mode,
                seq,
            }) => {
                log!("strike {strikes}/{max_strikes} safe={safe_mode} seq={seq}");
                (strikes, safe_mode)
            }
            Ok(StrikeOutcome::MustRevert { .. }) => {
                log!("strike limit reached");
                revert_and_reset(&mut mmc, &table, BootReason::AutoRevertStrikes, &io, panel)
            }
            Err(e) => {
                log!("strike record I/O failed: {e:?}");
                psci_system_reset()
            }
        };
        let input_dtb = (dtb_pa, dtb_pa + input.len() as u64);
        wdt.kick();
        let next = unsafe { prepare_handoff(&dtb, &bytes, stage1, input_dtb, strikes, safe) }.unwrap_or_else(|why| {
            log!("{why}");
            revert_and_reset(&mut mmc, &table, BootReason::Stage2CorruptFallback, &io, panel)
        });
        log!("handoff Image {:#x} DTB {:#x}", next.image, next.dtb);
        wdt.kick();
        let trampoline = stage1_pa + (stage1_kexec_trampoline as *const () as u64 - start);
        unsafe {
            clean_invalidate(next.image, next.ram_len);
            clean_invalidate(next.dtb, next.dtb_len);
            asm!("dsb sy", "br {entry}", entry = in(reg) trampoline, in("x0") next.image,
                 in("x1") next.dtb, options(noreturn, nostack));
        }
    }
}
