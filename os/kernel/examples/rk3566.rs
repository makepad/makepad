//! Host tests of the RK3566 boards' logic: the modules the kernel compiles, over mock registers.
//! Expected values are written out from rk3566.rk3566-soc-io-map, rk3566.microduck-face-board-v1 and
//! docs/hw-specs/wq9201s-sdio.md and rk3566-rknpu2.md.

extern crate alloc;

#[path = "../src/arch/arm64/board/rk3566/camera_id.rs"]
pub mod camera_id;
#[path = "../src/arch/arm64/board/rk3566/camera_prep.rs"]
pub mod camera_prep;
#[path = "../src/arch/arm64/board/rk3566/cru.rs"]
pub mod cru;
#[path = "../src/arch/arm64/board/rk3566/duck_setup.rs"]
pub mod duck_setup;
#[path = "../src/arch/arm64/board/rk3566/emmc_log.rs"]
pub mod emmc_log;
#[path = "../src/arch/arm64/board/rk3566/face_button.rs"]
pub mod face_button;
#[path = "../src/arch/arm64/board/rk3566/gic.rs"]
pub mod gic;
#[path = "../src/arch/arm64/board/rk3566/gpio.rs"]
pub mod gpio;
#[path = "../src/arch/arm64/board/rk3566/head_bus.rs"]
pub mod head_bus;
#[path = "../src/arch/arm64/board/rk3566/mailbox.rs"]
pub mod mailbox;
#[path = "../src/arch/arm64/board/rk3566/memory.rs"]
pub mod memory;
#[path = "../src/arch/arm64/board/rk3566/microduck.rs"]
pub mod microduck;
#[path = "../src/arch/arm64/board/rk3566/npu.rs"]
pub mod npu;
#[path = "../src/arch/arm64/board/rk3566/pinmux.rs"]
pub mod pinmux;
#[path = "../src/arch/arm64/board/rk3566/policy_check.rs"]
pub mod policy_check;
#[path = "../src/arch/arm64/board/rk3566/ramoops.rs"]
pub mod ramoops;
#[path = "../src/arch/arm64/board/rk3566/rt_board.rs"]
pub mod rt_board;
#[path = "../src/arch/arm64/board/rk3566/rt_servo.rs"]
pub mod rt_servo;
#[path = "../src/arch/arm64/board/rk3566/sdio.rs"]
pub mod sdio;
#[path = "../src/arch/arm64/board/rk3566/servo_probe.rs"]
pub mod servo_probe;
#[path = "../src/arch/arm64/board/rk3566/speaker_check.rs"]
pub mod speaker_check;
#[path = "../src/arch/arm64/board/rk3566/thermal_fan.rs"]
pub mod thermal_fan;
#[path = "../src/arch/arm64/board/rk3566/thermal_io.rs"]
pub mod thermal_io;
#[path = "../src/arch/arm64/board/rk3566/wdog.rs"]
pub mod wdog;
#[path = "../src/arch/arm64/board/rk3566/wifi_firmware.rs"]
pub mod wifi_firmware;
#[path = "../src/arch/arm64/board/rk3566/wifi_net.rs"]
pub mod wifi_net;
#[path = "../src/arch/arm64/board/rk3566/wifi_ota.rs"]
pub mod wifi_ota;
#[path = "../src/arch/arm64/board/rk3566/wifi_pmk.rs"]
pub mod wifi_pmk;
#[path = "../src/arch/arm64/board/rk3566/wiring.rs"]
pub mod wiring;

/// What a line of the kernel does: it goes to the logs too.
#[cfg(test)]
macro_rules! kprintln {
    ($($arg:tt)*) => { $crate::headless::append(format!("{}\n", format_args!($($arg)*)).as_bytes(), false) };
}
#[cfg(test)]
#[path = "../src/arch/arm64/board/rk3566/headless.rs"]
pub mod headless;
/// Around `csi_camera`, `irq_line`, `live_mic`, `live_speaker` and `vepu_stream`: a fault for each test alone, where the one of `headless` is for all and stays.
#[cfg(test)]
#[path = "."]
mod lines {
    macro_rules! kprintln { ($($arg:tt)*) => {{ let _ = format_args!($($arg)*); }}; }
    pub mod headless {
        thread_local! { pub static FAULTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
        pub fn faulted() -> bool { FAULTED.get() }
        pub fn flush_boot_log(_: super::emmc_log::Reason) {}
    }
    pub mod face_reflex_task {
        pub fn hear(_: &[i16]) {}
        pub fn offer(_: u64, _: &microduck_runtime::Nv12) {}
    }
    /// The heap in place of pinned pages.
    pub mod vepu_memory {
        use rk3566_csi::{DteTable, PteTable, TableMemory};
        use std::{cell::RefCell, collections::BTreeMap};
        thread_local! {
            /// The bus addresses of this test's memory, in its order, and what a device has written from there on.
            pub static ALLOCATED: RefCell<Vec<u64>> = const { RefCell::new(vec![]) };
            pub static WRITTEN: RefCell<BTreeMap<u64, Vec<u8>>> = const { RefCell::new(BTreeMap::new()) };
        }
        pub struct PinnedMemory(Vec<u8>, u64);
        impl PinnedMemory {
            pub fn alloc(len: usize) -> Option<Self> {
                let bus = ALLOCATED.with_borrow_mut(|all| { all.push(0x1000_0000 + all.len() as u64 * 0x100_0000); all[all.len() - 1] });
                Some(Self(vec![0; len], bus))
            }
            pub fn bytes(&mut self) -> &mut [u8] { &mut self.0 }
            pub fn read_from_device(&self, offset: usize, to: &mut [u8]) { rk3566_vepu540::VepuDma::read(self, offset, to) }
            pub fn into_page_tables(self) -> Option<TableMemory<'static>> {
                let tables = (1..self.0.len() / 4096).map(|_| PteTable::new()).collect::<Vec<_>>().leak();
                Some(TableMemory { directory: Box::leak(Box::new(DteTable::new())), directory_physical: self.1, tables, tables_physical: self.1 + 4096 })
            }
        }
        impl rk3566_vepu540::VepuDma for PinnedMemory {
            fn bus(&self) -> u64 { self.1 }
            fn len(&self) -> usize { self.0.len() }
            fn read(&self, offset: usize, to: &mut [u8]) {
                to.copy_from_slice(&self.0[offset..][..to.len()]);
                WRITTEN.with_borrow(|all| if let Some(new) = all.get(&self.1).and_then(|new| new.get(offset..)) { let len = new.len().min(to.len()); to[..len].copy_from_slice(&new[..len]); });
            }
            fn fill(&mut self, offset: usize, len: usize, byte: u8) { self.0[offset..][..len].fill(byte) }
            fn write(&mut self, offset: usize, from: &[u8]) { self.0[offset..][..from.len()].copy_from_slice(from) }
            fn clean(&mut self, _: usize, _: usize) {}
            fn invalidate(&mut self, _: usize, _: usize) {}
        }
        pub fn barrier() {}
    }
    pub use super::{camera_prep, cru, emmc_log, gpio, sdio, speaker_check, wiring, PhysMmio};
    pub static AUDIO_BARRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    #[path = "../src/arch/arm64/board/rk3566/csi_camera.rs"]
    pub mod csi_camera;
    #[path = "../src/arch/arm64/board/rk3566/irq_line.rs"]
    pub mod irq_line;
    #[path = "../src/arch/arm64/board/rk3566/live_mic.rs"]
    pub mod live_mic;
    #[path = "../src/arch/arm64/board/rk3566/live_speaker.rs"]
    pub mod live_speaker;
    #[path = "../src/arch/arm64/board/rk3566/vepu_stream.rs"]
    pub mod vepu_stream;
}
#[cfg(test)]
pub use lines::irq_line;
#[cfg(test)]
pub use board::{arch, feed_watchdog, last_reset_ns, PhysMmio, TRIAL};

/// The kernel around `headless`, as far as that uses it: one core, whose board the test sets.
#[cfg(test)]
mod board {
    use super::{tests::Emmc, wdog};
    use makepad_os_rk3399_soc::mmio::{MmioSpace, MockMmio};
    use std::{cell::{Cell, RefCell}, rc::Rc};

    pub static TRIAL: wdog::Trial = wdog::Trial::new();
    /// For the tests that sleep on the eMMC's line, which has room for one thread.
    pub static EMMC_TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    thread_local! {
        pub static IO: RefCell<Option<Rc<MockMmio<Emmc>>>> = const { RefCell::new(None) };
        pub static FED_NS: Cell<u64> = const { Cell::new(0) };
        pub static FEEDS: Cell<u32> = const { Cell::new(0) };
        /// The lines that went to the UART alone, all lines of a report, and the times of the resets.
        pub static RAW: RefCell<Vec<String>> = const { RefCell::new(vec![]) };
        pub static FATAL: RefCell<Vec<String>> = const { RefCell::new(vec![]) };
        pub static RESETS: RefCell<Vec<u64>> = const { RefCell::new(vec![]) };
    }
    fn io() -> Rc<MockMmio<Emmc>> { IO.with_borrow(|io| io.clone().expect("a board")) }

    /// Only counted: the tests set when the watchdog was fed last.
    pub fn feed_watchdog() { FEEDS.set(FEEDS.get() + 1); }
    pub fn last_reset_ns() -> u64 { wdog::last_reset_ns(FED_NS.get()) }

    #[derive(Clone, Copy)]
    pub struct PhysMmio(pub ());
    impl MmioSpace for PhysMmio {
        fn read32(&self, addr: u64) -> u32 { io().read32(addr) }
        fn write32(&self, addr: u64, value: u32) { io().write32(addr, value) }
        fn delay_us(&self, us: u64) { io().delay_us(us) }
        fn now_us(&self) -> u64 { io().now_us() }
    }

    pub mod arch {
        pub mod arm64 {
            use makepad_os_core::hal::{Arch, VirtAddr};

            pub struct Arm64;
            impl Arch for Arm64 {
                const PAGE_SIZE: usize = 4096;
                const PAGE_SHIFT: usize = 12;
                fn read_timestamp_ticks() -> u64 { 0 }
                fn spin_wait_hook() { panic!("waits without end for a lock that is held") }
                fn pause() {}
                fn halt() {}
                fn disable_irqs() -> usize { 0 }
                fn restore_irqs(_: usize) {}
                fn enable_irqs() {}
                fn local_core_id() -> u32 { 0 }
                unsafe fn tlb_invalidate_page(_: VirtAddr) {}
                unsafe fn icache_sync_range(_: VirtAddr, _: usize) {}
            }
            pub mod boot_prof {
                pub enum Mark { UsbWaitDone }
                pub fn mark(_: Mark) {}
                pub fn splash(_: u16) {}
            }
            pub mod mmu { pub fn dcache_clean_range(_: u64, _: usize) {} }
            pub mod psci { pub fn system_reset() { super::super::super::RESETS.with_borrow_mut(|r| r.push(super::timer::monotonic_ns() / 1000)); } }
            /// The device lines that are unmasked.
            pub mod irq {
                use std::cell::RefCell;
                thread_local! { pub static UNMASKED: RefCell<Vec<u32>> = const { RefCell::new(vec![]) }; }
                pub fn mask_line(intid: u32) { UNMASKED.with_borrow_mut(|lines| lines.retain(|&line| line != intid)); }
                pub fn unmask_line(intid: u32) { UNMASKED.with_borrow_mut(|lines| lines.push(intid)); }
                pub fn is_masked() -> bool { false }
            }
            /// One thread. What happens while it sleeps is the test's, and without a wake the whole time passes.
            pub mod sched_arm64 {
                use std::{cell::{Cell, RefCell}, sync::atomic::{AtomicU32, Ordering}};
                thread_local! {
                    pub static THREAD: Cell<u64> = const { Cell::new(1) };
                    pub static MEANWHILE: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
                    /// The time limit of each sleep.
                    pub static SLEEPS: RefCell<Vec<i64>> = const { RefCell::new(vec![]) };
                    static WOKEN: Cell<bool> = const { Cell::new(false) };
                }
                pub struct NoWaiter;
                impl makepad_os_core::sync::KMutexBackend for NoWaiter {
                    type Arch = super::Arm64;
                    fn wait(_: &AtomicU32, _: u32) { panic!("waits without end for the card") }
                    fn wake_one(_: &AtomicU32) {}
                }
                pub type KMutex<T, const RANK: u8> = makepad_os_core::sync::KMutex<T, NoWaiter, RANK>;
                pub type KMutexGuard<'a, T, const RANK: u8> = makepad_os_core::sync::KMutexGuard<'a, T, NoWaiter, RANK>;
                pub fn yield_if_requested() {}
                pub fn spawn_kernel_thread(_: extern "C" fn(*mut u8), _: *mut u8, _: Option<usize>) -> Option<u64> { None }
                pub fn thread_current() -> u64 { THREAD.get() }
                pub fn thread_is_rt() -> u32 { 0 }
                pub fn futex_wake(_: *const u32, _: u32) -> u32 { WOKEN.replace(true).into() }
                pub fn futex_wait(word: *const u32, expected: u32, timeout_ns: i64) -> i32 {
                    // SAFETY: the callers wait on words of their own that outlive the call.
                    if unsafe { AtomicU32::from_ptr(word.cast_mut()) }.load(Ordering::Acquire) != expected { return -11; }
                    SLEEPS.with_borrow_mut(|sleeps| sleeps.push(timeout_ns));
                    WOKEN.set(false);
                    match MEANWHILE.take() {
                        Some(meanwhile) => meanwhile(),
                        None => assert!(timeout_ns != i64::MAX, "sleeps for good"),
                    }
                    if WOKEN.get() { 0 } else { -110 }
                }
            }
            pub mod timer {
                use super::super::super::io;
                use makepad_os_rk3399_soc::mmio::MmioSpace;
                /// Time passes for a loop that only looks at the clock.
                pub fn monotonic_ns() -> u64 { delay_us(1); io().now_us() * 1000 }
                pub fn delay_us(us: u64) { io().delay_us(us) }
                pub fn ticks() -> u64 { 0 }
            }
            pub mod uart8250 {
                use super::super::super::{FATAL, RAW};
                use makepad_os_core::console_ring::LockFreeConsoleRing;
                pub fn fatal_line(args: std::fmt::Arguments) {
                    crate::headless::append_fatal_bytes(format!("{args}\n").as_bytes());
                    FATAL.with_borrow_mut(|lines| lines.push(args.to_string()));
                }
                /// What was printed and is in no log yet.
                pub static CONSOLE: LockFreeConsoleRing = LockFreeConsoleRing::new();
                pub fn settle() -> bool { CONSOLE.settle(crate::headless::try_append, super::timer::monotonic_ns, crate::headless::faulted) }
                pub fn raw_line(args: std::fmt::Arguments) { RAW.with_borrow_mut(|lines| lines.push(args.to_string())); }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{board, empty_tree, irq_line, camera_id, camera_prep, cru::*, headless, emmc_log::{self, before_reset, Access, EmmcLog, ImageFile, Fault as LogFault, Latch, Reason}, face_button::{boot_escape_held, Debounce, FaceButton, Press, DEBOUNCE_NS, ESCAPE_HOLD_NS, LONG_NS, MAX_GAP_NS}, gic, gpio::{self, Bank, Pin}, head_bus::{self, Found as Head, HeadBus, HeadIds},
        mailbox::Mailbox, memory, microduck::{self, Aw2023, LedFault, TrialArgs}, npu,
        pinmux::{self, header_pin, Route, ROUTES}, policy_check, ramoops, rt_board::ServoUart, rt_servo::{self, BoardIo, Cadence, CommandLine, Heartbeat, HoldPose, Joint, Motion, RtCommand,
            Received, RtLoop, RtServo, RtTelemetry, Senses, State, StopReason, PERIOD_NS}, sdio::{self, Fault, Found, RadioPins, Rk3566SdioHost}, servo_probe::{self, LoopFault, LoopTime, Others, ReadOnlyBus, Reading, SERVOS},
        speaker_check::{self, CodecOnlyI2c, Heard, Level, SUPPLIES}, thermal_fan::{self, Fan}, thermal_io, wdog, wifi_firmware, wiring};
    use dxl2::HalfDuplexSerial;
    use lsm6dsv16x::ImuError;
    use makepad_os_core::{dtb::{DtbIrqSpec, DtbMemRegion as Region, DtbView, GIC_PPI, GIC_SPI}, gpt::{self, GptEntry, GptRefusal, LbaWrite, NsGeometry}, hal::HalError, lz4_boot::crc32_ieee, ota::Sha256, rk3566_ota::ImageError, uboot_env::{EnvError, UbootEnv, ENV_BYTES}};
    use makepad_os_rk3399_soc::{dwmmc::{self, HighSpeedClock}, i2c::{self, I2c, I2cBus}, mmio::{MmioSpace, MockDevice, MockMmio, MockRegs},
        uart, SocError};
    use wireless::sdio::{cmd::{AddressMode, R4}, wq9201s::{boot::{ChipInfo, WifiBootReport, WqScratch}, firmware::FirmwareSet, gate3::{ChannelSurvey, Gate3Error, Gate3Fault, Gate3Step, ScanEntry, ScanSummary, StaInitReport}, wire::Credits, Cmd11Outcome, Gate0Expectation, IDENTITY, Port, PowerStart, RadioQuiesced, TransferMode, Wq9201s},
        HostError, SdioError, SdioHost};

    /// The SoC's write-masked blocks, everything else plain.
    fn soc<D: MockDevice>(dev: D) -> MockMmio<D> {
        let io = MockMmio::with_device(dev);
        for base in [CRU, PMU_CRU, pinmux::PMU_GRF, pinmux::SYS_GRF] { io.hiword_range(base, 0x1000); }
        for base in gpio::BASES {
            io.hiword_range(base, 0x10);
            io.set(base + gpio::VERSION, gpio::MANUAL_VERSION);
        }
        io
    }

    fn plain() -> MockMmio { soc(makepad_os_rk3399_soc::mmio::NoDevice) }

    #[test]
    fn gates_and_resets_name_only_their_own_bits() {
        assert_eq!(hiword(0x30, 0x10), 0x0030_0010);
        for (block, gate, reset) in [
            (Block::Uart(1), (CRU + 0x36c, 0xb000), Some((CRU + 0x460, 0x0c00))),
            (Block::Uart(4), (CRU + 0x370, 0x0b00), Some((CRU + 0x464, 0x0030))),
            (Block::Uart(5), (CRU + 0x370, 0xb000), Some((CRU + 0x464, 0x00c0))),
            (Block::Uart(7), (CRU + 0x374, 0x00b0), Some((CRU + 0x464, 0x0c00))),
            (Block::Uart(9), (CRU + 0x374, 0xb000), Some((CRU + 0x464, 0xc000))),
            (Block::I2c(0), (PMU_CRU + 0x184, 0x0003), Some((PMU_CRU + 0x200, 0x0018))),
            (Block::Sdmmc(0), (CRU + 0x33c, 0x0003), Some((CRU + 0x434, 0x0018))),
            (Block::Sdmmc(1), (CRU + 0x33c, 0x000c), Some((CRU + 0x434, 0x0060))),
            (Block::Gpio(0), (PMU_CRU + 0x184, 0x0600), Some((PMU_CRU + 0x200, 0x0600))),
            (Block::Gpio(3), (CRU + 0x37c, 0x00c0), None),
            (Block::Pwm2, (CRU + 0x37c, 0x6000), Some((CRU + 0x45c, 0x000c))),
            (Block::Tsadc, (CRU + 0x368, 0x0070), None),
            (Block::Usb2Hosts, (CRU + 0x340, 0xf07f), Some((CRU + 0x438, 0x03ff))),
        ] {
            let (io, (reg, mask)) = (plain(), gate);
            io.set(reg, 0xffff);
            let cru = Cru::new(&io);
            assert_eq!(cru.is_enabled(block), Ok(false));
            cru.enable(block).unwrap();
            assert_eq!(cru.is_enabled(block), Ok(true));
            assert_eq!((io.writes(), io.get(reg)), (vec![(reg, mask << 16)], 0xffff & !mask), "{block:?}");
            io.clear_writes();
            match reset {
                // The bus and function resets move in one write, on and then off.
                Some((reg, mask)) => {
                    cru.reset(block).unwrap();
                    assert_eq!(io.writes(), [(reg, mask << 16 | mask), (reg, mask << 16)], "{block:?}");
                }
                None => assert!(cru.reset(block).is_err() && io.writes().is_empty(), "{block:?}"),
            }
        }
        let io = plain();
        Cru::new(&io).enable(Block::I2c(4)).unwrap();
        assert_eq!(io.writes(), [(CRU + 0x380, 0x0400_0000), (CRU + 0x378, 0x00c0_0000)], "the parent clock first");
    }

    #[test]
    fn blocks_without_data_and_the_console_are_refused() {
        let io = plain();
        let cru = Cru::new(&io);
        for block in [Block::Uart(0), Block::Uart(6), Block::Uart(8), Block::I2c(6), Block::Sdmmc(2), Block::Gpio(5), Block::Usb3(2)] {
            assert_eq!(cru.enable(block), Err(SocError::InvalidArg), "{block:?}");
            assert_eq!(cru.reset(block), Err(SocError::InvalidArg), "{block:?}");
        }
        for block in [Block::Uart(2), Block::Tsadc] { assert_eq!(cru.reset(block), Err(SocError::ReadOnly), "{block:?}"); }
        assert_eq!(cru.set_uart_clock(2, UartClock::Xin24m), Err(SocError::ReadOnly));
        assert_eq!(cru.set_uart_clock(6, UartClock::Xin24m), Err(SocError::InvalidArg));
        assert_eq!(cru.set_sdmmc_source(0, 52_000_000), Err(SocError::InvalidArg));
        assert_eq!(cru.set_sdmmc_source(2, 50_000_000), Err(SocError::InvalidArg));
        assert_eq!(io.writes(), []);
    }

    #[test]
    fn clock_selects() {
        let io = plain();
        let cru = Cru::new(&io);
        assert_eq!(cru.set_uart_clock(4, UartClock::Usb480m { div: 15 }), Ok(32_000_000));
        assert_eq!(cru.set_uart_clock(5, UartClock::Xin24m), Ok(24_000_000));
        assert_eq!(cru.set_i2c_24m(), 24_000_000);
        cru.set_i2c0_divider(8).unwrap();
        cru.set_sdmmc_source(1, 400_000_000).unwrap();
        assert_eq!(SdSlotClock(&cru).set_high_speed(), Ok(50_000_000));
        cru.set_usb2_bus(1, 2, 3).unwrap();
        assert_eq!(cru.set_pwm2_24m(), 24_000_000);
        assert_eq!(io.writes(), [(CRU + 0x1e8, 0x337f_020e), (CRU + 0x1f0, 0x3000_2000), (CRU + 0x21c, 0x0300_0200),
            (PMU_CRU + 0x10c, 0x007f_0007), (CRU + 0x178, 0x7000_1000), (CRU + 0x178, 0x0700_0300), (CRU + 0x180, 0x00ff_0039),
            (CRU + 0x220, 0x0c00_0400)]);
        io.set(CRU + 0x588, 7);
        assert_eq!(cru.sdmmc_phases(1), Ok([7, 0]));
        // The fraction has no write mask, and of all gates only this port's own divider's opens.
        io.clear_writes();
        assert_eq!(cru.set_uart_clock(3, UartClock::Gpll16m), Ok(16_000_000));
        assert_eq!(io.writes(), [(CRU + 0x1e4, 4 << 16 | 99), (CRU + 0x370, 0x0040_0000), (CRU + 0x1e0, 0x337f_1002)]);
        // A whole division goes past the fraction.
        io.clear_writes();
        for (div, hz) in [(74, 16_054_054), (37, 32_108_108), (1, 1_188_000_000), (128, 9_281_250)] {
            assert_eq!(cru.set_uart_clock(3, UartClock::Gpll { div }), Ok(hz));
        }
        for div in [0, 129] { assert_eq!(cru.set_uart_clock(3, UartClock::Gpll { div }), Err(SocError::InvalidArg)); }
        assert_eq!(cru.set_uart_clock(2, UartClock::Gpll { div: 74 }), Err(SocError::ReadOnly));
        assert_eq!(io.writes(), [(CRU + 0x1e0, 0x337f_0049), (CRU + 0x1e0, 0x337f_0024), (CRU + 0x1e0, 0x337f_0000), (CRU + 0x1e0, 0x337f_007f)]);
    }

    #[test]
    fn servo_and_console_baud_divisors() {
        assert_eq!(uart::divisor(24_000_000, 1_500_000), Ok((1, 0)), "exact");
        for (baud, div, hz) in [(1_000_000, 30, 16_000_000), (2_000_000, 15, 32_000_000), (3_000_000, 10, 48_000_000)] {
            let clock = UartClock::for_baud(baud).unwrap();
            assert_eq!((clock, clock.hz()), (UartClock::Usb480m { div }, hz));
            assert_eq!(uart::divisor(hz, baud), Ok((1, 0)));
        }
        assert_eq!(UartClock::for_baud(1_500_000), Ok(UartClock::Xin24m));
        for baud in [9_600, 57_600, 115_200] {
            assert_eq!(UartClock::for_baud(baud), Ok(UartClock::Xin24m), "{baud} baud on 24 MHz");
            assert!(uart::divisor(XIN24M_HZ, baud).is_ok());
        }
        assert_eq!(UartClock::for_servo_baud(1_000_000), Ok(UartClock::Gpll { div: 37 }));
        for baud in [0, 57_600, 2_000_000, 4_000_000] { assert_eq!(UartClock::for_servo_baud(baud), UartClock::for_baud(baud)); }
        for (div, divisor) in [(74, 1), (37, 2)] { assert_eq!(uart::divisor(UartClock::Gpll { div }.hz(), 1_000_000), Ok((divisor, 3)), "0.3% fast"); }
        // 480 MHz over 7.5: there is no such divider.
        assert_eq!(UartClock::for_baud(4_000_000), Err(SocError::InvalidArg));
        assert_eq!(UartClock::for_baud(0), Err(SocError::InvalidArg));
    }

    #[test]
    fn the_pipe_power_domain_fails_closed_and_is_never_written() {
        for (reg, value, error) in [
            (PMU + 0x98, 1 << 8, SocError::NoDevice),
            (PMU + 0xa0, 1 << 8, SocError::NoDevice),
            (PMU + 0x60, 1 << 11, SocError::Timeout),
            (PMU + 0x68, 1 << 11, SocError::Timeout),
        ] {
            let io = plain();
            io.set(reg, value);
            let cru = Cru::new(&io);
            assert_eq!(cru.enable(Block::Usb3(1)), Err(error), "{reg:#x}");
            assert_eq!(cru.reset(Block::Usb3(1)), Err(error), "{reg:#x}");
            assert_eq!(io.writes(), [], "{reg:#x}");
            assert!(io.now_us() < 10_000, "the wait is bounded");
        }
        let io = plain();
        // Other domains, CENTER among them, are no concern of USB3.
        io.set(PMU + 0x98, !(1 << 8));
        io.set(PMU + 0xa0, !(1 << 8));
        Cru::new(&io).enable(Block::Usb3(1)).unwrap();
        assert_eq!(io.writes(), [(CRU + 0x328, 0x008f_0000), (CRU + 0x328, 0xf000_0000)]);
        io.clear_writes();
        io.set(PMU + 0x68, 1 << 14);
        assert_eq!(Cru::new(&io).enable(Block::Usb2Hosts), Err(SocError::Timeout));
        assert_eq!(io.writes(), []);
    }

    #[test]
    fn every_route_sets_its_group_pulls_and_mux() {
        const G: u64 = pinmux::SYS_GRF;
        let expected: [(Route, &[u8], &[(u64, u32)]); 14] = [
            (Route::Imu, &[27, 28], &[(G + 0x304, 0x0004_0000), (G + 0xb4, 0x0030_0000), (G + 0xb4, 0x00c0_0000),
                (G + 0x68, 0x0700_0100), (G + 0x68, 0x7000_1000)]),
            (Route::ImuAlternative, &[31, 29], &[(G + 0x304, 0x0010_0000), (G + 0xa4, 0x0300_0000), (G + 0xa4, 0x00c0_0000),
                (G + 0x4c, 0x0007_0004), (G + 0x48, 0x7000_4000)]),
            (Route::ServoUart4, &[18, 16], &[(G + 0x30c, 0x4000_4000), (G + 0xa4, 0x0030_0000), (G + 0xa4, 0x000c_0004),
                (G + 0x48, 0x0700_0400), (G + 0x48, 0x0070_0040)]),
            (Route::ServoUart5, &[32, 33], &[(G + 0x310, 0x0001_0001), (G + 0xa8, 0x0030_0000), (G + 0xa8, 0x00c0_0040),
                (G + 0x50, 0x0700_0400), (G + 0x50, 0x7000_4000)]),
            (Route::Spi3, &[19, 21, 23, 24], &[(G + 0x30c, 0x0040_0040), (G + 0xb8, 0x00c0_0000), (G + 0xb8, 0x0c00_0000),
                (G + 0xb8, 0x0030_0000), (G + 0xb8, 0x3000_0000), (G + 0x70, 0x7000_2000), (G + 0x74, 0x0070_0020),
                (G + 0x70, 0x0700_0200), (G + 0x74, 0x0700_0200)]),
            (Route::HeadBus, &[], &[(G + 0x304, 0x0001_0001), (G + 0xa4, 0x0c00_0000), (G + 0xa4, 0x3000_0000),
                (G + 0x4c, 0x0070_0040), (G + 0x4c, 0x0700_0400)]),
            (Route::ServoBus, &[], &[(G + 0x30c, 0x1000_1000), (G + 0xa4, 0xc000_0000), (G + 0xa8, 0x0003_0001),
                (G + 0x4c, 0x7000_4000), (G + 0x50, 0x0007_0004)]),
            (Route::Fan, &[], &[(G + 0xa4, 0x000c_0000), (G + 0x48, 0x0070_0050)]),
            (Route::Tach, &[], &[(G + 0xa4, 0x0003_0001), (G + 0x48, 0x0007_0000)]),
            (Route::FaceButton, &[], &[(G + 0xbc, 0x0003_0000), (G + 0x78, 0x0007_0000)]),
            (Route::CameraBus, &[], &[(G + 0x300, 0x4000_4000), (G + 0xb4, 0x0300_0000), (G + 0xb4, 0x0c00_0000),
                (G + 0x6c, 0x0007_0001), (G + 0x6c, 0x0070_0010)]),
            (Route::CameraMclk, &[], &[(G + 0xb8, 0x0003_0000), (G + 0x70, 0x0007_0001)]),
            (Route::CameraControl, &[], &[(G + 0xb8, 0x000c_0000), (G + 0xa8, 0x3000_0000), (G + 0x70, 0x0070_0000), (G + 0x54, 0x0700_0000)]),
            (Route::CardDetect, &[], &[(pinmux::PMU_GRF + 0x20, 0x0300_0100), (pinmux::PMU_GRF + 4, 0x0007_0000)]),
        ];
        for (route, header, writes) in expected {
            let io = plain();
            // Every pin starts on another function and in another group.
            for reg in (0..0x80).step_by(4) { io.set(G + reg, 0x7777); }
            for reg in [0x300, 0x304, 0x30c, 0x310] { io.set(G + reg, !writes[0].1 & 0xffff); }
            io.set(pinmux::PMU_GRF + 4, 0x7777);
            assert!(!route.is_connected(&io));
            let undo = route.undo(&io);
            let all: Vec<_> = (0..0x400).step_by(4).flat_map(|reg| [G + reg, pinmux::PMU_GRF + reg]).collect();
            let before: Vec<_> = all.iter().map(|&reg| io.get(reg)).collect();
            route.connect(&io).unwrap();
            assert_eq!(io.writes(), writes, "{route:?}");
            assert!(route.is_connected(&io), "{route:?}");
            for (reg, value) in undo.into_iter().flatten() { io.write32(reg, value); }
            assert_eq!(all.iter().map(|&reg| io.get(reg)).collect::<Vec<_>>(), before, "{route:?}");
            if !header.is_empty() { assert_eq!(Route::on_header(header), Ok(route)); }
        }
        let io = plain();
        io.set(pinmux::PMU_GRF + 0x18, 0x0011);
        assert!(Route::Console.is_connected(&io));
        assert_eq!(Route::Console.connect(&io), Err(SocError::ReadOnly));
        assert_eq!((io.writes(), Route::on_header(&[10, 8])), (vec![], Ok(Route::Console)));
        io.set(G + 0x30c, 1 << 10);
        assert!(!Route::Console.is_connected(&io), "UART2 listens to another group");
    }

    #[test]
    fn header_pins() {
        assert_eq!(header_pin(26), Err(SocError::NoDevice), "the schematic and the pin table disagree");
        assert_eq!(Route::on_header(&[26, 27]), Err(SocError::NoDevice));
        for power in [1, 2, 4, 6, 9, 14, 17, 20, 25, 30, 34, 39, 0, 41] { assert_eq!(header_pin(power), Err(SocError::InvalidArg)); }
        assert_eq!((header_pin(27), header_pin(28)), (Ok(Pin::new(4, 'B', 2)), Ok(Pin::new(4, 'B', 3))));
        assert_eq!(Route::on_header(&[27]), Err(SocError::InvalidArg), "half a route");
        assert_eq!(Route::on_header(&[27, 29]), Err(SocError::InvalidArg));
        // No two header pins share a pad, and no two routes a pin.
        let pads: Vec<_> = (1..=40).filter_map(|n| header_pin(n).ok()).collect();
        assert_eq!(pads.len(), 27);
        let used: Vec<_> = ROUTES.into_iter().flat_map(Route::pins).collect();
        for list in [&pads, &used] { assert!(list.iter().enumerate().all(|(i, p)| !list[..i].contains(p))); }
    }

    #[test]
    fn gpio_version_order_and_masked_writes() {
        let io = plain();
        // The first generation has no such register, a block without a clock reads as zeros or ones,
        // and what another revision does with a write is not known.
        for other in [0, 0x0000_157c, 0x0001_0101, 0x0100_0000, 0x0100_0c2a, 0x0100_157c, 0x0101_0c2b, 0x0101_157d, 0x0102_ffff, 0x0201_157c, u32::MAX] {
            io.set(gpio::BASES[2] + gpio::VERSION, other);
            assert_eq!(Bank::open(&io, 2).err(), Some(SocError::NoDevice), "{other:#x}");
            assert_eq!(gpio::version(&io, 2), Ok(other), "the log names it");
        }
        for known in [0x0101_157c, 0x0100_0c2b] {
            for bank in 0..5 {
                io.set(gpio::BASES[usize::from(bank)] + gpio::VERSION, known);
                assert!(Bank::open(&io, bank).is_ok(), "bank {bank}: {known:#x}");
            }
        }
        assert_eq!(Bank::open(&io, 5).err(), Some(SocError::InvalidArg));
        assert_eq!(gpio::version(&io, 5), Err(SocError::InvalidArg));
        let bank = Bank::open(&io, 4).unwrap();
        let (low, high, base) = (Pin::new(4, 'B', 7), Pin::new(4, 'C', 0), gpio::BASES[4]);
        io.set(base, 0x5555);
        bank.set_output(low, true).unwrap();
        bank.set_output(high, false).unwrap();
        bank.write(low, false).unwrap();
        bank.set_input(high).unwrap();
        assert_eq!(io.writes(), [(base, 0x8000_8000), (base + 8, 0x8000_8000), (base + 4, 0x0001_0000), (base + 0xc, 0x0001_0001),
            (base, 0x8000_0000), (base + 0xc, 0x0001_0000)], "the level before the direction");
        assert_eq!(io.get(base), 0x5555, "the other pins keep theirs");
        io.set(base + gpio::LEVEL, 1 << 16);
        assert_eq!((bank.read(high), bank.read(low)), (Ok(true), Ok(false)));
        assert_eq!(bank.write(Pin::new(3, 'B', 7), true), Err(SocError::InvalidArg), "another bank's pin");
    }

    #[test]
    fn card_detect_is_low_with_a_card() {
        let io = plain();
        assert_eq!(wiring::card_present(&io), Ok(true));
        io.set(gpio::BASES[0] + gpio::LEVEL, 1 << 4);
        assert_eq!(wiring::card_present(&io), Ok(false));
    }

    #[test]
    fn storage_and_usb_come_out_of_reset_on_their_clocks() {
        let io = plain();
        assert_eq!(wiring::sd_slot(&io), Ok(12_000_000));
        assert_eq!(io.writes(), [(CRU + 0x178, 0x0700_0000), (CRU + 0x33c, 0x0003_0000), (CRU + 0x434, 0x0018_0018), (CRU + 0x434, 0x0018_0000)]);
        let io = plain();
        wiring::usb_hosts(&io).unwrap();
        assert_eq!(io.writes_to(CRU + 0x424), [0x0020_0020, 0x0020_0000]);
        assert_eq!(io.writes_to(CRU + 0x438), [0x03ff_03ff, 0x03ff_0000]);
        io.clear_writes();
        io.set(PMU + 0x98, 1 << 8);
        assert_eq!((wiring::usb_hosts(&io), io.writes()), (Err(SocError::NoDevice), vec![]));
        assert_eq!((wiring::usb_device(&io), io.writes()), (Err(SocError::NoDevice), vec![]));
    }

    #[test]
    fn the_otg_ports_phy_has_its_clocks_before_its_registers_are_written() {
        let io = plain();
        io.set(CRU + 0x388, 0xffff);
        io.set(PMU_CRU + 0x188, 0xffff);
        wiring::usb_device(&io).unwrap();
        assert_eq!(io.writes(), [(CRU + 0x328, 0x008f_0000), (CRU + 0x328, 0x0f00_0000), (PMU_CRU + 0x188, 0x0002_0000), (CRU + 0x388, 0x0080_0000),
            (CRU + 0x424, 0x0010_0010), (0xfdc5_0104, 0xf081_0081), (0xfdca_0000, 0x0001_0000), (CRU + 0x424, 0x0010_0000)]);
        assert_eq!((io.get(CRU + 0x388), io.get(PMU_CRU + 0x188)), (0xff7f, 0xfffd), "nobody else's gate");
        assert_eq!(Cru::new(&io).is_enabled(Block::Usb3Phy), Ok(true));
    }

    #[test]
    fn a_running_watchdog_is_seen_and_fed() {
        let io = plain();
        assert!(!wdog::is_running(&io));
        io.set(wdog::BASE, 1);
        assert!(wdog::is_running(&io));
        io.set(CRU + 0x368, 1 << 13);
        assert!(!wdog::is_running(&io), "a gated block is not asked");
        wdog::feed(&io);
        assert_eq!(io.writes(), [(wdog::BASE + 0xc, 0x76)]);
    }

    #[test]
    fn the_watchdog_is_armed_for_22_seconds() {
        let io = plain();
        io.set(CRU + 0x368, 0xffff);
        // A loader's own, longer period.
        io.set(wdog::BASE + 4, 0xff);
        assert_eq!(wdog::arm(&io).map(wdog::Armed::period_ms), Ok((1u64 << (16 + 13)) * 1000 / 24_000_000));
        assert_eq!(wdog::arm(&io).map(wdog::Armed::period_ms), Ok(22_369));
        let once = [(CRU + 0x368, 0x6000_0000), (wdog::BASE + 4, 0xdd), (wdog::BASE + 0xc, 0x76), (wdog::BASE, 1)];
        assert_eq!(io.writes(), [once, once].concat());
        assert_eq!(io.get(CRU + 0x368), 0x9fff, "no other gate opens");

        struct Dead;
        impl MockDevice for Dead {
            fn write(&mut self, _: &mut MockRegs, addr: u64, _: u32) -> bool { addr == wdog::BASE }
        }
        assert_eq!(wdog::arm(&soc(Dead)), Err(SocError::Io), "it does not start");

        /// One register keeps what a loader left in it.
        struct Keeps(u64);
        impl MockDevice for Keeps {
            fn write(&mut self, _: &mut MockRegs, addr: u64, _: u32) -> bool { addr == self.0 }
        }
        for (reg, left, armed) in [(4, 0x00, false), (4, 0xff, false), (4, 0xdc, false), (4, 0x0d, true), (0, 3, false), (0, 2, false), (0, 0x1d, true)] {
            let io = soc(Keeps(wdog::BASE + reg));
            (io.set(wdog::BASE, 1), io.set(wdog::BASE + reg, left));
            assert_eq!(wdog::arm(&io).map(wdog::Armed::period_ms), if armed { Ok(22_369) } else { Err(SocError::Io) }, "+{reg} stays {left:#x}");
        }
    }

    #[test]
    fn a_trial_feeds_until_its_deadline() {
        const S: u64 = 1_000_000_000;
        let trial = wdog::Trial::new();
        assert_eq!((trial.begun(), trial.may_feed(u64::MAX), trial.expired(u64::MAX), trial.mark_verified(0)), (false, true, false, false));
        assert!(!trial.is_verified());
        trial.begin(2 * S, 25);
        assert_eq!((trial.begun(), trial.may_feed(27 * S - 1), trial.expired(27 * S - 1)), (true, true, false));
        assert_eq!((trial.may_feed(27 * S), trial.expired(27 * S)), (false, true));
        assert!(!trial.mark_verified(27 * S), "too late");
        assert_eq!((trial.has_left(23 * S - 1, 4 * S), trial.has_left(23 * S, 4 * S), trial.has_left(u64::MAX, S)), (true, false, false));
        assert!(trial.expired(27 * S));
        assert!(!trial.is_verified());
        assert!(trial.mark_verified(27 * S - 1));
        assert!(trial.is_verified());
        assert_eq!((trial.may_feed(u64::MAX), trial.expired(u64::MAX), trial.begun()), (true, false, true));
        trial.begin(0, u32::MAX);
        assert!(trial.may_feed(u64::from(u32::MAX) * S - 1));
        assert_eq!((trial.left_ns(2 * S), trial.left_ns(u64::MAX)), (Some((u64::from(u32::MAX) - 2) * S), Some(0)));
        trial.hang();
        assert_eq!(trial.left_ns(0), None);
        assert_eq!((trial.may_feed(0), trial.expired(u64::MAX), trial.mark_verified(0)), (false, false, false), "only the watchdog resets");
    }

    #[test]
    fn trial_arguments() {
        let parse = |s| { let a = TrialArgs::parse(s); (a.secs, a.hang) };
        assert_eq!(parse("root=PARTLABEL=rootfs_a rauc.slot=A ro"), (45, false));
        assert_eq!(parse("ro makepad.trial_secs=90 makepad.test_wdt_hang=1"), (90, true));
        for bad in ["makepad.trial_secs=0", "makepad.trial_secs=", "makepad.trial_secs=-1", "makepad.trial_secs=4294967296",
            "makepad.test_wdt_hang=0", "xmakepad.test_wdt_hang=1"] { assert_eq!(parse(bad), (45, false), "{bad}"); }
    }

    // --- interrupt controller and memory ---

    fn redistributors(affinity: [u32; 4], last: usize) -> MockMmio {
        let io = plain();
        for (n, aff) in affinity.into_iter().enumerate() {
            let typer = gic::GICR + n as u64 * 0x2_0000 + 8;
            io.set(typer, (n as u32) << 8 | if n == last { 1 << 4 } else { 0 });
            io.set(typer + 4, aff);
        }
        io
    }

    const WINDOWS: gic::Windows = gic::Windows { gicd: 0xfd40_0000, gicr: 0xfd46_0000, gicr_len: 0x8_0000 };

    #[test]
    fn redistributors_are_matched_by_aff1() {
        let io = redistributors([0x000, 0x100, 0x200, 0x300], 3);
        assert_eq!(WINDOWS.check_redistributors(&io), Ok([0xfd46_0000, 0xfd48_0000, 0xfd4a_0000, 0xfd4c_0000]));
        let io = redistributors([0x100, 0x000, 0x300, 0x200], 3);
        assert_eq!(WINDOWS.check_redistributors(&io), Ok([0xfd48_0000, 0xfd46_0000, 0xfd4c_0000, 0xfd4a_0000]));
        for (affinity, last, error) in [
            ([0, 1, 2, 3], 3, HalError::NotFound),
            ([0, 0x100, 0x100, 0x300], 3, HalError::InvalidArg),
            ([0, 0x100, 0x200, 0x300], 2, HalError::InvalidArg),
            ([0, 0x100, 0x200, 0x300], 4, HalError::InvalidArg),
        ] {
            assert_eq!(WINDOWS.check_redistributors(&redistributors(affinity, last)), Err(error), "{affinity:x?} {last}");
        }
        let io = redistributors([0x000, 0x100, 0x200, 0x300], 3);
        io.set(gic::GICR + 0x2_0008, 0x100 | 1 << 1);
        assert_eq!(WINDOWS.check_redistributors(&io), Err(HalError::InvalidArg), "a 256 KiB frame");
    }

    #[test]
    fn interrupt_numbers_and_cores() {
        let intid = |kind, n| gic::intid(&DtbIrqSpec { cells: [kind, n, 4, 0], count: 3 });
        assert_eq!([0, 319, 320, u32::MAX].map(|n| intid(GIC_SPI, n)), [Some(32), Some(351), None, None]);
        assert_eq!([14, 15, 16].map(|n| intid(GIC_PPI, n)), [Some(30), Some(31), None]);
        assert_eq!(intid(2, 0), None);
        let mut cpus = [0; 8];
        assert_eq!((gic::cpu_list(&mut cpus, 0), &cpus[..4]), (4, &[0, 0x100, 0x200, 0x300][..]));
        let mut cpus = [0x300, 1, 0x300, 0x100, 0, 0, 0, 0];
        assert_eq!((gic::cpu_list(&mut cpus, 4), &cpus[..2]), (2, &[0x300, 0x100][..]));
    }

    /// Two-cell addresses and sizes; `nodes` are `(name, properties)` below the root.
    pub fn fdt(memreserve: &[(u64, u64)], nodes: &[(&str, &[(&str, Vec<u8>)])]) -> Vec<u8> {
        let (mut body, mut names) = (Vec::new(), Vec::new());
        let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_be_bytes());
        let pad = |out: &mut Vec<u8>| out.resize(out.len().next_multiple_of(4), 0);
        let begin = |out: &mut Vec<u8>, name: &str| {
            word(out, 1);
            out.extend(name.bytes().chain([0]));
            pad(out);
        };
        let mut prop = |out: &mut Vec<u8>, name: &str, value: &[u8]| {
            for v in [3, value.len() as u32, names.len() as u32] { word(out, v); }
            names.extend(name.bytes().chain([0]));
            out.extend(value);
            pad(out);
        };
        let cells = |body: &mut Vec<u8>, prop: &mut dyn FnMut(&mut Vec<u8>, &str, &[u8])| {
            prop(body, "#address-cells", &2u32.to_be_bytes());
            prop(body, "#size-cells", &2u32.to_be_bytes());
        };
        begin(&mut body, "");
        cells(&mut body, &mut prop);
        for (name, props) in nodes {
            // The root's own properties, which come first.
            if name.is_empty() {
                for (name, value) in *props { prop(&mut body, name, value); }
                continue;
            }
            // `parent/child` nests.
            let (parents, child) = name.rsplit_once('/').map_or((None, *name), |(p, c)| (Some(p), c));
            let parents = parents.into_iter().flat_map(|p| p.split('/'));
            for parent in parents.clone() {
                begin(&mut body, parent);
                cells(&mut body, &mut prop);
                prop(&mut body, "ranges", &[]);
            }
            begin(&mut body, child);
            for (name, value) in *props { prop(&mut body, name, value); }
            for _ in 0..1 + parents.count() { word(&mut body, 2); }
        }
        for v in [2, 9] { word(&mut body, v); }
        let mut reserve = Vec::new();
        for v in memreserve.iter().chain(&[(0, 0)]).flat_map(|&(a, b)| [a, b]) { reserve.extend(v.to_be_bytes()); }
        let (structs, strings) = (40 + reserve.len(), 40 + reserve.len() + body.len());
        let mut out = Vec::new();
        for v in [0xd00d_feed, strings + names.len(), structs, strings, 40, 17, 16, 0, names.len(), body.len()] { word(&mut out, v as u32); }
        out.extend(reserve.into_iter().chain(body).chain(names));
        out
    }

    fn reg(ranges: &[(u64, u64)]) -> Vec<u8> { ranges.iter().flat_map(|&(a, b)| [a, b]).flat_map(u64::to_be_bytes).collect() }

    const fn span(base: u64, size: u64) -> Region { Region { base, size } }

    fn memory_tree(banks: &[(u64, u64)], reserved: (u64, u64), memreserve: &[(u64, u64)]) -> Vec<u8> {
        fdt(memreserve, &[("memory@200000", &[("device_type", b"memory\0".to_vec()), ("reg", reg(banks))]),
            ("reserved-memory/firmware@0", &[("reg", reg(&[reserved])), ("no-map", vec![])])])
    }

    const LOADED: memory::Loaded = memory::Loaded { kernel: span(0x0208_0000, 0x60_0000), dtb: span(0x0a10_0000, 0x1_2345), initrd: span(0x0a20_0000, 0x10_0800), firmware: span(0, 0) };

    #[test]
    fn memory_is_the_tree_without_what_is_held() {
        assert_eq!((memory::APERTURE.base, memory::APERTURE.base + memory::APERTURE.size), (0xfc00_0000, 0xfe8e_0000));
        for pa in [gic::GICD, gic::GICR + gic::GICR_LEN, CRU, PMU, pinmux::SYS_GRF, 0xfe66_0000, wdog::BASE, gpio::BASES[4] + 0xffff] {
            assert!((0xfc00_0000..0xfe8e_0000).contains(&pa), "{pa:#x}");
        }
        // 1 GB with secure firmware above the first 2 MiB, and a page and a half reserved by the loader.
        let tree = memory_tree(&[(0x20_0000, 0x3fe0_0000)], (0x0840_0000, 0x100_0000), &[(0x3000_0800, 0x1800)]);
        let plan = memory::plan(&DtbView::parse(&tree).unwrap(), &LOADED).unwrap();
        assert_eq!(plan.banks.as_slice(), [span(0x20_0000, 0x3fe0_0000)]);
        assert_eq!(plan.reserved.len(), 2);
        let mut free: Vec<_> = plan.free.as_slice().iter().map(|r| (r.base, r.base + r.size)).collect();
        free.sort();
        assert_eq!(free, [(0x20_0000, 0x0208_0000), (0x0268_0000, 0x0840_0000), (0x0940_0000, 0x0a10_0000),
            (0x0a11_3000, 0x0a20_0000), (0x0a30_1000, 0x3000_0000), (0x3000_2000, 0x4000_0000)]);
    }

    #[test]
    fn a_tree_that_contradicts_itself_is_refused() {
        let plan = |tree: &[u8], loaded: &memory::Loaded| memory::plan(&DtbView::parse(tree).unwrap(), loaded).err();
        const BANK: (u64, u64) = (0x20_0000, 0x3fe0_0000);
        const FIRMWARE: (u64, u64) = (0x0840_0000, 0x100_0000);
        let good = memory_tree(&[BANK], FIRMWARE, &[]);
        assert_eq!(plan(&good, &LOADED), None);
        let bad = Some(HalError::InvalidArg);
        assert_eq!(plan(&fdt(&[], &[]), &LOADED), bad, "no memory");
        assert_eq!(plan(&memory_tree(&[BANK, (0x3000_0000, 0x2000_0000)], FIRMWARE, &[]), &LOADED), bad, "overlapping banks");
        assert_eq!(plan(&memory_tree(&[(0x20_0000, 0xf000_0000)], FIRMWARE, &[]), &LOADED), bad, "DRAM over devices");
        assert_eq!(plan(&memory_tree(&[BANK], (0x0200_0000, 0x10_0000), &[]), &LOADED), bad, "firmware over the kernel");
        assert_eq!(plan(&good, &memory::Loaded { dtb: span(0x4000_0000, 0x1000), ..LOADED }), bad, "a tree outside DRAM");
        assert_eq!(plan(&good, &memory::Loaded { initrd: span(0x0260_0000, 0x10_0000), ..LOADED }), bad, "an initrd over the kernel");
        let many: Vec<_> = (0..200).map(|n| (0x1000_0000 + n * 0x2000, 0x1000)).collect();
        assert_eq!(plan(&memory_tree(&[BANK], FIRMWARE, &many), &LOADED), bad, "more reservations than fit");
    }

    // --- the MicroDuck's tree and its retained console ---

    type Nodes<'a> = Vec<(&'a str, &'a [(&'a str, Vec<u8>)])>;

    fn ramoops_node(base: u64, console: u32) -> [(&'static str, Vec<u8>); 5] {
        let word = |v: u32| v.to_be_bytes().to_vec();
        [("compatible", b"ramoops\0".to_vec()), ("reg", reg(&[(base, 0xf_0000)])), ("record-size", word(0x2_0000)),
            ("console-size", word(console)), ("pmsg-size", word(0x5_0000))]
    }

    /// The board's nodes that matter here, with `banks` as the loader would add them.
    fn duck_tree(banks: &[(u64, u64)], ramoops: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let root = [("compatible", b"pollen,microduck-face-board-v1\0pollen,microduck-beta\0rockchip,rk3566\0".to_vec())];
        let memory = [("device_type", b"memory\0".to_vec()), ("reg", reg(banks))];
        let empty = [("reg", reg(&[(0, 0)]))];
        let mut nodes: Nodes = vec![("", &root), ("reserved-memory/drm-logo@0", &empty), ("reserved-memory/drm-cubic-lut@0", &empty),
            ("scmi-shmem@10f000", &[])];
        if !ramoops.is_empty() { nodes.push(("reserved-memory/ramoops@110000", ramoops)); }
        if !banks.is_empty() { nodes.push(("memory", &memory)); }
        fdt(&[], &nodes)
    }

    const DUCK: memory::Loaded = memory::Loaded { kernel: span(0x28_0000, 0x40_0000), dtb: span(0x0830_0000, 0x2_9000), initrd: span(0, 0),
        firmware: microduck::HELD };

    #[test]
    fn the_first_root_string_names_the_face_board() {
        let is_duck = |names: &[u8]| {
            let root = [("compatible", names.to_vec())];
            microduck::is_face_board_v1(&DtbView::parse(&fdt(&[], &[("", &root)])).unwrap())
        };
        assert!(is_duck(b"pollen,microduck-face-board-v1\0pollen,microduck-beta\0rockchip,rk3566\0"));
        assert!(!is_duck(b"pollen,microduck-beta\0rockchip,rk3566\0"), "the earlier board is wired differently");
        assert!(!is_duck(b"pollen,microduck-beta\0pollen,microduck-face-board-v1\0"), "not the first");
        assert!(!is_duck(b"radxa,zero3\0rockchip,rk3566\0"));
        assert!(!is_duck(b"\0pollen,microduck-face-board-v1\0"), "an empty first string");
        assert!(!is_duck(b"\xff\xfe\0pollen,microduck-face-board-v1\0"), "not UTF-8");
        assert!(!is_duck(b"pollen,microduck-face-board-v1"), "not terminated");
        assert!(!is_duck(b""));
        assert!(!microduck::is_face_board_v1(&DtbView::parse(&fdt(&[], &[])).unwrap()));
    }

    #[test]
    fn the_ducks_firmware_and_crash_log_stay_out_of_the_free_memory() {
        let node = ramoops_node(0x11_0000, 0x8_0000);
        let plan = |banks: &[(u64, u64)], loaded: &memory::Loaded| memory::plan(&DtbView::parse(&duck_tree(banks, &node)).unwrap(), loaded);
        let good = plan(&[(0, 0x3c40_0000)], &DUCK).unwrap();
        // The two empty placeholders at 0 are no reservations: page 0 is free.
        let mut reserved = good.reserved.as_slice().to_vec();
        reserved.sort_by_key(|r| r.base);
        assert_eq!(reserved, [span(0x10_f000, 0xf_1000), span(0x11_0000, 0xf_0000)]);
        let mut free: Vec<_> = good.free.as_slice().iter().map(|r| (r.base, r.base + r.size)).collect();
        free.sort();
        assert_eq!(free, [(0, 0x10_f000), (0x20_0000, 0x28_0000), (0x68_0000, 0x0830_0000), (0x0832_9000, 0x3c40_0000)]);
        // The same without a usable reservation.
        let mut off = node.to_vec();
        off.push(("status", b"disabled\0".to_vec()));
        for node in [&[][..], &off] {
            let tree = duck_tree(&[(0, 0x3c40_0000)], node);
            let plan = memory::plan(&DtbView::parse(&tree).unwrap(), &DUCK).unwrap();
            let (held, free) = (microduck::HELD, plan.free.as_slice());
            assert!(free.contains(&span(0, 0x10_f000)) && free.iter().any(|r| r.base == held.base + held.size), "free up to both edges");
            for r in free { assert!(r.base + r.size <= held.base || r.base >= held.base + held.size, "{r:x?} is held"); }
        }
        // The mailbox need not be in a bank.
        assert!(plan(&[(0x20_0000, 0x3c20_0000)], &DUCK).is_ok());
        assert_eq!(plan(&[], &DUCK), Err(HalError::InvalidArg), "no bank");
        for kernel in [span(0, 0x40_0000), span(0x10_0000, 0x1_0000), span(0x18_0000, 0x40_0000)] {
            assert_eq!(plan(&[(0, 0x3c40_0000)], &memory::Loaded { kernel, ..DUCK }), Err(HalError::InvalidArg), "a kernel over {kernel:x?}");
        }
    }

    #[test]
    fn the_console_zone_is_only_taken_as_the_tree_reserves_it() {
        let zone = |node: &[(&str, Vec<u8>)], held: &[Region]| {
            ramoops::console_zone(&DtbView::parse(&duck_tree(&[(0, 0x3c40_0000)], node)).unwrap(), held)
        };
        let good = ramoops_node(0x11_0000, 0x8_0000);
        assert_eq!(zone(&good, &[DUCK.kernel, DUCK.dtb, span(0x11_0000, 0)]), Some(span(0x13_0000, 0x1_0000)));
        assert_eq!(zone(&good, &[span(0x10_f000, 0x1000), span(0x20_0000, 0x1000)]), Some(span(0x13_0000, 0x1_0000)), "neighbours");
        assert_eq!(zone(&[], &[]), None, "not reserved");
        assert_eq!(zone(&ramoops_node(0x21_0000, 0x8_0000), &[]), None);
        assert_eq!(zone(&ramoops_node(0x11_0000, 0x4_0000), &[]), None);
        for held in [span(0, 0x40_0000), span(0x1f_f000, 0x1000), span(0x11_0000, 1)] { assert_eq!(zone(&good, &[held]), None, "{held:x?}"); }
        let mut off = good.to_vec();
        off.push(("status", b"disabled\0".to_vec()));
        assert_eq!(zone(&off, &[]), None);
        for (ecc, taken) in [(vec![0; 4], true), (vec![0, 0, 0, 16], false), (vec![0], false)] {
            let mut node = good.to_vec();
            node.push(("ecc-size", ecc));
            assert_eq!(zone(&node, &[]).is_some(), taken);
        }
        // Another owner of a part, and a node that is not the root's reservation.
        let root = [("compatible", b"pollen,microduck-face-board-v1\0".to_vec())];
        let firmware = |base| [("reg", reg(&[(base, 0x1000)]))];
        let tree = |memreserve: &[(u64, u64)], name, other| {
            let tree = fdt(memreserve, &[("", &root), (name, &good), ("reserved-memory/firmware", &firmware(other))]);
            ramoops::console_zone(&DtbView::parse(&tree).unwrap(), &[])
        };
        assert_eq!(tree(&[], "reserved-memory/ramoops@110000", 0x20_0000), Some(ramoops::ZONE));
        assert_eq!(tree(&[], "reserved-memory/ramoops@110000", 0x1f_f000), None);
        assert_eq!(tree(&[(0x10_f000, 0x2000)], "reserved-memory/ramoops@110000", 0x20_0000), None);
        assert_eq!(tree(&[], "soc/reserved-memory/ramoops@110000", 0x20_0000), None, "too deep");
    }

    /// What the stock system's pstore finds after a reset.
    fn pstore(bytes: &[u8]) -> Vec<u8> {
        let word = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
        let (start, size) = (word(4), word(8));
        assert_eq!(&bytes[..4], b"DBGC");
        assert!(start <= size && size <= bytes.len() - 12);
        [&bytes[12 + start..12 + size], &bytes[12..12 + start]].concat()
    }

    #[test]
    fn the_console_ring_keeps_the_newest_bytes() {
        use core::cell::RefCell;
        // DRAM as a reset leaves it: only what was cleaned.
        let mut cache = vec![0xee; 12 + 8];
        let (base, dram) = (cache.as_ptr() as usize, RefCell::new(vec![0xaa; 12 + 8]));
        let clean = |b: &[u8]| { let at = b.as_ptr() as usize - base; dram.borrow_mut()[at..at + b.len()].copy_from_slice(b); };
        let mut zone = ramoops::Zone::open(&mut cache, clean).unwrap();
        assert_eq!(pstore(&dram.borrow()), b"");
        for (text, kept) in [("abc", "abc"), ("", "abc"), ("defgh", "abcdefgh"), ("ij", "cdefghij"), ("0123456789abcdefghi", "bcdefghi")] {
            zone.append(text.as_bytes(), clean);
            assert_eq!(pstore(&dram.borrow()), kept.as_bytes(), "after {text:?}");
        }
        dram.borrow_mut().fill(0);
        zone.flush(clean);
        assert_eq!(pstore(&dram.borrow()), b"bcdefghi");
        assert!(ramoops::Zone::open(&mut [0; 12], |_| ()).is_none(), "no room for text");
    }

    #[test]
    fn the_tree_places_the_interrupt_controller() {
        let windows = |nodes: &[(&str, &[(&str, Vec<u8>)])]| gic::Windows::from_dtb(&DtbView::parse(&fdt(&[], nodes)).unwrap(), memory::APERTURE);
        let node = |ranges: &[(u64, u64)]| windows(&[("interrupt-controller@fd400000", &[("compatible", b"arm,gic-v3\0".to_vec()), ("reg", reg(ranges))])]);
        assert_eq!(windows(&[]), Ok(WINDOWS), "the documented addresses");
        assert_eq!(node(&[(0xfd40_0000, 0x1_0000), (0xfd46_0000, 0xc_0000)]), Ok(gic::Windows { gicr_len: 0xc_0000, ..WINDOWS }));
        assert_eq!(node(&[(0xfd40_0000, 0x1_0000)]), Err(HalError::InvalidArg));
        assert_eq!(node(&[(0xfd40_0000, 0x1_0000), (0xfd46_0000, 0x6_0000)]), Err(HalError::InvalidArg), "three cores");
        assert_eq!(node(&[(0x1000_0000, 0x1_0000), (0xfd46_0000, 0x8_0000)]), Err(HalError::InvalidArg), "outside the aperture");
    }

    // --- I2C and the servo UART ---

    const IMU: u64 = 0xfe5d_0000;

    /// What went over the bus.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Wire {
        Start,
        Sent(Vec<u8>),
        /// Bytes received, and whether the last was refused.
        Received(usize, bool),
        Stop,
    }

    /// One target on I2C4, below the controller's registers.
    #[derive(Default)]
    struct Target {
        addr: u8,
        /// Handed out in order by reads.
        data: Vec<u8>,
        given: usize,
        wire: Vec<Wire>,
        /// Set after an address byte with the read bit.
        reading: bool,
        addressed: bool,
        /// Holds the clock low for ever.
        stretches: bool,
    }

    impl MockDevice for Target {
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            let ipd = IMU + i2c::IPD;
            let raise = |regs: &mut MockRegs, bit| { let old = regs.get(ipd); regs.set(ipd, old | bit); };
            let Some(off) = addr.checked_sub(IMU).filter(|&o| o < 0x1000) else { return false };
            match off {
                i2c::IPD => {
                    let old = regs.get(ipd);
                    regs.set(ipd, old & !v);
                    return true;
                }
                i2c::CON if v & i2c::CON_START != 0 => {
                    (self.addressed, self.reading) = (false, false);
                    self.wire.push(Wire::Start);
                    raise(regs, i2c::IPD_START);
                }
                i2c::CON if v & i2c::CON_STOP != 0 => {
                    self.wire.push(Wire::Stop);
                    raise(regs, i2c::IPD_STOP);
                }
                i2c::MTXCNT => {
                    let sent: Vec<u8> = (0..u64::from(v)).map(|i| (regs.get(IMU + i2c::TXDATA0 + i / 4 * 4) >> (i % 4 * 8)) as u8).collect();
                    let known = self.addressed || sent[0] >> 1 == self.addr;
                    if !self.addressed { self.reading = sent[0] & 1 != 0; }
                    self.addressed = known;
                    self.wire.push(Wire::Sent(sent));
                    if !self.stretches { raise(regs, if known { i2c::IPD_MBTF } else { i2c::IPD_NAKRCV }); }
                }
                i2c::MRXCNT => {
                    let con = regs.get(IMU + i2c::CON);
                    match con & (3 << 1) {
                        i2c::CON_MOD_TRX => {
                            let (to, reg) = (regs.get(IMU + i2c::MRXADDR), regs.get(IMU + i2c::MRXRADDR));
                            assert_eq!((to >> 24, reg >> 24, to & 1), (1, 1, 0), "one valid byte each, to be written");
                            self.wire.extend([Wire::Sent(vec![to as u8, reg as u8]), Wire::Start, Wire::Sent(vec![to as u8 | 1])]);
                            (self.addressed, self.reading) = (to as u8 >> 1 == self.addr, true);
                        }
                        i2c::CON_MOD_RX => assert!(self.reading, "nothing was addressed for reading"),
                        mode => panic!("a receive in mode {mode}"),
                    }
                    if !self.addressed {
                        raise(regs, i2c::IPD_NAKRCV);
                        return false;
                    }
                    for i in 0..u64::from(v) {
                        let word = IMU + i2c::RXDATA0 + i / 4 * 4;
                        let byte = u32::from(self.data[self.given]) << (i % 4 * 8);
                        let old = if i % 4 == 0 { 0 } else { regs.get(word) };
                        regs.set(word, old | byte);
                        self.given += 1;
                    }
                    self.wire.push(Wire::Received(v as usize, con & i2c::CON_LASTACK != 0));
                    if !self.stretches { raise(regs, i2c::IPD_MBRF); }
                }
                _ => {}
            }
            false
        }
    }

    fn imu(target: Target) -> MockMmio<Target> {
        let io = soc(target);
        io.set(IMU + i2c::CON, 3 << 16);
        io
    }

    fn wire(io: &MockMmio<Target>) -> Vec<Wire> { core::mem::take(&mut io.dev.borrow_mut().wire) }

    #[test]
    fn the_imu_bus_runs_at_375_khz_and_identifies_the_imu() {
        assert_eq!(i2c::scl_rate(24_000_000, 4, 2), 375_000);
        let io = imu(Target { addr: 0x6a, data: vec![0x70], ..Default::default() });
        let mut bus = wiring::imu_bus(&io, &[27, 28]).unwrap();
        assert_eq!(io.get(IMU + i2c::CLKDIV), 2 << 16 | 4);
        let mux = io.writes().iter().position(|w| w.0 == pinmux::SYS_GRF + 0x68).unwrap();
        let reset = io.writes().iter().rposition(|w| w.0 == CRU + 0x458).unwrap();
        assert!(reset < mux, "the pins meet a controller out of reset");
        // LSM6DSV16X WHO_AM_I.
        let mut id = [0];
        bus.read_reg(0x6a, 0x0f, &mut id).unwrap();
        assert_eq!(id, [0x70]);
        assert_eq!(wire(&io), [Wire::Start, Wire::Sent(vec![0xd4, 0x0f]), Wire::Start, Wire::Sent(vec![0xd5]), Wire::Received(1, true), Wire::Stop]);
        io.set(IMU + i2c::CON, 1 << 16);
        assert_eq!(wiring::imu_bus(&io, &[27, 28]).err(), Some(SocError::NoDevice), "another controller version");
        // Version 4 is only known from I2C3.
        for (port, header) in [(IMU, [27, 28]), (IMU + 0x1_0000, [31, 29])] {
            for version in [0, 2, 4, 5, 0xffff] {
                io.set(port + i2c::CON, version << 16);
                assert_eq!(wiring::imu_bus(&io, &header).err(), Some(SocError::NoDevice), "version {version}");
            }
            io.set(port + i2c::CON, 3 << 16);
            assert!(wiring::imu_bus(&io, &header).is_ok());
        }
        assert_eq!(wiring::imu_bus(&io, &[16, 18]).err(), Some(SocError::InvalidArg), "UART pins");
    }

    const HEAD: u64 = 0xfe5c_0000;

    /// The AW2023 on I2C3. A transfer is `(register, written value)`, or `None` for a read.
    #[derive(Default)]
    struct Led {
        regs: Vec<u8>,
        transfers: Vec<(u8, Option<u8>)>,
        /// The transfers it does not acknowledge, and those it never lets end.
        refuses: Vec<usize>,
        stuck: Vec<usize>,
        /// Those whose STOP never completes.
        unstopped: Vec<usize>,
        /// Those with a NACK that shows only together with the STOP.
        late: Vec<usize>,
    }

    impl MockDevice for Led {
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            let Some(off) = addr.checked_sub(HEAD).filter(|&o| o < 0x1000) else { return false };
            let pending = regs.get(HEAD + i2c::IPD);
            let raise = |regs: &mut MockRegs, bit| regs.set(HEAD + i2c::IPD, pending | bit);
            let transfer = match off {
                i2c::IPD => {
                    regs.set(HEAD + i2c::IPD, pending & !v);
                    return true;
                }
                i2c::CON if v & i2c::CON_START != 0 => { raise(regs, i2c::IPD_START); return false; }
                i2c::CON if v & i2c::CON_STOP != 0 => {
                    let n = self.transfers.len() - 1;
                    let stop = if self.unstopped.contains(&n) { 0 } else { i2c::IPD_STOP };
                    raise(regs, stop | if self.late.contains(&n) { i2c::IPD_NAKRCV } else { 0 });
                    return false;
                }
                i2c::MTXCNT => {
                    let [to, reg, value, _] = regs.get(HEAD + i2c::TXDATA0).to_le_bytes();
                    assert_eq!((to, v), (0x45 << 1, 3));
                    (reg, Some(value))
                }
                i2c::MRXCNT => {
                    assert_eq!((regs.get(HEAD + i2c::MRXADDR), v), (1 << 24 | 0x45 << 1, 1));
                    (regs.get(HEAD + i2c::MRXRADDR) as u8, None)
                }
                _ => return false,
            };
            let n = self.transfers.len();
            self.transfers.push(transfer);
            if self.stuck.contains(&n) { return false; }
            if self.refuses.contains(&n) { raise(regs, i2c::IPD_NAKRCV); return false; }
            match transfer {
                (0, Some(0x55)) => self.regs[1..].fill(0),
                (reg, Some(value)) => self.regs[usize::from(reg)] = value,
                (reg, None) => regs.set(HEAD + i2c::RXDATA0, self.regs[usize::from(reg)].into()),
            }
            raise(regs, if transfer.1.is_some() { i2c::IPD_MBTF } else { i2c::IPD_MBRF });
            false
        }
    }

    fn face(refuses: Vec<usize>, stuck: Vec<usize>) -> MockMmio<Led> {
        let mut led = Led { regs: vec![0; 0x40], refuses, stuck, ..Default::default() };
        // What the stock system may have left on.
        (led.regs[0], led.regs[1], led.regs[0x30]) = (0x09, 1, 7);
        let io = soc(led);
        io.set(HEAD + i2c::CON, 3 << 16);
        io
    }

    /// As `face`, with the STOP of transfer `n` never completing.
    fn unstopped(refuses: Vec<usize>, n: usize) -> MockMmio<Led> {
        let io = face(refuses, vec![]);
        io.dev.borrow_mut().unstopped = vec![n];
        io
    }

    /// As `face`, with a NACK of the transfers `late` seen only with their STOP.
    fn late(late: Vec<usize>) -> MockMmio<Led> {
        let io = face(vec![], vec![]);
        io.dev.borrow_mut().late = late;
        io
    }

    const LIGHT: [(u8, Option<u8>); 9] = [(0x00, None), (0x00, Some(0x55)), (0x00, None), (0x01, None), (0x01, Some(0x01)),
        (0x04, Some(0x02)), (0x32, Some(0x0f)), (0x35, Some(0xff)), (0x30, Some(0x02))];

    #[test]
    fn the_green_led_lights_at_5_ma_and_blinks() {
        let io = face(vec![], vec![]);
        let (mut bus, mut led) = Aw2023::start(&io).unwrap().into_parts();
        assert_eq!(io.dev.borrow().transfers, LIGHT);
        assert!(Route::HeadBus.is_connected(&io));
        assert_eq!(io.get(HEAD + i2c::CLKDIV), 2 << 16 | 4, "375 kHz");
        assert_eq!(io.writes_to(CRU + 0x458), [0x00c0_00c0, 0x00c0_0000]);
        assert_eq!(io.writes_to(CRU + 0x378), [0x0030_0000]);
        // Neither the PMIC's bus nor the EEPROM's is touched.
        assert!(io.writes().iter().all(|w| w.0 & !0xffff != 0xfdd4_0000 && w.0 & !0xffff != 0xfe5a_0000));
        let start = io.now_us() * 1000;
        for (after, level) in [(0, None), (499, None), (500, Some(0)), (999, None), (1_000, Some(0xff)), (1_004, None), (1_500, Some(0))] {
            io.dev.borrow_mut().transfers.clear();
            led.beat(&mut bus, start + after * 1_000_000).unwrap();
            let sent: Vec<_> = level.map(|v| (0x35, Some(v))).into_iter().collect();
            assert_eq!(io.dev.borrow().transfers, sent, "at {after} ms");
        }
    }

    #[test]
    fn a_failed_transfer_leaves_the_led_alone() {
        for (n, step) in [(0, 2), (1, 3), (3, 5), (4, 6), (5, 7), (6, 8), (7, 9), (8, 10)] {
            for (io, error) in [(face(vec![n], vec![]), SocError::Nak), (face(vec![], vec![n]), SocError::Timeout), (unstopped(vec![], n), SocError::Timeout)] {
                assert_eq!(Aw2023::start(&io).err(), Some(LedFault { step, error }));
                // So a lost current limit, transfer 5, never meets an enabled output.
                assert_eq!(io.dev.borrow().transfers, LIGHT[..=n], "nothing after step {step}");
            }
        }
        // The same for a write whose NACK shows only with the STOP. Step 7 sets the current limit,
        // step 10 the output. A read ends with a NACK anyway.
        for (n, step) in [(1, 3), (4, 6), (5, 7), (6, 8), (7, 9), (8, 10)] {
            let io = late(vec![n]);
            assert_eq!(Aw2023::start(&io).err(), Some(LedFault { step, error: SocError::Nak }));
            assert_eq!(io.dev.borrow().transfers, LIGHT[..=n], "nothing after step {step}");
            let io = late(vec![n]);
            io.dev.borrow_mut().unstopped = vec![n];
            assert_eq!(Aw2023::start(&io).err(), Some(LedFault { step, error: SocError::Timeout }), "the STOP comes first");
        }
        assert!(Aw2023::start(&late(vec![0, 2, 3])).is_ok());
        let io = face(vec![], vec![]);
        io.dev.borrow_mut().regs[0] = 0x0a;
        assert_eq!(Aw2023::start(&io).err(), Some(LedFault { step: 2, error: SocError::NoDevice }));
        assert_eq!(io.dev.borrow().transfers, LIGHT[..1], "another chip is not written to");
        for dead in [0, u32::MAX] {
            let io = face(vec![], vec![]);
            io.set(HEAD + i2c::CON, dead);
            assert_eq!(Aw2023::start(&io).err(), Some(LedFault { step: 1, error: SocError::NoDevice }));
            assert_eq!(io.dev.borrow().transfers, []);
        }
    }

    #[test]
    fn the_head_bus_takes_the_manuals_and_the_silicons_version_only() {
        for con in [0x0003_0000, 0x0004_0300] {
            let io = face(vec![], vec![]);
            io.set(CRU + 0x378, 0x0030);
            io.set(HEAD + i2c::CON, con);
            assert_eq!(wiring::head_bus_con(&io), None, "not read without a clock");
            assert!(Aw2023::start(&io).is_ok(), "{con:#x}");
            assert_eq!(io.dev.borrow().transfers, LIGHT);
            assert!(wiring::head_bus_con(&io).is_some());
        }
        for version in [0, 1, 2, 5, 0x0100, 0x0104, 0xffff] {
            let io = face(vec![], vec![]);
            io.set(HEAD + i2c::CON, version << 16 | 0x300);
            assert_eq!(wiring::head_bus(&io).err(), Some(SocError::NoDevice), "version {version}");
            assert_eq!(io.dev.borrow().transfers, []);
        }
        // A controller that gives no identity: nothing is written to the chip.
        let io = face(vec![], vec![0]);
        io.set(HEAD + i2c::CON, 0x0004_0300);
        assert_eq!(Aw2023::start(&io).err(), Some(LedFault { step: 2, error: SocError::Timeout }));
        assert_eq!(io.dev.borrow().transfers, LIGHT[..1]);
    }

    #[test]
    fn the_led_may_be_silent_only_while_it_resets() {
        let reads = microduck::RECOVERY_READS as usize;
        let io = face((2..1 + reads).collect(), vec![]);
        assert!(Aw2023::start(&io).is_ok(), "the last read answers");
        assert_eq!(io.dev.borrow().transfers.len(), LIGHT.len() + reads - 1);
        let io = face((2..100).collect(), vec![]);
        assert_eq!(Aw2023::start(&io).err(), Some(LedFault { step: 4, error: SocError::Nak }));
        assert_eq!(io.dev.borrow().transfers.len(), 2 + reads, "bounded");
        let io = face(vec![2], vec![3]);
        assert_eq!(Aw2023::start(&io).err(), Some(LedFault { step: 4, error: SocError::Timeout }), "not a NACK");
        assert_eq!(io.dev.borrow().transfers.len(), 4);
        for refuses in [vec![], vec![2]] {
            let io = unstopped(refuses, 2);
            assert_eq!(Aw2023::start(&io).err(), Some(LedFault { step: 4, error: SocError::Timeout }), "a STOP must complete even here");
            assert_eq!(io.dev.borrow().transfers.len(), 3);
        }
    }

    #[test]
    fn a_failed_beat_is_reported_in_time() {
        for (io, error) in [(face(vec![10], vec![]), SocError::Nak), (face(vec![], vec![10]), SocError::Timeout), (unstopped(vec![], 10), SocError::Timeout),
            (late(vec![10]), SocError::Nak)] {
            let (mut bus, mut led) = Aw2023::start(&io).unwrap().into_parts();
            let at = |n: u64| (io.now_us() * 1000) + n * microduck::HALF_PERIOD_NS;
            let (first, second) = (at(1), at(2));
            assert_eq!(led.beat(&mut bus, first), Ok(()));
            let before = io.now_us();
            assert_eq!(led.beat(&mut bus, second), Err(error));
            assert!(io.now_us() - before < 5_000, "the timer interrupt is not held up");
            assert_eq!(io.dev.borrow().transfers.len(), 11, "one try");
        }
    }

    #[test]
    fn plain_transfers_for_a_target_without_registers() {
        let data: Vec<u8> = (0..33).map(|n| n ^ 0xa5).collect();
        let io = imu(Target { addr: 0x4a, data: data.clone(), ..Default::default() });
        let mut bus = I2c::new(&io, IMU);
        bus.write_plain(0x4a, &[5, 0, 1, 0, 1]).unwrap();
        assert_eq!(wire(&io), [Wire::Start, Wire::Sent(vec![0x94, 5, 0, 1, 0, 1]), Wire::Stop]);
        let mut buf = [0; 33];
        bus.read_plain(0x4a, &mut buf).unwrap();
        assert_eq!(buf, data[..]);
        assert_eq!(wire(&io), [Wire::Start, Wire::Sent(vec![0x95]), Wire::Received(32, false), Wire::Received(1, true), Wire::Stop],
            "only the last byte of all is refused");
        assert_eq!(bus.read_plain(0x4a, &mut []), Err(SocError::InvalidArg));
    }

    #[test]
    fn a_missing_target_and_a_stuck_clock_end_with_a_stop() {
        let io = imu(Target { addr: 0x4a, data: vec![0; 4], ..Default::default() });
        let mut bus = I2c::new(&io, IMU);
        let mut buf = [0; 4];
        assert_eq!(bus.read_plain(0x4b, &mut buf), Err(SocError::Nak));
        assert_eq!(bus.write_plain(0x4b, &[1]), Err(SocError::Nak));
        assert_eq!(bus.read_reg(0x4b, 0, &mut buf), Err(SocError::Nak));
        assert_eq!(wire(&io).iter().filter(|w| **w == Wire::Stop).count(), 3);
        io.dev.borrow_mut().stretches = true;
        let mut bus = I2c::new(&io, IMU).with_timeout_us(500);
        let start = io.now_us();
        assert_eq!(bus.write_plain(0x4a, &[1]), Err(SocError::Timeout));
        assert!((500..5_000).contains(&(io.now_us() - start)));
        assert_eq!(wire(&io).last(), Some(&Wire::Stop));
    }

    #[test]
    fn a_servo_uart_gets_its_clock_before_its_pins() {
        for (header, uart, select) in [([16, 18], 0xfe68_0000, CRU + 0x1e8), ([32, 33], 0xfe69_0000, CRU + 0x1f0)] {
            let io = plain();
            wiring::servo_uart(&io, &header, 1_000_000).unwrap();
            assert_eq!(io.writes()[0], (select, 0x337f_021d), "480 MHz over 30");
            assert!(io.writes_to(uart).contains(&1), "divisor 1");
            assert!(io.writes().last().unwrap().0 < uart, "the mux comes last");
        }
        let io = plain();
        assert_eq!(wiring::servo_uart(&io, &[], 1_000_000).err(), Some(SocError::InvalidArg), "the MicroDuck's bus is on no header pin");
        assert_eq!(wiring::servo_uart(&io, &[27, 28], 1_000_000).err(), Some(SocError::InvalidArg));
        assert_eq!(wiring::servo_uart(&io, &[16, 18], 4_000_000).err(), Some(SocError::InvalidArg));
        assert_eq!(io.writes(), []);
    }
    // --- the MicroDuck's Wi-Fi SDIO ---

    const SDIO: u64 = 0xfe2c_0000;
    const GPIO2: u64 = 0xfe75_0000;
    const G: u64 = pinmux::SYS_GRF;

    /// SDMMC1 is one controller for the whole program, so tests that open it take turns. Goes first in a
    /// test, and with it out last.
    fn sdmmc1() -> std::sync::MutexGuard<'static, ()> {
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        TURN.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// SDMMC1 with a simulated SDIO radio behind it: two functions and a device ID of no real chip, or
    /// [`Radio::stock`].
    struct Radio {
        /// Function 0 and the registers of the others.
        f0: Vec<u8>,
        io: Vec<u8>,
        functions: u32,
        s18a: bool,
        /// Index of the command that gets no answer.
        silent: Option<u32>,
        /// Data line 0 stays low after CMD11.
        stuck_switch: bool,
        /// CRC errors to put on the next transfers.
        bad_crc: u32,
        /// CMD53 reads that get a response and then no data.
        mute: u32,
        commands: Vec<(u32, u32)>,
        selected: bool,
        clock: u32,
        /// CMD11 was accepted and the clock is not back yet.
        switching: bool,
        busy: u32,
        /// Reads of the status that show busy after each command.
        slow: u32,
        fifo: std::collections::VecDeque<u32>,
        /// An HCI user runs.
        hci_active: bool,
        /// Bluetooth gets a user at the first CMD5.
        hci_wakes_at_cmd5: bool,
        /// Where a CMD53 write puts its data, and how much is missing.
        writing: Option<(usize, usize)>,
        /// The pin of `WIFI_REG_ON` stays low whatever drives it.
        power_stuck_low: bool,
        /// Or high.
        power_stuck_high: bool,
        /// Commands that came at 12 MHz, and how many of them get a good answer.
        fast: Vec<(u32, u32)>,
        fast_answers: usize,
        /// From the first that gets none on, data line 0 stays low.
        jams: bool,
        /// The bits of the functions that never become ready.
        never_ready: u8,
        /// Reads of the status that show busy after a good CMD53 read.
        busy_after_read: u32,
        /// A function once enabled stays so.
        enable_stuck: bool,
        /// Reads of the status that show the controller's data side at work after a good CMD53 read. Until
        /// then it refuses a clock update that does not wait for it.
        closing: u32,
        /// This many updates to 12 MHz after a CMD53 that have the first number in `CLKENA` are refused: 0 sets
        /// the divider, 1 starts the clock. The one right after a reset is not.
        refuses_12mhz: Option<(u32, u32)>,
        was_reset: bool,
        /// Data line 0 is low while the card has no clock. An update that waits is not taken then.
        busy_when_stopped: bool,
        /// The last byte that function 0 sends depends on how many CMD53 came before.
        counts_reads: bool,
        /// Reads of the I/O ready register until function 3 shows in it.
        ready_after: u32,
        /// It still runs as the stock system left it, and offers no voltage until its power was off.
        warm: bool,
        /// After the first CMD53 the controller takes no stop of the clock, not even after a reset.
        never_stops: bool,
        /// The clock controller does not close the controller's gates.
        gate_stuck: bool,
        /// It has the chip's own registers, and a boot ROM that starts what it gets. Nothing answers after that.
        has_rom: bool,
        /// What the boot ROM got, by transfer.
        bursts: Vec<Vec<u8>>,
        /// After so many good CMD53, one has a CRC error.
        bad_crc_at: Option<u32>,
        /// Once its firmware runs, the Bluetooth side asks for the SoC.
        wakes_bluetooth: bool,
    }

    impl Radio {
        fn new(s18a: bool) -> Self {
            let mut f0 = vec![0; 0x1300];
            (f0[0], f0[1], f0[8]) = (0x43, 0x03, 0x02);
            for (at, pointer) in [(0x09, 0x1000u32), (0x109, 0x1100), (0x209, 0x1200)] { f0[at..at + 3].copy_from_slice(&pointer.to_le_bytes()[..3]); }
            (f0[0x100], f0[0x200]) = (0x07, 0x02);
            f0[0x1000..0x1011].copy_from_slice(&[0x20, 4, 0x97, 0x02, 0x5a, 0x5a, 0x21, 2, 0x0c, 0, 0x22, 4, 0, 0, 2, 0x32, 0xff]);
            for (at, block) in [(0x1100, 512u16), (0x1200, 256)] {
                f0[at..at + 3].copy_from_slice(&[0x22, 42, 1]);
                f0[at + 14..at + 16].copy_from_slice(&block.to_le_bytes());
                (f0[at + 30], f0[at + 44]) = (10, 0xff);
            }
            Self { f0, io: vec![0; 0x2000], functions: 2, s18a, silent: None, stuck_switch: false, bad_crc: 0, mute: 0, commands: vec![], selected: false,
                clock: 0, switching: false, busy: 0, slow: 0, fifo: Default::default(), hci_active: false, hci_wakes_at_cmd5: false, writing: None, power_stuck_low: false, power_stuck_high: false,
                fast: vec![], fast_answers: usize::MAX, jams: false, never_ready: 0, busy_after_read: 0, enable_stuck: false,
                closing: 0, refuses_12mhz: None, was_reset: false, busy_when_stopped: false, counts_reads: false, ready_after: 0, warm: false, never_stops: false, gate_stuck: false, has_rom: false, bursts: vec![], bad_crc_at: None, wakes_bluetooth: false }
        }

        /// All seven functions of the real chip.
        fn stock(s18a: bool) -> Self {
            let mut card = Self::new(s18a);
            card.functions = 7;
            card.f0.resize(0x1800, 0);
            for (n, id) in (1..).zip(IDENTITY) {
                let (fbr, cis) = (n * 0x100, 0x1000 + n * 0x100);
                card.f0[fbr] = id.class;
                card.f0[fbr + 9..fbr + 12].copy_from_slice(&(cis as u32).to_le_bytes()[..3]);
                card.f0[cis..cis + 3].copy_from_slice(&[0x22, 42, 1]);
                card.f0[cis + 14..cis + 16].copy_from_slice(&512u16.to_le_bytes());
                card.f0[cis + 30] = 10;
                let ([v0, v1], [d0, d1]) = (id.vendor.to_le_bytes(), id.device.to_le_bytes());
                card.f0[cis + 44..cis + 51].copy_from_slice(&[0x20, 4, v0, v1, d0, d1, 0xff]);
            }
            card
        }

        fn ready_r4(&self) -> u32 { 0x80ff_8000 | self.functions << 28 | u32::from(self.s18a) << 24 }

        /// The response, or none.
        fn answer(&mut self, regs: &mut MockRegs, index: u32, arg: u32) -> Option<u32> {
            if self.silent == Some(index) { return None; }
            let (address, function) = ((arg >> 9 & 0x1_ffff) as usize, arg >> 28 & 7);
            match index {
                52 if arg == 0x8000_0c08 => { self.selected = false; Some(8) }
                0 => Some(0),
                5 if self.selected => None,
                5 if self.warm => Some(self.ready_r4() & 0xff00_0000),
                5 if arg == 0 => Some(self.ready_r4() & !(0x81 << 24)),
                5 => { assert_eq!(arg, 0x01ff_8000); Some(self.ready_r4()) }
                11 if self.s18a => { self.switching = true; Some(0) }
                3 => Some(0x0001_0000),
                7 if arg == 0x0001_0000 => { (self.selected, self.busy) = (true, 5); Some(0) }
                52 if self.selected && function == 0 => {
                    let kept = if address == 2 && self.enable_stuck { self.f0[2] } else { 0 };
                    if arg >> 31 != 0 { self.f0[address] = arg as u8 | kept; }
                    if address == 2 { self.f0[3] = self.f0[2] & !self.never_ready; }
                    if self.has_rom && arg >> 31 != 0 {
                        match address {
                            0xfa => {
                                self.f0[0xe9] |= arg as u8;
                                if self.f0[0xe9] == 3 { (self.f0[0xec], self.f0[0xf8]) = (0x11, 0x38); }
                            }
                            0xf1 => self.f0[0xf5] = 1,
                            _ => {}
                        }
                    }
                    if address == 3 && self.f0[3] & 1 << 3 != 0 && self.ready_after != 0 {
                        self.ready_after -= 1;
                        return Some((self.f0[3] & !(1 << 3)).into());
                    }
                    Some(self.f0[address].into())
                }
                53 if self.selected => { self.transfer(regs, arg, address); Some(0) }
                _ => None,
            }
        }

        fn transfer(&mut self, regs: &mut MockRegs, arg: u32, at: usize) {
            let (len, block) = (regs.get(SDIO + dwmmc::BYTCNT) as usize, regs.get(SDIO + dwmmc::BLKSIZ) as usize);
            let expected = match ((arg & 0x1ff) as usize, arg >> 27 & 1 != 0) {
                (0, true) => panic!("blocks without an end"),
                (count, true) => {
                    let fbr = (arg >> 28 & 7) as usize * 0x100;
                    assert_eq!(block, usize::from(u16::from_le_bytes([self.f0[fbr + 0x10], self.f0[fbr + 0x11]])), "the block size of the function");
                    count * block
                }
                (0, false) => 512,
                (count, false) => count,
            };
            assert_eq!(len, expected, "the controller and the card agree");
            assert_eq!(len % block, 0);
            assert_eq!((self.f0[7], regs.get(SDIO + dwmmc::CTYPE)), (0x82, 1), "4 bits on both sides");
            let status = regs.get(SDIO + dwmmc::RINTSTS);
            if let Some(left) = self.bad_crc_at {
                self.bad_crc_at = left.checked_sub(1);
                if left == 0 { self.bad_crc = 1; }
            }
            if self.bad_crc != 0 {
                self.bad_crc -= 1;
                regs.set(SDIO + dwmmc::RINTSTS, status | dwmmc::INT_DCRC);
            } else if arg >> 31 != 0 {
                assert_ne!(arg >> 28 & 7, 0, "a CMD53 write to function 0");
                self.writing = Some((at, len));
            } else if self.mute != 0 {
                self.mute -= 1;
            } else if arg >> 28 & 7 == 0 {
                // The stock system's read. What the card sends from that one address counts up here.
                assert_eq!((arg, block), (0x0120_0100, 256), "no other CMD53 goes to function 0");
                (self.busy, self.closing) = (self.busy_after_read, 30);
                self.fifo.extend((0..64).map(|i| i * 0x0404_0404 + 0x0302_0100));
                if self.counts_reads { self.fifo[63] ^= (self.commands.iter().filter(|c| c.0 == 53).count() as u32) << 24; }
                regs.set(SDIO + dwmmc::RINTSTS, status | dwmmc::INT_DTO);
            } else {
                assert!(len <= 1024 && self.fifo.is_empty());
                self.fifo.extend(self.io[at..at + len].chunks(4).map(|c| c.iter().rev().fold(0, |w, &b| w << 8 | u32::from(b))));
                regs.set(SDIO + dwmmc::RINTSTS, status | dwmmc::INT_DTO);
            }
        }

        fn command(&mut self, regs: &mut MockRegs, cmd: u32) {
            use dwmmc::*;
            let (index, arg) = (cmd & 0x3f, regs.get(SDIO + CMDARG));
            assert!(regs.get(GPIO2 + 4) & 1 != 0 && regs.get(GPIO2 + 0xc) & 1 != 0, "CMD{index} without power");
            assert_eq!([0x20, 0x24, 0x28, 0x30].map(|r| regs.get(G + r)), [0x1000, 0x1111, 1, 0], "CMD{index} on open pads");
            let is_fast = regs.get(SDIO + CLKDIV) == 1;
            assert!(is_fast || regs.get(SDIO + CLKDIV) == 30, "CMD{index}: 12 MHz or 400 kHz at most");
            assert!(!is_fast || self.selected && self.functions == 7 && regs.get(SDIO + CTYPE) == 1, "CMD{index}: 12 MHz before the chip is known");
            assert_eq!((self.clock, regs.get(SDIO + UHS_REG), regs.get(CRU + 0x178) & 0x7000), (1, 1, 0), "CMD{index}: 1.8 V, from the crystal");
            assert!(!self.switching, "CMD{index} during the switch");
            assert_eq!(cmd & CMD_CHECK_CRC == 0, matches!(index, 0 | 5), "R4 has no CRC");
            self.commands.push((index, arg));
            self.hci_active |= self.hci_wakes_at_cmd5 && index == 5;
            if is_fast {
                self.fast.push((index, arg));
                if self.fast.len() > self.fast_answers {
                    if self.jams { self.busy = u32::MAX; }
                    let old = regs.get(SDIO + RINTSTS);
                    return regs.set(SDIO + RINTSTS, old | INT_CMD_DONE | INT_RCRC);
                }
            }
            let answer = self.answer(regs, index, arg);
            self.busy = self.busy.max(self.slow);
            let old = regs.get(SDIO + RINTSTS);
            // The card asks for service on bit 24, as the robot's controller showed it. Its low data lines
            // during a voltage switch look the same.
            let irq = u32::from(self.f0[5] != 0 || self.switching) << 24;
            regs.set(SDIO + RINTSTS, old | irq | if answer.is_some() { INT_CMD_DONE } else { INT_RTO });
            regs.set(SDIO + RESP0, answer.unwrap_or(0));
        }
    }

    impl MockDevice for Radio {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            if addr == 0xfe65_007c { assert_eq!(regs.get(CRU + 0x36c) & 0x1000, 0, "UART1 without its bus clock"); }
            if addr == GPIO2 + gpio::LEVEL {
                // Pins 16 and up: what an output drives, and C0 only once its pad is a GPIO.
                let driven = regs.get(GPIO2 + 4) & regs.get(GPIO2 + 0xc);
                let c0_is_low = self.power_stuck_low || regs.get(G + 0x30) & 7 != 0;
                let bt_wake = u32::from(self.wakes_bluetooth && self.f0[0xf8] == 0x41) << 10;
                return Some((driven & !u32::from(c0_is_low) | u32::from(self.power_stuck_high)) << 16 | regs.get(addr) & 0xffff | bt_wake);
            }
            if (SDIO..SDIO + 0x4000).contains(&addr) { assert_eq!(regs.get(CRU + 0x33c) & 0xc, 0, "SDMMC1 read behind its closed gate"); }
            match addr.checked_sub(SDIO)? {
                dwmmc::STATUS => {
                    self.busy = self.busy.saturating_sub(1);
                    let closing = self.closing != 0;
                    self.closing = self.closing.saturating_sub(1);
                    Some((self.fifo.len() as u32) << 17 | if self.busy != 0 || self.switching || self.busy_when_stopped && self.clock == 0 { dwmmc::STATUS_DATA_BUSY } else { 0 }
                        | if closing { dwmmc::STATUS_DATA_MC_BUSY } else { 0 })
                }
                dwmmc::DATA => Some(self.fifo.pop_front().expect("an empty FIFO")),
                _ => None,
            }
        }

        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            use dwmmc::*;
            if addr == GPIO2 + 4 && v & 0x0001_0001 == 0x0001_0000 {
                assert_eq!(self.clock, 0, "the card clock stops before the power goes");
                let pads = [0x90, 0x94, 0x20, 0x24, 0x28].map(|r| regs.get(G + r));
                assert_eq!((pads, regs.get(GPIO2 + 8) & 0x1f8, regs.get(SDIO + PWREN)), ([0xaa80, 2, 0, 0, 0], 0, 0), "nothing feeds the radio through its pads");
                (self.selected, self.warm) = (false, false);
                self.f0[2..4].fill(0);
            }
            if (addr, v) == (CRU + 0x33c, 0x000c_000c) {
                if !self.gate_stuck { self.clock = 0; }
                return self.gate_stuck;
            }
            let Some(off) = addr.checked_sub(SDIO).filter(|&o| o < 0x4000) else { return false };
            assert_eq!(regs.get(CRU + 0x33c) & 0xc, 0, "SDMMC1 written behind its closed gate");
            match off {
                CTRL => {
                    if v & CTRL_FIFO_RESET != 0 { self.fifo.clear(); }
                    if v & CTRL_RESET != 0 { (self.writing, self.closing, self.was_reset) = (None, 0, true); }
                    regs.set(addr, v & !CTRL_ALL_RESETS);
                }
                RINTSTS => { let old = regs.get(addr); regs.set(addr, old & !v); }
                CMD if self.busy_when_stopped && self.clock == 0 && v & CMD_UPDATE_CLOCK_ONLY != 0 && v & CMD_WAIT_PRVDATA != 0 => regs.set(addr, v),
                CMD if v & CMD_UPDATE_CLOCK_ONLY != 0 => {
                    let after_reset = std::mem::take(&mut self.was_reset);
                    let refused = !after_reset && self.refuses_12mhz.is_some_and(|r| r.0 == regs.get(SDIO + CLKENA) && r.1 != 0) && regs.get(SDIO + CLKDIV) == 1
                        && self.commands.iter().any(|c| c.0 == 53);
                    let goes_on = self.never_stops && regs.get(SDIO + CLKENA) == 0 && self.commands.iter().any(|c| c.0 == 53);
                    if refused || goes_on || self.closing != 0 && v & CMD_WAIT_PRVDATA == 0 {
                        if let Some((_, left)) = self.refuses_12mhz.as_mut().filter(|_| refused) { *left -= 1; }
                        let old = regs.get(SDIO + RINTSTS);
                        (regs.set(SDIO + RINTSTS, old | INT_HLE), regs.set(addr, v & !CMD_START));
                        return true;
                    }
                    let clock = regs.get(SDIO + CLKENA);
                    if self.clock == 0 && clock != 0 && !self.stuck_switch { self.switching = false; }
                    self.clock = clock;
                }
                CMD => self.command(regs, v),
                DATA => {
                    let (at, left) = self.writing.expect("data without a write");
                    let n = left.min(4);
                    self.io[at..at + n].copy_from_slice(&v.to_le_bytes()[..n]);
                    self.writing = Some((at + n, left - n)).filter(|w| w.1 != 0);
                    if self.writing.is_none() {
                        self.busy = 5;
                        if self.has_rom && self.f0[0xf8] != 0x41 {
                            let burst = self.io[..at + n].to_vec();
                            self.bursts.push(burst);
                            let body = u32::from_le_bytes(self.bursts[0][4..8].try_into().unwrap()) as usize;
                            self.f0[0xf8] = if self.bursts.len() == body.div_ceil(4096) { 0x41 } else { 0x48 };
                        }
                        let old = regs.get(SDIO + RINTSTS);
                        regs.set(SDIO + RINTSTS, old | INT_DTO);
                    }
                }
                _ => return false,
            }
            true
        }
    }

    /// The radio, powered or not, with Bluetooth's enable high as the stock system leaves it.
    fn radio(card: Radio, powered: bool) -> MockMmio<Radio> {
        let io = soc(card);
        io.set(GPIO2 + 4, 0b10 | u32::from(powered));
        io.set(GPIO2 + 0xc, 0b10 | u32::from(powered));
        io
    }

    fn gate0(card: &Radio) -> Gate0Expectation {
        let cmd11 = if card.s18a { Cmd11Outcome::Succeeded } else { Cmd11Outcome::NotIssued };
        Gate0Expectation::from_capture(R4::from_raw(card.ready_r4()), cmd11).unwrap()
    }

    /// The probe of a first start.
    fn probe_radio<M: MmioSpace + Copy>(io: M, is_1v8: sdio::Vccio4Is1v8<M>, hci_is_stopped: sdio::HciIsStopped<M>, gate0: Option<Gate0Expectation>, firmware: Option<sdio::Firmware<'_, M>>) -> sdio::Summary {
        sdio::probe_summary(io, is_1v8, hci_is_stopped, gate0, sdio::POWER_OFF_MS, firmware)
    }

    /// Nothing ever took `WIFI_REG_ON` low or touched another pin of its bank.
    fn assert_radio_powered(io: &MockMmio<Radio>) {
        for (addr, value) in io.writes().into_iter().filter(|w| (GPIO2..GPIO2 + 0x1_0000).contains(&w.0)) {
            assert!([GPIO2 + 4, GPIO2 + 0xc].contains(&addr) && value == 0x0001_0001, "{addr:#x} = {value:#x}");
        }
        assert_eq!((io.get(GPIO2 + 4), io.get(GPIO2 + 0xc)), (3, 3));
    }

    /// `WIFI_REG_ON` was driven to these levels. Of its bank's other pins only the SDIO pads were made inputs, so
    /// `BT_REG_ON` kept its level.
    #[track_caller]
    fn assert_radio_levels(io: &MockMmio<Radio>, levels: &[bool]) {
        assert_eq!(io.writes_to(GPIO2 + 4), levels.iter().map(|&on| 0x0001_0000 | u32::from(on)).collect::<Vec<_>>());
        assert!(io.writes_to(GPIO2 + 0xc).iter().all(|&v| v == 0x0001_0001));
        assert!(io.writes_to(GPIO2 + 8).iter().all(|&v| v & !0x01f8_0000 == 0 && v != 0), "inputs alone");
        assert!(io.writes().iter().all(|w| !(GPIO2..GPIO2 + 0x1_0000).contains(&w.0) || [GPIO2 + 4, GPIO2 + 8, GPIO2 + 0xc].contains(&w.0)));
        let on = *levels.last().unwrap();
        assert_eq!((io.get(GPIO2 + 4), io.get(GPIO2 + 0xc)), (0b10 | u32::from(on), 3));
        // The pads and the controller's power follow the line.
        let (pads, power) = if on { ([0x5540, 1, 0x1000, 0x1111, 1], 1) } else { ([0xaa80, 2, 0, 0, 0], 0) };
        assert_eq!(([0x90, 0x94, 0x20, 0x24, 0x28].map(|r| io.get(G + r)), io.get(SDIO + dwmmc::PWREN)), (pads, power));
    }

    /// The power went once, with no moment of it before, and came back.
    #[track_caller]
    fn assert_radio_cycled(io: &MockMmio<Radio>) { assert_radio_levels(io, &[false, true]); }

    /// It went again at the end.
    #[track_caller]
    fn assert_radio_given_up(io: &MockMmio<Radio>) { assert_radio_levels(io, &[false, true, false]); }

    const YES: fn(&&MockMmio<Radio>) -> bool = |_| true;
    /// Asks the live state.
    const HCI_STOPPED: fn(&&MockMmio<Radio>) -> bool = |io| !io.dev.borrow().hci_active;

    #[test]
    fn unconfirmed_pads_are_never_driven() {
        let io = radio(Radio::new(false), false);
        let expected = Some(gate0(&io.dev.borrow()));
        // The reset values, 1.8 V for every domain but VCCIO4, two levels at once, none, and the
        // robot's own selection with the pads in test mode.
        for value in [[0, 0xff], [0xee, 0x11], [0x54, 0xbb], [0x854, 0xab], [0x44, 0xab], [0x54, 0x8ab], [0xffff; 2]] {
            (io.set(pinmux::PMU_GRF + 0x140, value[0]), io.set(pinmux::PMU_GRF + 0x144, value[1]));
            assert_eq!(sdio::io_voltage_registers(&io), value);
            for gate0 in [None, expected] {
                let summary = probe_radio(&io, sdio::vccio4_is_1v8, YES, gate0, None);
                assert_eq!(summary.0, Err(Fault::PadVoltage));
                assert_eq!(summary.to_string(), "not started: VCCIO4 is not confirmed at 1.8 V");
            }
        }
        assert_eq!(Rk3566SdioHost::open(&io, sdio::vccio4_is_1v8, YES).err(), Some(HostError::Controller));
        assert_eq!(io.writes(), []);
    }

    #[test]
    fn the_robots_registers_enumerate_all_seven_functions() {
        let _turn = sdmmc1();
        let io = robot(Radio::stock(true));
        (io.set(CRU + 0x588, 0x12), io.set(CRU + 0x58c, 0x34), io.set(SDIO + dwmmc::VERID, 0x5342_270a));
        io.dev.borrow_mut().f0[5] = 0x04;
        io.dev.borrow_mut().f0[0x12..0x17].copy_from_slice(&[1, 0, 3, 0, 2]);
        let summary = probe_radio(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, None);
        assert_eq!(summary.to_string(), "R4=0xf1ff8000 functions=7 S18A=1 rca=0x0001 id=0297:5a5a cccr=43/03 caps=02 speed=00 bus=82 \
            f1=0297:5348/00/512 f2=0298:5349/07/512 f3=0299:534a/02/512 f4=029a:534b/03/512 f5=029b:534c/04/512 f6=029c:534d/04/512 f7=029d:534e/06/512 \
            fn0_blk=512 cmd11_rintsts(before=01000000 switched=01000000 cleared=00000000), 4 bits, clock<=12000000 Hz, not tuned, phases [12, 34], is the WQ9201S, \
            f1-f3 ready: blk_sizes=[512, 512, 512] ioex=0e iorx=0e cccr12=01 cccr14=03 cccr16=02 \
            host(verid=5342270a hcon=00000000 ctrl=00000000 cardthrctl=00000000 fifoth=207f0080 ctype=1 clkdiv=30 tmout=ffffff40 blksiz=0 bytcnt=0) \
            cccr05=04 rintsts=01000000 cmd53_0x09000_400khz=ok(256B, first8=[00, 01, 02, 03, 04, 05, 06, 07]) status=00000400 \
            cmd53_0x09000_12mhz=ok(256B, first8=[00, 01, 02, 03, 04, 05, 06, 07]) same_as_400khz=true (0 of 256 bytes differ) f1-f3_disabled=true");
        let commands = std::mem::take(&mut io.dev.borrow_mut().commands);
        assert_eq!(commands[..7], [(52, 0x8000_0c08), (0, 0), (5, 0), (5, 0x01ff_8000), (11, 0), (3, 0), (7, 0x0001_0000)], "an I/O reset first");
        let (last, teardown) = commands[7..].split_at(commands.len() - 7 - 9);
        let extended: Vec<_> = last.iter().filter(|c| c.0 != 52).copied().collect();
        assert_eq!(extended, [(53, 0x0120_0100); 2], "the stock system's read twice and no CMD19");
        assert!(teardown.iter().all(|c| c.0 == 52));
        let written: Vec<_> = commands[7..].iter().filter(|c| c.1 >> 31 != 0).map(|c| c.1).collect();
        assert_eq!(written, [0x8000_0e82, 0x8002_2000, 0x8002_2202, 0x8000_0402, 0x8004_2000, 0x8004_2202, 0x8000_0406, 0x8006_2000, 0x8006_2202, 0x8000_040e,
            0x8000_0406, 0x8000_0402, 0x8000_0400], "the bus width, then 512 bytes and on for each function, and off in reverse");
        let fast = std::mem::take(&mut io.dev.borrow_mut().fast);
        assert_eq!(fast.iter().filter(|c| c.1 >> 31 != 0).map(|c| c.1).collect::<Vec<_>>(), written[1..10], "set up at 12 MHz");
        // Each CMD53 comes after a CMD52 that looks at the card-detect bit.
        let (before, stock_read) = fast.split_at(fast.len() - 2);
        assert_eq!(stock_read, &last[last.len() - 2..], "the stock system's read at 12 MHz");
        let (fast_part, slow_read) = last[..last.len() - 2].split_at(last.len() - 5);
        assert!(fast_part.ends_with(before), "the first read and the teardown at 400 kHz");
        assert_eq!(slow_read, [(52, 0x0a00), (52, 0x0e00), (53, 0x0120_0100)], "the pending interrupts right ahead of the first read");
        assert_eq!(io.writes_to(SDIO + dwmmc::CLKDIV), [30, 1, 30, 1, 30]);
        assert!(io.writes_to(SDIO + dwmmc::sdio::CARDTHRCTL).is_empty(), "only read");
        assert_eq!(io.writes_to(CRU + 0x178), [0x7000_0000], "the crystal throughout");
        assert_eq!(io.dev.borrow().f0[2..4], [0, 0]);
        assert_eq!((io.get(SDIO + dwmmc::CTYPE), io.dev.borrow().clock), (1, 0), "4 bits, and the card clock stops");
        assert!(io.writes_to(SDIO + dwmmc::UHS_REG).iter().all(|&v| v == 1), "1.8 V throughout");
        assert!(io.writes_to(CRU + 0x588).is_empty() && io.writes_to(CRU + 0x58c).is_empty());
        assert!(io.writes().iter().all(|w| w.0 & !0xfff != pinmux::PMU_GRF));
        assert!(io.now_us() < 1_000_000, "far inside the budget: {}", io.now_us());
        assert_radio_cycled(&io);
    }

    /// What Trial 15 met: the radio answers CMD5, but without any voltage it runs at.
    #[test]
    fn a_warm_radio_enumerates_once_its_power_was_off() {
        let _turn = sdmmc1();
        let io = robot(Radio { warm: true, ..Radio::stock(true) });
        let mut host = Rk3566SdioHost::open(&io, YES, HCI_STOPPED).unwrap();
        host.radio_on().unwrap();
        let mut wifi = Wq9201s::new(host);
        assert_eq!(wifi.enumerate(PowerStart::AlreadyOn, sdio::GATE0.unwrap()).err(), Some(SdioError::NoVoltageWindow), "the I/O reset alone does not help");
        drop(wifi);
        assert!(io.dev.borrow().warm);
        io.clear_writes();
        let pins = RadioPins { wifi_reg_on: true, bt_reg_on: true, host_wake_bt: false, bt_wake_host: false };
        assert_eq!(RadioPins::read(&io), Some(pins));
        io.set(GPIO2 + gpio::LEVEL, 1 << 9);
        assert_eq!(RadioPins::read(&io), Some(RadioPins { host_wake_bt: true, ..pins }));
        let then = io.now_us();
        let summary = probe_radio(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, None);
        assert!(summary.to_string().ends_with("first8=[00, 01, 02, 03, 04, 05, 06, 07]) same_as_400khz=true (0 of 256 bytes differ) f1-f3_disabled=true"), "{summary}");
        assert!((u64::from(sdio::POWER_OFF_MS) * 1000..1_000_000).contains(&(io.now_us() - then)));
        assert_radio_cycled(&io);
        io.set(CRU + 0x37c, 1 << 4);
        assert_eq!(RadioPins::read(&io), None, "GPIO2 has no clock");
        io.clear_writes();
        assert_eq!(probe_radio(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, None).0, Err(Fault::Card(SdioError::BluetoothActive)), "unknown is not quiet");
        assert_eq!(io.writes(), []);
    }

    #[test]
    fn failed_functions_are_disabled_and_the_clock_stops() {
        let _turn = sdmmc1();
        let card = |change: fn(&mut Radio)| {
            let mut card = Radio::stock(true);
            change(&mut card);
            robot(card)
        };
        type Change = fn(&mut Radio);
        const READY: &str = "f1-f3 ready: blk_sizes=[512, 512, 512] ioex=0e iorx=0e cccr12=00 cccr14=00 cccr16=00 \
            host(verid=00000000 hcon=00000000 ctrl=00000000 cardthrctl=00000000 fifoth=207f0080 ctype=1 clkdiv=30 tmout=ffffff40 blksiz=0 bytcnt=0) cccr05=00 rintsts=00000000";
        const OK: &str = "ok(256B, first8=[00, 01, 02, 03, 04, 05, 06, 07])";
        const SKIPPED: &str = "status=00000000 cmd53_0x09000_12mhz=skipped(the 400 kHz read failed)";
        let fault = |error: &str, stage: &str, resp0: &str, rintsts: &str| format!("failed(Command {{ index: 53, error: {error} }} stage={stage} resp0={resp0} \
            rintsts={rintsts} status=00000000 tcbcnt=0 tbbcnt=0 ctrl=00000000 cardthrctl=00000000 fifoth=207f0080 verid=00000000)");
        let failed = |why: &str| format!("f1-f3 failed: {why}, CIS timeouts [Some(100), Some(100), Some(100)] ms, f1-f3_disabled=true");
        let crc = |last: &str| failed(&format!("Command {{ index: 52, error: Crc }}, last CMD52 {last}"));
        let cases: [(Change, String); 14] = [
            (|r| r.never_ready = 1 << 1, failed("FunctionNotReady(1), last CMD52 0x80000400")),
            (|r| r.never_ready = 1 << 2, failed("FunctionNotReady(2), last CMD52 0x80000402")),
            (|r| r.never_ready = 1 << 3, failed("FunctionNotReady(3), last CMD52 0x80000406")),
            // 655 s: the probe runs out of time first, and what is kept of it is enough to clean up.
            (|r| { r.never_ready = 1 << 3; r.f0[0x131e..0x1320].fill(0xff); },
                "f1-f3 failed: Command { index: 52, error: Timeout }, last CMD52 0x00000600, CIS timeouts [Some(100), Some(100), Some(655350)] ms, f1-f3_disabled=true".into()),
            // 12 MHz fails at once; once function 1 is on, with no good answer to that; before function 2;
            // and as the first block size is read back.
            (|r| r.fast_answers = 0, crc("0x80022000")),
            (|r| r.fast_answers = 6, crc("0x00000400")),
            (|r| r.fast_answers = 8, crc("0x80042000")),
            (|r| r.fast_answers = 24, crc("0x00020000")),
            // The first read fails, damaged or without any data: no second one, and the card is cleaned up.
            (|r| r.bad_crc = 1, format!("{READY} cmd53_0x09000_400khz={} {SKIPPED} f1-f3_disabled=true", fault("Crc", "other", "00000000", "00000080"))),
            (|r| r.mute = 1, format!("{READY} cmd53_0x09000_400khz={} {SKIPPED} f1-f3_disabled=true", fault("Timeout", "data_stall", "00000000", "00000000"))),
            // The card holds the bus for 1.2 s after it: no change of the clock, so no second one either.
            (|r| r.busy_after_read = 600_000, format!("{READY} cmd53_0x09000_400khz={OK} status=00000600 cmd53_0x09000_12mhz=skipped(no 12 MHz clock: Timeout, step=stop cmd=00000000 clkena=1 clkdiv=30 rintsts=00000000 status=00000200) f1-f3_disabled=true")),
            // Only the second one fails. `resp0` is from the CMD52 before it.
            (|r| r.fast_answers = 62, format!("{READY} cmd53_0x09000_400khz={OK} status=00000400 cmd53_0x09000_12mhz={} f1-f3_disabled=true", fault("Crc", "response_crc", "00000082", "00000000"))),
            (|r| r.enable_stuck = true, format!("{READY} cmd53_0x09000_400khz={OK} status=00000400 cmd53_0x09000_12mhz={OK} same_as_400khz=true (0 of 256 bytes differ) f1-f3_disabled=false (Readback {{ address: 2, wrote: 6, read: 14 }})")),
            // The bus hangs: the clock goes back to 400 kHz over a stop, and the card takes no command all the same.
            (|r| (r.fast_answers, r.jams) = (8, true), crc("0x80042000").replace("=true", "=false (Command { index: 52, error: Timeout })")),
        ];
        for (change, text) in cases {
            let io = card(change);
            let summary = probe_radio(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, None);
            assert!(matches!(summary.0, Ok(Found::Card(_, _, Some(_)))), "the identity is not lost: {summary}");
            let line = summary.to_string();
            assert!(line.contains(" cmd11_rintsts(before=00000000 switched=01000000 cleared=00000000), "), "what CMD11 latched does not last: {line}");
            let hz = if text.contains("skipped") { 400_000 } else { 12_000_000 };
            assert_eq!(line.split_once(&format!("clock<={hz} Hz, not tuned, phases [0, 0], is the WQ9201S, ")).map(|s| s.1), Some(text.as_str()));
            let card = io.dev.borrow();
            assert_eq!((card.f0[2] == 0, card.clock), (!(card.enable_stuck || card.jams), 0), "{text}");
            if !card.jams {
                let reads = card.commands.iter().filter(|c| c.0 == 53).count();
                let dividers: &[u32] = match reads { 0 => &[30, 1, 30], 1 => &[30, 1, 30, 30], _ => &[30, 1, 30, 1, 30] };
                assert_eq!((reads, io.writes_to(SDIO + dwmmc::CLKDIV).as_slice()), (text.matches("ok(256B").count() + text.matches("index: 53").count(), dividers), "{text}");
                let slow = &card.commands[card.commands.len() - 9..];
                assert!(!card.fast.ends_with(slow) && slow.iter().all(|c| c.0 == 52 && c.1 >> 9 & 0x1_ffff == 2), "every function is disabled at 400 kHz: {text}");
            }
            assert!(io.now_us() < u64::from(sdio::POWER_OFF_MS) * 1000 + sdio::PROBE_BUDGET_US, "{text}");
            drop(card);
            assert_radio_cycled(&io);
        }
        // The right chip on one data line.
        let io = card(|r| r.f0[8] = 0x42);
        let summary = probe_radio(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, None);
        assert!(summary.to_string().ends_with("1 bits, clock<=400000 Hz, not tuned, phases [0, 0], is the WQ9201S, f1-f3 not tried: not on 4 bits"), "{summary}");
        assert_eq!((io.dev.borrow().fast.len(), io.dev.borrow().clock, io.writes_to(SDIO + dwmmc::CLKDIV)), (0, 0, vec![30]));
        assert!(io.dev.borrow().commands.iter().all(|c| c.0 != 53 && c.1 & !0xff != 0x8000_0400), "no function and no CMD53");
        assert_radio_cycled(&io);
        // Another card with seven functions: the last one differs in its class.
        let io = card(|r| r.f0[0x700] = 0x07);
        let summary = probe_radio(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, None);
        assert!(matches!(summary.0, Ok(Found::Card(_, _, None))));
        assert!(summary.to_string().ends_with("clock<=400000 Hz, not tuned, phases [0, 0], not the WQ9201S: WrongIdentity(7)"), "{summary}");
        let writes: Vec<_> = io.dev.borrow().commands.iter().filter(|c| c.0 == 52 && c.1 >> 31 != 0).map(|c| c.1).collect();
        assert_eq!(writes, [0x8000_0c08, 0x8000_0e82], "the reset and the bus width, no function");
        assert_eq!((io.dev.borrow().fast.len(), io.dev.borrow().clock), (0, 0));
        assert_eq!(io.writes_to(SDIO + dwmmc::CLKDIV), [30]);
        assert_radio_cycled(&io);
    }

    /// An executable image around bytes of no real firmware.
    fn wifi_image(img_type: u32, body_len: usize) -> Vec<u8> {
        let body: Vec<u8> = (0..body_len).map(|n| (n * 31 >> 3) as u8 ^ img_type as u8).collect();
        let crc = makepad_os_core::crc32::crc32_ieee(&body);
        let mut file: Vec<u8> = [0xa4e4_9a17, img_type, 0x1000_0000, 0x1000_0080, 0, body_len as u32, crc].iter().flat_map(|word| word.to_le_bytes()).collect();
        file.resize(64, 0);
        [file, body].concat()
    }

    /// Runs the probe with images of no real firmware: two bursts for the boot ROM. Returns the lines of the
    /// log too, and the image of the boot ROM.
    fn probe_gate_2(io: &MockMmio<Radio>, skip_dtop_shutdown: bool) -> (sdio::Summary, Vec<String>, Vec<u8>) {
        let (dtop, bt, wifi) = (wifi_image(0x1101, 4096 + 0x34), wifi_image(0x1103, 260), wifi_image(0x1102, 332));
        let images = FirmwareSet { dtop: &dtop, oem: &[7; 256], bt: &bt, phy: &[9; 12_288], wifi: &wifi };
        let mut lines = vec![];
        let firmware = sdio::Firmware { images: &images, scratch: &mut WqScratch::new(), end_us: io.now_us() + 30_000_000, station: None, entries: &mut [ScanEntry::default(); sdio::SCAN_ENTRIES], log: &mut |line| {
            assert_eq!(line.to_string().starts_with("off: "), io.get(GPIO2 + 4) & 1 == 0 || io.dev.borrow().wakes_bluetooth && lines.len() == 1, "what the chip did is told while it has power");
            lines.push(line.to_string());
        }, skip_dtop_shutdown };
        let summary = probe_radio(io, sdio::vccio4_is_1v8, YES, sdio::GATE0, Some(firmware));
        (summary, lines, dtop)
    }

    #[test]
    fn gate_2_loads_the_boot_rom_in_blocks_and_ends_without_power() {
        let _turn = sdmmc1();
        let io = robot(Radio { has_rom: true, ..Radio::stock(true) });
        let (summary, lines, dtop) = probe_gate_2(&io, false);
        assert!(matches!(summary.0, Ok(Found::Card(_, _, Some(_)))) && summary.to_string().ends_with(" f1-f3_disabled=true"), "{summary}");
        let card = io.dev.borrow();
        assert_eq!(card.bursts.iter().map(Vec::len).collect::<Vec<_>>(), [17 * 256; 2]);
        for (burst, chunk) in card.bursts.iter().zip(dtop[64..].chunks(4096)) {
            let words = [4, 8, 12].map(|at| u32::from_le_bytes(burst[at..at + 4].try_into().unwrap()));
            assert_eq!((&burst[..4], words), (&b"WQFW"[..], [4096 + 0x34, 0x1000_0000, chunk.len() as u32]));
            assert!(burst[16..].starts_with(chunk) && burst[16 + chunk.len()..].iter().all(|&b| b == 0));
        }
        // The chip's firmware never answers: the first command, then the one that shuts it down.
        let extended: Vec<u32> = card.commands.iter().filter(|c| c.0 == 53 && c.1 != 0x0120_0100).map(|c| c.1).collect();
        assert_eq!(extended, [0x9800_0011, 0x9800_0011, 0x9000_0100 | 32 << 9, 0x9000_0100 | 24 << 9]);
        assert!(card.fast.iter().filter(|c| extended.contains(&c.1)).count() == 4, "all at 12 MHz");
        assert_eq!((card.f0[2], card.f0[4], card.clock), (0, 0, 0), "off before the power goes");
        assert_eq!((io.get(GPIO2 + 4), io.get(GPIO2 + 0xc)), (0b10, 3), "BT_REG_ON keeps its level");
        assert!(io.now_us() < 4_000_000, "{}", io.now_us());
        let [line, off] = &lines[..] else { panic!("no Gate 3 without firmware: {lines:?}") };
        assert!(line.starts_with("gate2: err=BootError { step: Hello, fault: NoAnswer(Loader), odd_stamp: None } ms=1"), "{line}");
        assert!(line.contains(" last=CMD52 0x00000a00 cccr=[43, 03, 06, 06, 07, 00, ") && line.contains("] 0xe9=03 0xea=00 0xec=11 0xf5=01 0xf8=41 StatusBlock { "), "{line}");
        assert!(off.starts_with("off: remove_if=skipped shut_down=BootError { step: ShutDown, fault: NoAnswer(Loader), odd_stamp: None } radio_off=ok ms=1"), "{off}");
    }

    #[test]
    fn a_boot_that_stays_leaves_dtop_alone_and_takes_the_power() {
        let _turn = sdmmc1();
        let io = robot(Radio { has_rom: true, ..Radio::stock(true) });
        let (_, lines, _) = probe_gate_2(&io, true);
        assert!(lines[1].starts_with("off: remove_if=skipped shut_down=ok dtop=skipped radio_off=ok ms="), "{lines:?}");
        let card = io.dev.borrow();
        let sent = card.commands.iter().filter(|c| c.0 == 53 && c.1 != 0x0120_0100).count();
        assert_eq!((sent, card.f0[4], card.clock), (3, 0, 0), "no shutdown after the first command");
        assert!(card.commands.ends_with(&[(52, 0x0400), (52, 0x8000_0400), (52, 0x0400)]), "the last function goes off: {:x?}", &card.commands[card.commands.len() - 4..]);
        drop(card);
        assert_radio_given_up(&io);
    }

    #[test]
    fn gate_2_waits_for_a_good_probe_and_shows_a_failed_transfer() {
        let _turn = sdmmc1();
        // The first read fails, so no clock is raised again and the power stays on.
        let io = robot(Radio { has_rom: true, bad_crc: 1, ..Radio::stock(true) });
        assert_eq!(probe_gate_2(&io, false).1, ["gate2: skipped: the probe ahead of it did not pass"]);
        assert!(io.dev.borrow().bursts.is_empty());
        assert_radio_cycled(&io);
        // Without the chip's registers the first check fails, and the boot ROM gets nothing.
        let io = robot(Radio::stock(true));
        let lines = probe_gate_2(&io, false).1;
        assert!(lines[0].starts_with("gate2: err=BootError { step: EnableFunctions, fault: Register { address: 233, expected: 1, read: 0 }, odd_stamp: None } ms=") && lines[1].starts_with("off: remove_if=skipped shut_down=ok radio_off=ok ms="), "{lines:?}");
        // The CMD53 that function 1 is served with is damaged: the controller's view is told, and no CMD53 follows.
        let io = robot(Radio { has_rom: true, bad_crc_at: Some(2), ..Radio::stock(true) });
        let lines = probe_gate_2(&io, false).1;
        assert!(lines[0].contains("fault: Sdio(Command { index: 53, error: Crc })") && lines[0].contains(" last=CMD53 0x01200100 host(stage=other ") && !lines[0].contains("StatusBlock") && lines[1].contains(" shut_down=ok radio_off=ok "), "{lines:?}");
        assert_eq!(io.dev.borrow().commands.iter().filter(|c| c.0 == 53).count(), 3);
        // Bluetooth asks for the SoC by then: the power stays.
        let io = robot(Radio { has_rom: true, wakes_bluetooth: true, ..Radio::stock(true) });
        let lines = probe_gate_2(&io, false).1;
        assert!(lines[1].contains(" radio_off=BluetoothActive "), "{lines:?}");
        assert_eq!((io.get(GPIO2 + 4), io.dev.borrow().clock), (3, 0));
    }

    #[test]
    fn the_lines_of_good_gates_have_no_address() {
        let chip_info = ChipInfo { rf_id: 0x4366, rf_rev: 0x0102, wlan_mac: [0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6], bt_mac: [0; 6] };
        let mut version_cfm_bytes = [0; 64];
        version_cfm_bytes[..3].copy_from_slice(&[1, 2, 0x0f]);
        let report = WifiBootReport { chip_info, fn2_credits: Credits { window: 0x77, ..Credits::default() }, version_cfm_bytes, version_cfm_len: 3, odd_stamp: None };
        let gate2 = sdio::Gate2 { result: Ok(report), ms: 712 };
        assert_eq!(gate2.to_string(), "ok rf_id=0x4366 rf_rev=0x0102 wlan_mac_nz=true bt_mac_nz=false fn2_credits=119 lmac=Length ver_len=3 ver=[01, 02, 0f] odd_stamp=None ms=712");
        assert!(!format!("{gate2:02x?}").contains("b2"));
        let mut whole = WifiBootReport { version_cfm_len: 36, ..report };
        whole.version_cfm_bytes[..4].copy_from_slice(&[0, 2, 8, 6]);
        whole.version_cfm_bytes[0x1a..0x1d].copy_from_slice(&[4, b'C', 0xff]);
        assert!(sdio::Gate2 { result: Ok(whole), ms: 712 }.to_string().contains(r" lmac=v6.8.2.0 max_vif=4 country=C\xff ver_len=36 "));

        let sta = StaInitReport { vif_idx: 0, tx_credits: 119, fn2_credits: Credits::default(), version_ext: [0xb2; 23], info: [0xb2; 6] };
        let survey = ChannelSurvey { freq: 2412, noise_dbm: -94, chan_time_us: 110_000, chan_time_busy_us: 31 };
        let found = ScanSummary { stored: 3, total_seen: 7, dropped: 0, malformed: 1, overheard: 2, reported: 7, survey_count: 1, survey: Some(survey) };
        let good = sdio::Gate3 { sta: Ok(sta), sta_ms: 571, scan: Some(Ok(found)), best_rssi: Some(-41), ms: 690, evidence: None };
        assert_eq!(good.to_string(), "sta=ok vif=0 credits=119 sta_ms=571 scan=ok aps=3 total_seen=7 dropped=0 malformed=1 overheard=2 best_rssi=Some(-41) \
            survey=Some(ChannelSurvey { freq: 2412, noise_dbm: -94, chan_time_us: 110000, chan_time_busy_us: 31 }) ms=690");
        let refused = |step| Gate3Error { step, fault: Gate3Fault::Refused(9) };
        let evidence = Some(sdio::Evidence { last: None, data: None, trace: None });
        let failed = sdio::Gate3 { scan: Some(Err(refused(Gate3Step::Scan))), best_rssi: None, evidence, ..good };
        assert_eq!(failed.to_string(), "sta=ok vif=0 credits=119 sta_ms=571 scan=Gate3Error { step: Scan, fault: Refused(9) } ms=690");
        let failed = sdio::Gate3 { sta: Err(refused(Gate3Step::AddInterface)), scan: None, ..failed };
        assert_eq!(failed.to_string(), "sta=Gate3Error { step: AddInterface, fault: Refused(9) } sta_ms=571 scan=skipped ms=690");
    }

    #[test]
    fn the_robots_busy_card_without_a_clock_reaches_12_mhz() {
        let _turn = sdmmc1();
        // The last byte of the block changes from read to read.
        let io = robot(Radio { busy_when_stopped: true, counts_reads: true, ..Radio::stock(true) });
        let summary = probe_radio(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, None);
        let line = summary.to_string();
        assert!(line.ends_with("cmd53_0x09000_12mhz=ok(256B, first8=[00, 01, 02, 03, 04, 05, 06, 07]) same_as_400khz=false (1 of 256 bytes differ) f1-f3_disabled=true"), "{line}");
        assert_eq!((io.dev.borrow().f0[2], io.dev.borrow().clock), (0, 0));
        assert_eq!(io.writes_to(SDIO + dwmmc::CLKDIV), [30, 1, 30, 1, 30]);
        assert_radio_cycled(&io);
    }

    #[test]
    fn a_refused_clock_change_shows_the_controller_and_cleans_up() {
        let _turn = sdmmc1();
        // The divider's update, then the one that starts the clock. Without a clock the card holds data line 0 low.
        for (clock_enable, step) in [(0, "divider"), (1, "start")] {
            let fault = format!("step={step} cmd=20200000 clkena={clock_enable} clkdiv=1 rintsts=00001000 status=00000200");
            for (times, reads) in [(1, 2), (2, 1)] {
                let io = robot(Radio { refuses_12mhz: Some((clock_enable, times)), busy_when_stopped: true, ..Radio::stock(true) });
                let line = probe_radio(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, None).to_string();
                let end = if times == 1 {
                    format!("cmd53_0x09000_12mhz=ok(256B, first8=[00, 01, 02, 03, 04, 05, 06, 07]) same_as_400khz=true (0 of 256 bytes differ) clock_recovered({fault}) f1-f3_disabled=true")
                } else { format!("status=00000400 cmd53_0x09000_12mhz=skipped(no 12 MHz clock: Controller, {fault}) f1-f3_disabled=true") };
                assert!(line.ends_with(&end), "{clock_enable} {times}: {line}");
                let card = io.dev.borrow();
                assert_eq!((card.f0[2], card.clock, card.commands.iter().filter(|c| c.0 == 53).count()), (0, 0, reads));
                assert!(card.commands[card.commands.len() - 9..].iter().all(|c| c.0 == 52 && c.1 >> 9 & 0x1_ffff == 2));
                drop(card);
                assert_radio_cycled(&io);
            }
        }
    }

    #[test]
    fn a_clock_that_the_controller_does_not_stop_loses_its_gate() {
        let _turn = sdmmc1();
        for gate_stuck in [false, true] {
            let io = robot(Radio { never_stops: true, gate_stuck, ..Radio::stock(true) });
            let summary = probe_radio(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, None);
            let line = summary.to_string();
            assert!(matches!(summary.0, Ok(Found::Card(_, _, Some(_)))), "what was found is not lost: {line}");
            assert!(line.contains(" f1-f3_disabled=false (") && line.ends_with(&format!(" clock_stopped=false (Controller) sdmmc1_gated={}", !gate_stuck)), "{line}");
            assert_eq!((io.dev.borrow().clock, io.get(CRU + 0x33c) & 0xf), if gate_stuck { (1, 0) } else { (0, 0xc) }, "its own two gates alone");
            assert_eq!(io.writes().last(), Some(&(CRU + 0x33c, 0x000c_000c)), "nothing is touched behind them");
        }
    }

    #[test]
    fn a_wait_past_the_probes_time_leaves_time_to_disable_the_functions() {
        let _turn = sdmmc1();
        // Function 3 needs 4 s, then the card holds the bus for over half a second after the first read.
        let io = robot(Radio { ready_after: 400, busy_after_read: 400_000, ..Radio::stock(true) });
        io.dev.borrow_mut().f0[0x131e..0x1320].fill(0xff);
        let line = probe_radio(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, None).to_string();
        assert!(io.now_us() > sdio::PROBE_BUDGET_US, "{}", io.now_us());
        assert!(line.contains("cmd53_0x09000_400khz=ok(") && line.ends_with("f1-f3_disabled=true"), "{line}");
        assert_eq!((io.dev.borrow().f0[2], io.dev.borrow().clock), (0, 0));
        assert_radio_cycled(&io);
    }

    #[test]
    fn a_probe_that_differs_from_gate_0_stops_and_names_its_last_command() {
        let _turn = sdmmc1();
        type Change = fn(&mut Radio);
        let cases: [(Change, &str, &[u32]); 4] = [
            // Already at 1.8 V: no switch is tried.
            (|r| r.s18a = false, "failed: Card(SignallingMismatch { expected: R4(0xf1ff8000), got: R4(0xf0ff8000) }), last CMD5 0x01ff8000", &[0, 5, 5]),
            (|r| r.silent = Some(11), "failed: Card(Command { index: 11, error: Timeout }), last CMD11 0x00000000", &[0, 5, 5, 11]),
            (|r| r.stuck_switch = true, "failed: Card(Host(VoltageSwitch)), last CMD11 0x00000000", &[0, 5, 5, 11]),
            // The last byte of the pointer to the CIS of function 3 was read, and nothing after it.
            (|r| r.f0[0x30b] = 2, "failed: Card(Cis(Pointer(135936))), last CMD52 0x00061600", &[0, 5, 5, 11, 3, 7]),
        ];
        for (change, text, sent) in cases {
            let io = robot(Radio::stock(true));
            change(&mut io.dev.borrow_mut());
            let summary = probe_radio(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, None);
            assert_eq!(summary.to_string(), text);
            let indexes: Vec<_> = io.dev.borrow().commands.iter().map(|c| c.0).filter(|&i| i != 52).collect();
            assert_eq!(indexes, sent, "{text}");
            assert_eq!(io.dev.borrow().clock, 0, "{text}");
            assert!(io.writes().iter().all(|w| w.0 & !0xfff != pinmux::PMU_GRF));
            assert_radio_given_up(&io);
            assert!(Rk3566SdioHost::open(&io, YES, HCI_STOPPED).is_ok(), "the controller starts again");
        }
    }

    /// The robot as its boot log shows it: GPIO2's version and the voltage selection.
    fn robot(card: Radio) -> MockMmio<Radio> {
        let io = radio(card, true);
        io.set(GPIO2 + gpio::VERSION, 0x0100_0c2b);
        (io.set(pinmux::PMU_GRF + 0x140, 0x54), io.set(pinmux::PMU_GRF + 0x144, 0xab));
        io
    }

    /// The robot's GPIO2 with the radio off and its pad not a GPIO yet.
    fn cold_radio(card: Radio) -> MockMmio<Radio> {
        let io = radio(card, false);
        io.set(GPIO2 + gpio::VERSION, 0x0100_0c2b);
        io.set(G + 0x30, 1);
        assert_eq!(Bank::open(&io, 2).unwrap().read(sdio::WIFI_REG_ON), Ok(false));
        io
    }

    #[test]
    fn a_cold_radio_is_powered_before_the_first_command() {
        let _turn = sdmmc1();
        let io = cold_radio(Radio::stock(true));
        let summary = probe_radio(&io, YES, HCI_STOPPED, sdio::GATE0, None);
        assert!(matches!(summary.0, Ok(Found::Card(..))), "{summary}");
        assert_eq!(io.read32(GPIO2 + gpio::LEVEL), 3 << 16, "both enables are high at the pins");
        assert_radio_cycled(&io);
    }

    #[test]
    fn a_power_line_that_does_not_follow_ends_the_probe_before_any_command() {
        let _turn = sdmmc1();
        // Low with and without a power cycle, and high where the cycle takes it low.
        for (stuck_low, gate0, levels) in [(true, sdio::GATE0, &[false, true, false][..]), (true, None, &[true]), (false, sdio::GATE0, &[false, false])] {
            let io = cold_radio(Radio { power_stuck_low: stuck_low, ..Radio::stock(true) });
            io.dev.borrow_mut().power_stuck_high = !stuck_low;
            let summary = probe_radio(&io, YES, HCI_STOPPED, gate0, None);
            assert_eq!(summary.0, Err(Fault::Power(HostError::Controller)));
            assert_eq!(summary.to_string(), "failed: Power(Controller)");
            assert_eq!((io.dev.borrow().commands.as_slice(), io.dev.borrow().clock), (&[][..], 0));
            assert!(io.writes_to(SDIO + dwmmc::CLKENA).iter().all(|&v| v == 0), "the card clock never ran");
            assert!(io.now_us() < 10_000 + if levels.len() == 3 { u64::from(sdio::POWER_OFF_MS) * 1000 } else { 0 }, "the wait for the pin is short");
            assert_radio_levels(&io, levels);
        }
    }

    #[test]
    fn a_silent_radio_has_no_power_until_the_next_probe() {
        let _turn = sdmmc1();
        let io = robot(Radio { silent: Some(5), ..Radio::stock(true) });
        // As the loader left them: pulled up and connected.
        for (reg, value) in [(0x90, 0xffc0_5540), (0x94, 0x0003_0001), (0x20, 0x7000_1000), (0x24, 0x7777_1111), (0x28, 0x0007_0001)] { io.write32(G + reg, value); }
        let silent = Err(Fault::Card(SdioError::Command { index: 5, error: HostError::Timeout }));
        for failed in 0..3 {
            io.clear_writes();
            let (then, off_ms) = (io.now_us(), sdio::power_off_ms(failed));
            assert_eq!(off_ms, [500, 2_000, 4_000][failed as usize]);
            assert_eq!(sdio::probe_summary(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, off_ms, None).0, silent);
            assert!(io.now_us() - then > u64::from(off_ms) * 1000);
            assert_eq!(io.writes_to(G + 0x90), [0xffc0_aa80, 0xffc0_5540, 0xffc0_aa80], "no pull-up ahead of the pause");
            assert_eq!(io.writes_to(G + 0x24), [0x7777_0000, 0x7777_1111, 0x7777_0000]);
            assert_radio_given_up(&io);
            io.delay_us(2_000_000);
        }
        // The longest pause leaves the whole of the probe's time.
        io.dev.borrow_mut().silent = None;
        let summary = sdio::probe_summary(&io, sdio::vccio4_is_1v8, YES, sdio::GATE0, sdio::power_off_ms(u32::MAX), None);
        assert!(summary.to_string().ends_with(" f1-f3_disabled=true"), "{summary}");
        // Bluetooth that wakes up meanwhile keeps the power.
        let io = robot(Radio { silent: Some(5), hci_wakes_at_cmd5: true, ..Radio::stock(true) });
        assert_eq!(probe_radio(&io, YES, HCI_STOPPED, sdio::GATE0, None).0, silent);
        assert_eq!(io.dev.borrow().clock, 0);
        assert_radio_cycled(&io);
    }

    #[test]
    fn without_a_gate_0_record_the_probe_ends_after_cmd5() {
        let _turn = sdmmc1();
        for (s18a, powered, text) in [
            (false, false, "R4=0xa0ff8000 functions=2 S18A=0, stopped before CMD3: no Gate 0 record"),
            (true, true, "R4=0xa1ff8000 functions=2 S18A=1, stopped before CMD3: no Gate 0 record"),
        ] {
            let io = radio(Radio::new(s18a), powered);
            let summary = probe_radio(&io, YES, HCI_STOPPED, None, None);
            assert_eq!(summary.0, Ok(Found::Signalling(R4::from_raw(io.dev.borrow().ready_r4()))));
            assert_eq!(summary.to_string(), text);
            assert_eq!(io.dev.borrow().commands, [(52, 0x8000_0c08), (0, 0), (5, 0), (5, 0x01ff_8000)]);
            assert_eq!(io.dev.borrow().clock, 0, "the card clock stops");
            assert!(io.now_us() >= 200_000, "the power-on delay");
            assert_radio_powered(&io);
        }
        let io = radio(Radio::new(false), false);
        probe_radio(&io, YES, HCI_STOPPED, None, None);
        assert_eq!(io.writes_to(CRU + 0x178), [0x7000_0000], "24 MHz");
        assert_eq!(io.writes_to(CRU + 0x33c), [0x000c_0000]);
        assert_eq!(io.writes_to(CRU + 0x434), [0x0060_0060, 0x0060_0000]);
        assert_eq!((io.writes_to(G + 0x90), io.writes_to(G + 0x94)), (vec![0xffc0_5540], vec![0x0003_0001]));
        assert_eq!((io.writes_to(G + 0x24), io.writes_to(G + 0x30)), (vec![0x7777_1111], vec![0x0007_0000]));
    }

    #[test]
    fn the_real_driver_enumerates_over_the_controller() {
        let _turn = sdmmc1();
        for s18a in [false, true] {
            let io = radio(Radio::new(s18a), true);
            let expected = gate0(&io.dev.borrow());
            let summary = probe_radio(&io, YES, HCI_STOPPED, Some(expected), None);
            assert_eq!(summary.to_string(), format!("R4={:#010x} functions=2 S18A={} rca=0x0001 id=0297:5a5a cccr=43/03 caps=02 speed=00 bus=82 f1=none/07/512 f2=none/02/256 fn0_blk=512{}, 4 bits, clock<=400000 Hz, not tuned, phases [0, 0], not the WQ9201S: WrongIdentity(0)",
                io.dev.borrow().ready_r4(), u8::from(s18a), if s18a { " cmd11_rintsts(before=00000000 switched=01000000 cleared=00000000)" } else { "" }));
            let indexes: Vec<_> = io.dev.borrow().commands.iter().map(|c| c.0).filter(|&i| i != 52).collect();
            assert_eq!(indexes, if s18a { vec![0, 5, 5, 11, 3, 7] } else { vec![0, 5, 5, 3, 7] });
            let writes: Vec<_> = io.dev.borrow().commands.iter().filter(|c| c.0 == 52 && c.1 >> 31 != 0).map(|c| c.1).collect();
            assert_eq!(writes, [0x8000_0c08, 0x8000_0e82], "the reset and the bus width, no function");
            assert_eq!((io.get(SDIO + dwmmc::CTYPE), io.dev.borrow().clock), (1, 0));
            assert_radio_cycled(&io);
        }
    }

    #[test]
    fn cmd53_runs_over_the_controller() {
        let _turn = sdmmc1();
        let io = radio(Radio::stock(true), true);
        let expected = gate0(&io.dev.borrow());
        let mut host = Rk3566SdioHost::open(&io, YES, HCI_STOPPED).unwrap();
        host.radio_on().unwrap();
        let mut wifi = Wq9201s::new(host);
        let chip = wifi.enumerate(PowerStart::AlreadyOn, expected).unwrap().verify_identity().unwrap();
        let mut wifi = wifi.bind(&chip).unwrap();
        assert_eq!(wifi.set_block_size(1), Ok(512));
        wifi.enable_function(1).unwrap();
        let port = Port { function: 1, address: 0x40, mode: AddressMode::Increment };
        let data: Vec<u8> = (0..1024u32).map(|i| (i * 7 >> 3) as u8 ^ i as u8).collect();
        for (len, mode) in [1, 3, 5, 7, 64, 511, 512].map(|n| (n, TransferMode::Bytes)).into_iter().chain([512, 1024].map(|n| (n, TransferMode::Blocks))) {
            let mut back = vec![0x5a; len + 1];
            wifi.write_extended(port, mode, &data[..len]).unwrap();
            wifi.read_extended(port, mode, &mut back[..len]).unwrap();
            assert_eq!((&back[..len], back[len]), (&data[..len], 0x5a), "{len} bytes");
        }
        // A damaged transfer is reported, aborted and not repeated; the next one works. That holds
        // long after a probe would have run out of time.
        io.delay_us(sdio::PROBE_BUDGET_US);
        io.dev.borrow_mut().bad_crc = 1;
        io.dev.borrow_mut().commands.clear();
        let mut back = [0; 7];
        assert_eq!(wifi.read_extended(port, TransferMode::Bytes, &mut back), Err(SdioError::Command { index: 53, error: HostError::Crc }));
        assert_eq!(io.dev.borrow().commands, [(53, 0x1400_8007), (52, 0x8000_0c01)]);
        assert_eq!(wifi.read_extended(port, TransferMode::Bytes, &mut back), Ok(()));
        assert_eq!(back, data[..7]);
        assert_radio_powered(&io);
    }

    #[test]
    fn a_failed_probe_ends_with_the_clock_stopped() {
        let _turn = sdmmc1();
        let command = |index, error| Fault::Card(SdioError::Command { index, error });
        type Change = fn(&mut Radio);
        let cases: [(bool, Change, Fault, &str); 4] = [
            (false, |r| r.silent = Some(5), command(5, HostError::Timeout), "failed: Card(Command { index: 5, error: Timeout }), last CMD5 0x00000000, \
                cmd5(rintsts=00000000 status=00000000 clkena=1 clkdiv=30 pwren=1 reg_on_was_low=true reg_on_rb=Some(true) phases=[0, 0])"),
            (true, |r| r.silent = Some(11), command(11, HostError::Timeout), "failed: Card(Command { index: 11, error: Timeout }), last CMD11 0x00000000"),
            (false, |r| r.silent = Some(7), command(7, HostError::Timeout), "failed: Card(Command { index: 7, error: Timeout }), last CMD7 0x00010000"),
            (true, |r| r.stuck_switch = true, Fault::Card(SdioError::Host(HostError::VoltageSwitch)), "failed: Card(Host(VoltageSwitch)), last CMD11 0x00000000"),
        ];
        for (s18a, change, fault, text) in cases {
            let io = radio(Radio::new(s18a), true);
            let expected = gate0(&io.dev.borrow());
            change(&mut io.dev.borrow_mut());
            let summary = probe_radio(&io, YES, HCI_STOPPED, Some(expected), None);
            assert_eq!((summary.0, summary.to_string().as_str()), (Err(fault), text));
            assert_eq!(io.dev.borrow().clock, 0, "{text}");
            assert!(io.now_us() < 3_000_000, "{text}");
            assert_radio_given_up(&io);
        }
        // Neither a dead controller nor an unknown GPIO block gets as far as the pads.
        struct Dead;
        impl MockDevice for Dead {}
        let io = soc(Dead);
        assert_eq!(probe_radio(&io, |_| true, |_| true, None, None).0, Err(Fault::Controller(HostError::Controller)));
        assert!(io.now_us() < 1_000_000 && io.writes_to(G + 0x24).is_empty());
        let io = soc(Dead);
        io.set(GPIO2 + gpio::VERSION, 0);
        assert_eq!(probe_radio(&io, |_| true, |_| true, None, None).0, Err(Fault::Card(SdioError::BluetoothActive)), "its pins are unknown");
        assert_eq!(io.writes(), []);
    }

    #[test]
    fn the_radio_is_shared_with_bluetooth() {
        let _turn = sdmmc1();
        let active = Err(Fault::Card(SdioError::BluetoothActive));
        for (hci_stopped, gate, status, quiet) in [
            (false, 0xf000, 0, false), (true, 0, 0, true), (true, 0, 1, false), (true, 0, 8, false), (true, 0xf000, 9, true),
            // The divided clock is off, but the output runs from the crystal.
            (true, 0x2000, 1, false), (true, 0x2000, 0, true),
            // Only the output is off; both clocks that count are off; the output runs without the bus clock.
            (true, 0x8000, 8, false), (true, 0x9000, 1, true), (true, 0x7000, 0, false), (true, 0x1000, 0, false),
        ] {
            let io = radio(Radio::new(false), true);
            (io.set(CRU + 0x36c, gate), io.set(0xfe65_007c, status));
            io.dev.borrow_mut().hci_active = !hci_stopped;
            if !quiet { assert_eq!(probe_radio(&io, YES, HCI_STOPPED, sdio::GATE0, None).0, active, "no power cycle under Bluetooth"); }
            let found = probe_radio(&io, YES, HCI_STOPPED, None, None).0;
            assert_eq!(found.is_ok(), quiet, "{hci_stopped} {gate:#x} {status}");
            if !quiet { assert_eq!((found, io.writes()), (active, vec![]), "nothing is touched"); }
            assert_radio_powered(&io);
        }
        // The Bluetooth side asks for the SoC, which only counts while it is on.
        for (bt_reg_on, quiet) in [(1, false), (0, true)] {
            let io = robot(Radio::stock(true));
            (io.set(GPIO2 + 4, bt_reg_on << 1 | 1), io.set(GPIO2 + gpio::LEVEL, 1 << 10));
            let found = probe_radio(&io, YES, HCI_STOPPED, sdio::GATE0, None).0;
            assert_eq!((found.is_ok(), io.writes().is_empty()), (quiet, !quiet));
            if !quiet { assert_eq!(found, active); }
            assert_eq!(io.get(GPIO2 + 4), bt_reg_on << 1 | 1);
        }
        let io = radio(Radio::new(false), true);
        let mut host = Rk3566SdioHost::open(&io, YES, HCI_STOPPED).unwrap();
        host.set_clock_hz(400_000).unwrap();
        let proof = RadioQuiesced::confirm(&mut host).unwrap();
        assert_eq!(io.dev.borrow().clock, 0, "the proof stops the card clock");
        host.set_clock_hz(400_000).unwrap();
        assert_eq!(host.radio_off(proof), Err(HostError::Controller), "the card clock runs again");
        let proof = RadioQuiesced::confirm(&mut host).unwrap();
        io.set(0xfe65_007c, 1);
        assert_eq!(host.radio_off(proof), Err(HostError::Controller), "Bluetooth is in use again");
        assert_eq!(RadioQuiesced::confirm(&mut host).err(), Some(SdioError::BluetoothActive));
        assert_radio_powered(&io);
        io.set(0xfe65_007c, 0);
        let proof = RadioQuiesced::confirm(&mut host).unwrap();
        io.set(GPIO2 + gpio::LEVEL, 1 << 10);
        assert_eq!(host.radio_off(proof), Err(HostError::Controller), "Bluetooth asks for the SoC");
        assert_radio_powered(&io);
        io.set(GPIO2 + gpio::LEVEL, 0);
        // An HCI user that started after the proof, with its UART idle for the moment.
        let proof = RadioQuiesced::confirm(&mut host).unwrap();
        io.dev.borrow_mut().hci_active = true;
        assert!(!host.bt_is_quiesced());
        assert_eq!(host.radio_off(proof), Err(HostError::Controller));
        assert_radio_powered(&io);
        io.dev.borrow_mut().hci_active = false;
        // The card clock, started behind this host's back.
        let proof = RadioQuiesced::confirm(&mut host).unwrap();
        io.write32(SDIO + dwmmc::CLKENA, 1);
        assert_eq!(host.radio_off(proof), Err(HostError::Controller));
        assert_radio_powered(&io);
        let proof = RadioQuiesced::confirm(&mut host).unwrap();
        assert_eq!(host.radio_off(proof), Ok(()));
        assert_eq!((io.get(GPIO2 + 4), io.get(GPIO2 + 0xc)), (0b10, 3), "BT_REG_ON keeps its level");
    }

    #[test]
    fn the_controller_has_one_host_at_a_time() {
        let _turn = sdmmc1();
        let io = radio(Radio::new(false), true);
        let first = Rk3566SdioHost::open(&io, YES, HCI_STOPPED).unwrap();
        io.clear_writes();
        assert_eq!(Rk3566SdioHost::open(&io, YES, HCI_STOPPED).err(), Some(HostError::InUse));
        assert_eq!(probe_radio(&io, YES, HCI_STOPPED, None, None).0, Err(Fault::Controller(HostError::InUse)));
        assert_eq!(io.writes(), [], "the first one keeps its controller");
        drop(first);
        // One that fails to open gives it back too.
        io.set(GPIO2 + gpio::VERSION, 0);
        assert_eq!(Rk3566SdioHost::open(&io, YES, HCI_STOPPED).err(), Some(HostError::Controller));
        io.set(GPIO2 + gpio::VERSION, gpio::MANUAL_VERSION);
        assert!(Rk3566SdioHost::open(&io, YES, HCI_STOPPED).is_ok());
    }

    #[test]
    fn a_clock_that_stands_still_ends_the_probe() {
        /// Stops for good at the second number, in microseconds.
        struct Stops(MockMmio<Radio>, u64);
        impl MmioSpace for Stops {
            fn read32(&self, addr: u64) -> u32 { self.0.read32(addr) }
            fn write32(&self, addr: u64, value: u32) { self.0.write32(addr, value) }
            fn delay_us(&self, us: u64) { self.0.delay_us(us) }
            fn now_us(&self) -> u64 { self.0.now_us().min(self.1) }
        }
        let _turn = sdmmc1();
        // From the start, and during the power-on delay.
        for (at, fault) in [(0, Fault::Controller(HostError::Controller)), (100_000, Fault::Card(SdioError::Host(HostError::Controller)))] {
            let io = Stops(radio(Radio::new(false), true), at);
            assert_eq!(probe_radio(&io, |_| true, |_| true, None, None).0, Err(fault), "{at}");
            assert!(io.0.dev.borrow().commands.is_empty(), "no command without the power-on delay");
            assert_eq!(io.0.dev.borrow().clock, 0);
            assert!(io.0.now_us() < 1_000_000);
            if at != 0 { assert_radio_powered(&io.0); }
        }
    }

    #[test]
    fn the_cards_interrupt_goes_through_only_while_the_host_waits_for_it() {
        use std::cell::Cell;
        thread_local! {
            static CAN_PARK: Cell<bool> = const { Cell::new(true) };
            static PARKED: Cell<Option<(u64, bool)>> = const { Cell::new(None) };
            static WOKEN: Cell<bool> = const { Cell::new(false) };
        }
        struct Line;
        impl sdio::CardIrq for Line {
            fn can_park(&self) -> bool { CAN_PARK.get() }
            fn park(&self, timeout_ns: u64, unmask: &dyn Fn(), ready: &dyn Fn() -> bool) {
                if WOKEN.get() { return; }
                unmask();
                PARKED.set(Some((timeout_ns, ready())));
            }
            fn sleep(&self, _: u64) { panic!("the card is to be heard") }
        }
        let _turn = sdmmc1();
        let io = radio(Radio::new(false), false);
        let mut host = Rk3566SdioHost::open(&io, YES, HCI_STOPPED).unwrap();
        host.line = Some(&Line);
        // Bits 16 and 24: nobody knows yet which one it is.
        let (both, int_enable) = (0x0101_0000, 1 << 4);
        for can_park in [true, false] {
            CAN_PARK.set(can_park);
            io.clear_writes();
            let start = io.now_us();
            assert_eq!(host.wait_irq(300), Ok(false));
            // Without a thread the time is spent here.
            assert_eq!((PARKED.take(), io.now_us() - start >= 300), (can_park.then_some((300_000, false)), !can_park));
            assert_eq!((io.writes_to(SDIO + dwmmc::INTMASK), io.writes_to(SDIO + dwmmc::CTRL)), (vec![both, 0], vec![int_enable, 0]));
            assert_eq!(io.writes_to(SDIO + dwmmc::RINTSTS), [both], "what was latched before is forgotten");
        }
        // Somebody woke the thread ahead of the wait: the card's registers stay as they are.
        (CAN_PARK.set(true), WOKEN.set(true));
        io.clear_writes();
        assert_eq!((host.wait_irq(300), io.writes()), (Ok(false), vec![]));
    }

    #[test]
    fn a_radio_powered_up_again_gets_its_first_clocks() {
        let _turn = sdmmc1();
        use wireless::sdio::{cmd::Command, DataPhase};
        let io = radio(Radio::new(false), false);
        let mut host = Rk3566SdioHost::open(&io, YES, HCI_STOPPED).unwrap();
        for _ in 0..2 {
            host.radio_on().unwrap();
            host.set_clock_hz(400_000).unwrap();
            io.clear_writes();
            for _ in 0..2 { host.send_cmd(Command::GO_IDLE_STATE, DataPhase::None).unwrap(); }
            let first: Vec<_> = io.writes_to(SDIO + dwmmc::CMD).iter().map(|c| c & dwmmc::CMD_SEND_INIT != 0).collect();
            assert_eq!(first, [true, false]);
            let proof = RadioQuiesced::confirm(&mut host).unwrap();
            host.radio_off(proof).unwrap();
        }
    }

    #[test]
    fn the_sdio_host_refuses_bad_rates_and_only_a_probe_runs_out_of_time() {
        let _turn = sdmmc1();
        use wireless::sdio::{cmd::Command, DataPhase};
        let io = radio(Radio::new(false), true);
        let mut host = Rk3566SdioHost::open(&io, YES, HCI_STOPPED).unwrap();
        for hz in [1, 40_000, 79_999, 150_000_001, u32::MAX] { assert_eq!(host.set_clock_hz(hz), Err(HostError::Controller), "{hz}"); }
        host.radio_on().unwrap();
        host.set_clock_hz(400_000).unwrap();
        assert_eq!(host.send_cmd(Command::IO_QUERY_WINDOW, DataPhase::None), Ok(0x20ff_8000));
        io.delay_us(sdio::PROBE_BUDGET_US);
        assert_eq!(host.send_cmd(Command::IO_QUERY_WINDOW, DataPhase::None), Ok(0x20ff_8000), "no limit outside a probe");

        drop(host);

        // A card that is busy for 0.8 s after every command.
        let io = radio(Radio { slow: 400_000, ..Radio::new(false) }, true);
        let expected = gate0(&io.dev.borrow());
        let found = probe_radio(&io, YES, HCI_STOPPED, Some(expected), None).0;
        assert!(matches!(found, Err(Fault::Card(SdioError::Command { error: HostError::Timeout, .. }))), "{found:?}");
        let limit = u64::from(sdio::POWER_OFF_MS) * 1000 + sdio::PROBE_BUDGET_US;
        assert!((sdio::PROBE_BUDGET_US..limit + 2_000_000).contains(&io.now_us()), "{}", io.now_us());
        assert_eq!(io.dev.borrow().clock, 0, "the clock still stops");
        assert_radio_given_up(&io);
    }

    // --- the MicroDuck's temperature, fan and face button ---

    #[test]
    fn temperature_codes_follow_the_manuals_table() {
        for (code, mc) in [(2512, -40_000), (2072, 25_000), (1832, 60_000), (1900, 50_000), (1868, 55_000), (1460, 115_000), (1392, 125_000), (1746, 72_500)] {
            assert_eq!(thermal_fan::code_to_mc(code), Some(mc), "{code}");
            assert_eq!(thermal_fan::decode_mc(0x33, 0, 4096 - code), Some(mc), "{code} in the inverted form");
        }
        for code in [0, 1391, 2513, 4095, 4096] { assert_eq!(thermal_fan::code_to_mc(code), None, "{code}"); }
    }

    #[test]
    fn the_temperature_is_only_read_from_a_running_converter() {
        let io = plain();
        io.set(thermal_fan::DATA0, 1832);
        assert_eq!(thermal_fan::soc_temp_mc(&io), None, "no conversions");
        io.set(thermal_fan::AUTO_CON, 0x11);
        assert_eq!(thermal_fan::soc_temp_mc(&io), Some(60_000));
        io.set(thermal_fan::AUTO_CON, 0x13);
        io.set(thermal_fan::DATA0, 4096 - 1832);
        assert_eq!(thermal_fan::soc_temp_mc(&io), Some(60_000), "4096 minus the code");
        io.set(thermal_fan::AUTO_CON, 0x01);
        assert_eq!(thermal_fan::soc_temp_mc(&io), None, "sensor 0 is off");
        io.set(thermal_fan::AUTO_CON, 0x11);
        io.set(CRU + 0x368, 1 << 5);
        assert_eq!(thermal_fan::soc_temp_mc(&io), None, "one of its clocks is off");
        assert_eq!(io.writes(), []);
        for bit in [1, 2] {
            let io = soc(Untouched(&[0xfe71_0000..0xfe72_0000]));
            io.set(CRU + 0x460, 1 << bit);
            assert_eq!(thermal_fan::soc_temp_mc(&io), None, "held in reset");
        }
        assert_eq!([0, 1, 2, 28, 32, u32::MAX].map(|sensor| thermal_fan::decode_mc(!2, sensor, 1832)), [Some(60_000), Some(60_000), None, None, None, None]);
    }

    /// Refuses every write, and every read of these ranges.
    struct Untouched(&'static [std::ops::Range<u64>]);

    impl MockDevice for Untouched {
        fn read(&mut self, _regs: &mut MockRegs, addr: u64) -> Option<u32> {
            assert!(!self.0.iter().any(|range| range.contains(&addr)), "{addr:#x} read without its clock");
            None
        }
        fn write(&mut self, _regs: &mut MockRegs, addr: u64, _v: u32) -> bool { panic!("{addr:#x} written") }
    }

    #[test]
    fn the_boot_reads_the_thermal_blocks_only_with_their_clocks() {
        const TSADC: std::ops::Range<u64> = 0xfe71_0000..0xfe72_0000;
        const PWM: std::ops::Range<u64> = 0xfe6f_0000..0xfe70_0000;
        const GPIO3: std::ops::Range<u64> = 0xfe76_0000..0xfe77_0000;
        const GPIO4: std::ops::Range<u64> = 0xfe77_0000..0xfe78_0000;
        let survey = |untouched, gates: &[(u64, u32)]| {
            let io = soc(Untouched(untouched));
            for (reg, value) in [(0xfe71_0004, 0x31), (0xfe71_0020, 2072), (0xfe71_0024, 2036), (0xfe76_0070, 1 << 8), (0xfe77_0070, 1 << 24),
                (0xfe6f_0000, 7), (0xfe6f_0004, 960), (0xfe6f_0008, 480), (0xfe6f_000c, 0xb)] { io.set(reg, value); }
            for &(reg, value) in gates { io.set(reg, value); }
            thermal_io::survey(&io).to_string()
        };
        assert_eq!(survey(&[], &[(G + 0x600, 0x107)]), "tsadc(gate=true grf_con=00000107 auto_con=00000031 data0=00000818 data1=000007f4 soc_temp_mc=25000 gpu_temp_mc=30000) \
            button_down=false tach_high=true pwm8(gate=true count=7 period=960 duty=480 control=0000000b)");
        assert_eq!(survey(&[TSADC, PWM, GPIO3, GPIO4], &[(CRU + 0x368, 0xffff), (CRU + 0x37c, 0xffff)]),
            "tsadc(gate=false grf_con=00000000) button_down=unknown tach_high=unknown pwm8(gate=false)");
        // Each gate alone keeps its own block alone from being read.
        for bit in [4, 5, 6] { assert!(survey(&[TSADC], &[(CRU + 0x368, 1 << bit)]).starts_with("tsadc(gate=false grf_con=00000000) button_down=false tach_high=true pwm8(gate=true c")); }
        for bit in [1, 2] { assert!(survey(&[TSADC], &[(CRU + 0x460, 1 << bit)]).starts_with("tsadc(gate=true grf_con=00000000 held in reset) button_down=false tach_high=true pwm8(gate=true c")); }
        for bit in [13, 14] { assert!(survey(&[PWM], &[(CRU + 0x37c, 1 << bit)]).ends_with("tach_high=true pwm8(gate=false)")); }
        for bit in [6, 7] { assert!(survey(&[GPIO3], &[(CRU + 0x37c, 1 << bit)]).contains(" button_down=false tach_high=unknown pwm8(gate=true c")); }
        for bit in [8, 9] { assert!(survey(&[GPIO4], &[(CRU + 0x37c, 1 << bit)]).contains(" button_down=unknown tach_high=true ")); }
        for bit in [2, 3] { assert!(survey(&[PWM], &[(CRU + 0x45c, 1 << bit)]).ends_with(" pwm8(gate=true held in reset)")); }
        // Both levels are low: pressed. One sensor converts, in the inverted form.
        let line = survey(&[], &[(0xfe76_0070, 0), (0xfe77_0070, 0), (0xfe71_0004, 0x23), (0xfe71_0024, 4096 - 1832)]);
        assert!(line.contains(" soc_temp_mc=unknown gpu_temp_mc=60000) button_down=true tach_high=false "), "{line}");
    }

    /// The switches of the converter's analogue part.
    const ANALOGUE: u64 = 0xfdc6_0600;
    const TSADC_CLOCK: u64 = CRU + 0x1cc;
    const TSADC_RESETS: [u64; 2] = [CRU + 0x460, CRU + 0x474];
    /// All of the start: clock, resets, the converter's setup, sensor, bandgap, conversions.
    const START: [(u64, u32); 14] = [(TSADC_CLOCK, 0x7f37_1701), (TSADC_RESETS[0], 0x0006_0006), (TSADC_RESETS[1], 0x0080_0080), (TSADC_RESETS[0], 0x0006_0000),
        (TSADC_RESETS[1], 0x0080_0000), (0xfe71_0000, 0x0fc0), (0xfe71_0068, 250), (0xfe71_006c, 250), (0xfe71_0060, 4), (0xfe71_0064, 4), (0xfe71_0004, 0x32),
        (ANALOGUE, 0x0100_0100), (ANALOGUE, 0x0007_0007), (0xfe71_0004, 0x33)];

    /// A converter whose results come after this many looks at the first one, once both sensors are on.
    /// Without its clock slow enough and its analogue part on, it has none. Its reset puts all its registers to 0,
    /// but leaves `INT_EN` at `armed`. `code` is a code of the manual's table, as is sensor 1's 2036.
    struct Tsadc { looks: u32, refuses: bool, code: u32, armed: u32, stays_held: bool }

    impl Default for Tsadc {
        fn default() -> Self { Self { looks: 1, refuses: false, code: 1832, armed: 0, stays_held: false } }
    }

    impl MockDevice for Tsadc {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            if (0xfe71_0000..0xfe72_0000).contains(&addr) { assert_eq!(regs.get(TSADC_RESETS[0]) & 6, 0, "{addr:#x} read in reset"); }
            if addr != thermal_fan::DATA0 || regs.get(thermal_fan::AUTO_CON) & 0x31 != 0x31 { return None; }
            self.looks = self.looks.saturating_sub(1);
            if self.looks == 0 && regs.get(ANALOGUE) & 0x107 == 0x107 && regs.get(TSADC_CLOCK) & 0x7f37 == 0x1701 {
                let form = |code| if regs.get(thermal_fan::AUTO_CON) & 2 != 0 { (4096 - code) & 0xfff } else { code };
                let (soc, gpu) = (form(self.code), form(2036));
                (regs.set(thermal_fan::DATA0, soc), regs.set(thermal_fan::DATA1, gpu));
            }
            None
        }
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            use thermal_fan::{AUTO_CON, DEBOUNCE, DEBOUNCE_SHUTDOWN, INT_EN, PERIOD, PERIOD_HT, USER_CON};
            assert!([USER_CON, AUTO_CON, DEBOUNCE, DEBOUNCE_SHUTDOWN, PERIOD, PERIOD_HT, ANALOGUE, TSADC_CLOCK].contains(&addr) || TSADC_RESETS.contains(&addr), "{addr:#x} = {v:#x}");
            if addr == TSADC_RESETS[0] && v & 6 != 0 {
                for reg in [USER_CON, AUTO_CON, DEBOUNCE, DEBOUNCE_SHUTDOWN, PERIOD, PERIOD_HT] { regs.set(reg, 0); }
                regs.set(INT_EN, self.armed);
            }
            if addr == TSADC_RESETS[1] && v & 0x80 == 0 && self.stays_held { return true; }
            if addr == AUTO_CON && !self.refuses { regs.set(addr, v | (v & 1) << 16); }
            addr == AUTO_CON
        }
    }

    #[test]
    fn the_converter_starts_without_its_shutdown() {
        use thermal_fan::{start_converter, NotConverting, AUTO_CON, INT_EN, PERIOD, PERIOD_HT};
        let tsadc = |dev, regs: &[(u64, u32)]| {
            let io = soc(dev);
            for &(reg, value) in regs { io.set(reg, value); }
            let seen = start_converter(&io).unwrap();
            (io, seen)
        };
        // As the robot's loader leaves it.
        let (io, seen) = tsadc(Tsadc { looks: 20, ..Default::default() }, &[(TSADC_CLOCK, 0x1300), (thermal_fan::USER_CON, 0xf00), (PERIOD, 65_536), (PERIOD_HT, 65_536), (0xfe71_000c, 0x10)]);
        assert_eq!(io.writes(), START);
        assert_eq!((io.get(INT_EN), thermal_fan::soc_temp_mc(&io)), (0, Some(60_000)));
        assert!(seen.waited_us < 1_000 && io.now_us() >= 20 + 20 + 20 + 100 + 100, "{}", io.now_us());
        let line = seen.to_string();
        assert!(line.starts_with("started=ok clk_sel=00001300->00001701 phy_reset=false gates=00000000 user_con=00000f00->00000fc0 grf_con=00000000->00000107 int_en=00000000 int_pd=00000010 shutdown=[0, 0] \
            auto_con=00000000->00010033->00010033 period=65536->250 period_ht=65536->250 data0=000008d8 data1=0000080c soc_temp_mc=60000 gpu_temp_mc=30000 waited_us="), "{line}");
        // One sensor converted: the reset ends that, and no old bit comes along.
        let (io, _) = tsadc(Tsadc::default(), &[(PERIOD, 200), (AUTO_CON, 0x0302_0113)]);
        assert_eq!(io.writes(), START);
        let (io, seen) = tsadc(Tsadc::default(), &[(AUTO_CON, 0x1_0031), (INT_EN, 1), (ANALOGUE, 0x107), (TSADC_CLOCK, 0x1701)]);
        assert_eq!((io.writes(), seen.started, seen.data), (vec![], Err(NotConverting::Armed), [0; 2]), "one that runs and could reset the board is not trusted");
        assert_eq!(thermal_fan::check(&soc(Tsadc2(Tsadc::default())), seen.started.is_ok()).1.left_at, 255);
        let (io, seen) = tsadc(Tsadc::default(), &[(AUTO_CON, 0x1_0031), (ANALOGUE, 0x107), (TSADC_CLOCK, 0x1701)]);
        assert_eq!((io.writes(), seen.started), (vec![], Ok(())), "it already runs");
        // One that could reset the board is not started, whether the loader left it so or its reset does.
        for bit in 0..32 {
            let (io, seen) = tsadc(Tsadc::default(), &[(INT_EN, 1 << bit)]);
            assert_eq!((io.writes(), seen.started), (vec![], Err(NotConverting::Armed)), "{bit}");
            let (io, seen) = tsadc(Tsadc { armed: 1 << bit, ..Default::default() }, &[]);
            assert_eq!((io.writes(), seen.started, seen.int_en), (START[..5].to_vec(), Err(NotConverting::Armed), 1 << bit), "{bit}");
        }
        // The pulse also ends a reset of the analogue part that the loader left, unless it holds on.
        let (io, seen) = tsadc(Tsadc::default(), &[(TSADC_RESETS[1], 1 << 7)]);
        assert_eq!((io.writes(), seen.started, seen.phy_held), (START.to_vec(), Ok(()), true));
        let (io, seen) = tsadc(Tsadc { stays_held: true, ..Default::default() }, &[(TSADC_RESETS[1], 1 << 7)]);
        assert_eq!((io.writes(), seen.started), (START[..5].to_vec(), Err(NotConverting::HeldInReset)));
        assert_eq!(tsadc(Tsadc { refuses: true, ..Default::default() }, &[]).1.started, Err(NotConverting::Refused));
        let (io, seen) = tsadc(Tsadc { looks: u32::MAX, ..Default::default() }, &[]);
        assert_eq!((seen.started, seen.data), (Err(NotConverting::NoResult), [0; 2]));
        assert!((50_000..51_000).contains(&io.now_us()), "{}", io.now_us());
        assert!(seen.to_string().contains(" soc_temp_mc=unknown gpu_temp_mc=unknown "));
        for (reg, bits) in [(0x368, [4, 5, 6].as_slice()), (0x460, &[1, 2])] {
            for bit in bits {
                let io = soc(Untouched(&[0xfe71_0000..0xfe72_0000]));
                io.set(CRU + reg, 1 << bit);
                assert_eq!(start_converter(&io), None, "{reg:#x} bit {bit}");
            }
        }
        // The fan goes by it, and turns at full duty without it.
        for (code, duty) in [(2072, 180), (1968, 180), (1832, 180), (1746, 180), (1728, 255), (1460, 255), (0, 255), (4095, 255)] {
            let io = soc(Tsadc2(Tsadc { looks: 5, code, ..Default::default() }));
            assert_eq!(thermal_fan::check(&io, false).1.left_at, 255, "no temperature yet");
            let started = start_converter(&io).unwrap().started.is_ok();
            assert_eq!((thermal_fan::check(&io, started).1.left_at, io.get(0xfe6f_0008)), (duty, 960 * u32::from(duty) / 255), "{code}");
        }
    }

    #[test]
    fn the_converter_needs_each_of_its_waits() {
        use thermal_fan::{start_converter, NotConverting};
        /// A clock that stands still in this one of the waits. Those of the polls take 1 us.
        struct Skips(MockMmio<Tsadc>, usize, std::cell::RefCell<Vec<u64>>);
        impl MmioSpace for Skips {
            fn read32(&self, addr: u64) -> u32 { self.0.read32(addr) }
            fn write32(&self, addr: u64, value: u32) { self.0.write32(addr, value) }
            fn delay_us(&self, us: u64) {
                if us == 1 { return self.0.delay_us(us); }
                self.2.borrow_mut().push(us);
                if self.2.borrow().len() != self.1 { self.0.delay_us(us) }
            }
            fn now_us(&self) -> u64 { self.0.now_us() }
        }
        const WAITS: [u64; 5] = [20, 20, 20, 100, 100];
        // The writes before each wait ends the start. A reset is always let go of.
        for (skipped, writes) in [(1, 5), (2, 5), (3, 12), (4, 13), (5, 14), (6, 14)] {
            let io = Skips(soc(Tsadc { code: 2072, ..Default::default() }), skipped, Default::default());
            io.0.set(0xfe71_000c, 0x10);
            let started = if skipped > WAITS.len() { Ok(()) } else { Err(NotConverting::NoTime) };
            let seen = start_converter(&io).unwrap();
            assert_eq!((io.0.writes(), seen.started), (START[..writes].to_vec(), started), "wait {skipped}");
            assert_eq!(*io.2.borrow(), WAITS[..skipped.min(WAITS.len())]);
            assert_eq!(seen.int_pd, if started.is_ok() { 0x10 } else { 0 }, "nor is the block read at the end");
            assert_eq!(seen.data, if started.is_ok() { [4096 - 2072, 4096 - 2036] } else { [0; 2] }, "no result is even looked at");
            // Results that come after all do not count for the fan.
            assert_eq!(thermal_fan::cooling_temp_mc(&io, started.is_ok()), started.ok().map(|()| 30_000), "wait {skipped}: the hotter one");
        }
        // No time and a reset that holds on: the reset is what counts, and the block is not read behind it.
        for skipped in [1, 2] {
            let io = Skips(soc(Tsadc { stays_held: true, ..Default::default() }), skipped, Default::default());
            assert_eq!(start_converter(&io).unwrap().started, Err(NotConverting::HeldInReset), "wait {skipped}");
        }
    }

    /// The same, in a board whose other blocks may be written.
    struct Tsadc2(Tsadc);

    impl MockDevice for Tsadc2 {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> { self.0.read(regs, addr) }
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            ([ANALOGUE, TSADC_CLOCK].contains(&addr) || TSADC_RESETS.contains(&addr) || (thermal_fan::TSADC..thermal_fan::TSADC + 0x1_0000).contains(&addr)) && self.0.write(regs, addr, v)
        }
    }

    #[test]
    fn the_fan_follows_the_temperature() {
        for (mc, duty) in [(-1_000, 110), (59_999, 110), (60_000, 145), (67_999, 145), (68_000, 180), (74_999, 180), (75_000, 255), (120_000, 255)] {
            assert_eq!(thermal_fan::duty_for(Some(mc)), duty, "{mc}");
        }
        assert_eq!([None, Some(114_999), Some(115_000)].map(|t| thermal_fan::is_overheated(false, t)), [false, false, true]);
        assert_eq!([None, Some(105_000), Some(104_999)].map(|t| thermal_fan::is_overheated(true, t)), [true, true, false]);
        let io = plain();
        let mut fan = Fan::start(&io, Some(50_000)).unwrap();
        const PWM: u64 = 0xfe6f_0000;
        assert_eq!((io.get(PWM + 4), io.get(PWM + 0xc)), (960, 0b1011), "25 kHz from 24 MHz, high while active");
        assert_eq!(io.get(PWM + 8), 960 * 180 / 255, "the middle at least until the first update");
        let on = io.writes().iter().position(|w| *w == (PWM + 0xc, 0b1011)).unwrap();
        assert!(io.writes().iter().position(|w| w.0 == G + 0x48).unwrap() > on, "the pin comes last");
        fan.update(None).unwrap();
        assert_eq!(io.get(PWM + 8), 960, "full if the read fails");
        fan.update(Some(50_000)).unwrap();
        assert_eq!(io.get(PWM + 8), 960 * 110 / 255);
        io.clear_writes();
        fan.update(Some(51_000)).unwrap();
        assert_eq!(io.writes(), []);
        // A trial keeps it at the middle or full.
        for (temp_mc, duty) in [(Some(50_000), 180), (Some(74_999), 180), (Some(75_000), 255), (Some(20_000), 180), (None, 255)] {
            fan.hold(temp_mc).unwrap();
            assert_eq!(io.get(PWM + 8), 960 * duty / 255, "{temp_mc:?}");
        }
        // A start without a temperature, or when it is hot, never runs slower than full.
        for temp_mc in [None, Some(75_000)] {
            let io = plain();
            Fan::start(&io, temp_mc).unwrap();
            assert_eq!(io.writes_to(PWM + 8), [960], "{temp_mc:?}");
        }
    }

    #[test]
    fn a_clock_that_stands_still_leaves_the_fan_at_full_duty() {
        struct Stopped<D: MockDevice>(MockMmio<D>);
        impl<D: MockDevice> MmioSpace for Stopped<D> {
            fn read32(&self, addr: u64) -> u32 { self.0.read32(addr) }
            fn write32(&self, addr: u64, value: u32) { self.0.write32(addr, value) }
            fn delay_us(&self, _: u64) {}
            fn now_us(&self) -> u64 { 0 }
        }
        const RESET: u64 = CRU + 0x45c;
        /// PWM8 takes nothing while it is in reset, and this one never leaves it if it `holds`.
        struct Pwm8 { holds: bool }
        impl MockDevice for Pwm8 {
            fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
                if (0xfe6f_0000..0xfe70_0000).contains(&addr) { assert_eq!(regs.get(RESET) & 0xc, 0, "{addr:#x} written in reset"); }
                addr == RESET && v & 0xc == 0 && self.holds
            }
        }
        let io = Stopped(soc(Pwm8 { holds: false }));
        let (fan, check) = thermal_fan::check(&io, false);
        assert_eq!((fan.is_some(), check.started, check.left_at), (true, Ok(()), 255));
        assert_eq!((io.0.get(RESET) & 0xc, io.0.get(0xfe6f_0008), io.0.get(0xfe6f_000c)), (0, 960, 0b1011));
        let io = Stopped(soc(Pwm8 { holds: true }));
        let (fan, check) = thermal_fan::check(&io, false);
        assert!(fan.is_none() && check.started.is_err() && check.left_at == 0, "{check}");
    }

    /// The fan's speed signal: how many looks at it half a pulse lasts, 0 for a fan that stands still, and
    /// after how many looks the supply's noise turns a single one around.
    struct Turning { half: u32, noise: u32, looks: u32 }

    impl MockDevice for Turning {
        fn read(&mut self, _: &mut MockRegs, addr: u64) -> Option<u32> {
            if addr != 0xfe76_0070 { return None; }
            self.looks += 1;
            let high = self.looks.checked_div(self.half).is_none_or(|n| n % 2 == 0) != (self.noise != 0 && self.looks % self.noise == 0);
            Some(u32::from(high) << 8)
        }
    }

    #[test]
    fn the_fans_speed_comes_from_2_pulses_a_turn() {
        let rpm = |pulses, window_us| thermal_fan::Spin { pulses, falls: pulses, window_us }.rpm();
        for (pulses, window_us, turns) in [(0, 1_000_000, 0), (1, 1_000_000, 30), (100, 1_000_000, 3_000), (50, 500_000, 3_000), (100, 0, 0), (0, 0, 0),
            (u32::MAX, 1, u32::MAX), (u32::MAX, u64::MAX, 0)] { assert_eq!(rpm(pulses, window_us), turns, "{pulses} in {window_us} us"); }

        const PWM: u64 = 0xfe6f_0000;
        // Also says which duties were written, in their order.
        let duties_after = |started, half, noise, regs: &[(u64, u32)]| {
            let io = soc(Turning { half, noise, looks: 0 });
            for &(reg, value) in regs { io.set(reg, value); }
            let (fan, check) = thermal_fan::check(&io, started);
            assert!(io.now_us() <= 2_500_000, "{} us", io.now_us());
            assert_eq!(fan.is_some(), check.started.is_ok());
            assert_eq!((io.get(PWM + 0xc), io.get(PWM + 8)), (0b1011, 960 * u32::from(check.left_at) / 255), "it goes on turning");
            (check, io.writes_to(PWM + 8))
        };
        let check = |half, noise, regs: &[(u64, u32)]| duties_after(true, half, noise, regs).0;
        // Each look takes 21 us: 238 of them are 5 ms.
        for noise in [0, 3, 7] {
            let seen = check(238, noise, &[]);
            let spin = seen.spin.unwrap();
            assert!((99..=101).contains(&spin.pulses) && (2_950..=3_050).contains(&spin.rpm()), "{spin:?}");
            assert_eq!(spin.falls > 2 * spin.pulses, noise != 0, "{spin:?}");
            assert_eq!(seen.left_at, 255, "no temperature");
        }
        assert_eq!(check(0, 0, &[]).to_string(), "started=ok duty=255/255 pulses=0 window_ms=1000 rpm=0 falls=0 left_at=255/255");
        for (code, left_at) in [(2072, 180), (1832, 180), (1746, 180), (1728, 255), (1460, 255)] {
            let sensors = |control, gpu| [(thermal_fan::AUTO_CON, control), (thermal_fan::DATA0, code), (thermal_fan::DATA1, gpu)];
            let (seen, duties) = duties_after(true, 238, 0, &sensors(0x31, 2036));
            assert_eq!((seen.measured_at, seen.left_at, duties), (left_at, left_at, vec![960 * u32::from(left_at) / 255]), "{code}");
            // The SoC's alone is not enough: the GPU's sensor shows no temperature, or is off, or is the hot one, or
            // the start failed. Then the first duty written is the full one, and the only one.
            for (started, control, gpu) in [(true, 0x31, 0), (true, 0x31, 1391), (true, 0x31, 2513), (true, 0x31, 4095), (true, 0x11, 2036), (false, 0x31, 2036), (true, 0x31, 1728)] {
                let (seen, duties) = duties_after(started, 238, 0, &sensors(control, gpu));
                assert_eq!((seen.measured_at, seen.left_at, duties), (255, 255, vec![960]), "{code} {started} {control:#x} {gpu}");
            }
        }
        // A bank that is none this driver knows: the fan turns, and nobody counts.
        assert_eq!(check(238, 0, &[(0xfe76_0078, 1)]).to_string(), "started=ok not measured: NoDevice left_at=255/255");
    }

    #[test]
    fn the_boot_looks_at_the_cameras_power_and_clocks_and_never_at_the_camera() {
        const I2C2: std::ops::Range<u64> = 0xfe5b_0000..0xfe5c_0000;
        // The CSI host, RKCIF and the ISP, and the PHY.
        const VI: std::ops::Range<u64> = 0xfdfb_0000..0xfe00_0000;
        const PHY: std::ops::Range<u64> = 0xfe87_0000..0xfe88_0000;
        const GPIO: std::ops::Range<u64> = 0xfe74_0000..0xfe78_0000;
        let survey = |untouched, regs: &[(u64, u32)]| {
            let io = soc(Untouched(untouched));
            io.set(0xfe5b_0000, 0x0004_0001);
            for &(reg, value) in regs { io.set(reg, value); }
            camera_prep::survey(&io)
        };
        assert_eq!(survey(&[VI, PHY, GPIO], &[]).to_string(), "pd_vi_on=true vi_bus_idle=false i2c2_gate=true i2c2_reset=false csi_gate=true csi_reset=false \
            i2c2_con=00040001 power_raw=[0, 0] idle_raw=[0, 0, 0] clk_sel_raw=[0, 0] clk_gate_raw=[0, 0, 0] softrst_raw=[0, 0]");
        let marked = [(PMU + 0x98, 0x41), (PMU + 0xa0, 0x42), (PMU + 0x50, 0x8), (PMU + 0x60, 0x9), (PMU + 0x68, 0xa), (CRU + 0x188, 0x11), (CRU + 0x18c, 0x12),
            (CRU + 0x348, 0x21), (CRU + 0x34c, 0x10), (CRU + 0x384, 0x23), (CRU + 0x43c, 0x8001), (CRU + 0x46c, 0x31), (CRU + 0x378, 0xc), (CRU + 0x458, 0x30)];
        assert_eq!(survey(&[VI, PHY, GPIO, I2C2], &marked).to_string(), "pd_vi_on=false vi_bus_idle=true i2c2_gate=false i2c2_reset=true csi_gate=false csi_reset=true \
            i2c2_con=unread power_raw=[41, 42] idle_raw=[8, 9, a] clk_sel_raw=[11, 12] clk_gate_raw=[21, 10, 23] softrst_raw=[8001, 31]");
        // Each bit alone, and no other.
        for bit in 0..16 {
            let alone = |reg| survey(&[VI, PHY, GPIO], &[(reg, 1 << bit)]);
            for reg in [0x98, 0xa0] { assert_eq!(alone(PMU + reg).is_vi_on(), bit != 6, "{reg:#x} bit {bit}"); }
            for reg in [0x60, 0x68] { assert_eq!(alone(PMU + reg).is_vi_bus_idle(), bit == 3, "{reg:#x} bit {bit}"); }
            assert_eq!([0x348, 0x34c].map(|reg| alone(CRU + reg).is_csi_clocked()), [bit > 5, bit != 4], "bit {bit}");
            assert_eq!(alone(CRU + 0x43c).is_csi_held(), matches!(bit, 0..=2 | 15), "bit {bit}");
        }
        for (reg, bit) in [(0x378, 2), (0x378, 3), (0x380, 10), (0x458, 4), (0x458, 5)] {
            let seen = survey(&[VI, PHY, GPIO, I2C2], &[(CRU + reg, 1 << bit)]);
            assert_eq!((seen.i2c2_con, seen.i2c2_clocked, seen.i2c2_held), (None, reg == 0x458, reg == 0x458), "{reg:#x} bit {bit}");
        }
    }

    const CAMERA: u64 = wiring::CAMERA_BUS;
    const GPIO3: u64 = gpio::BASES[3];
    const GPIO4: u64 = gpio::BASES[4];

    /// I2C2 with the camera on it, which only answers with its clock, its pins and its time.
    struct Camera {
        /// What it says at 0x03f0 and 0x03f1, and how many of these reads it answers.
        id: [u8; 2],
        answers: u32,
        reads: Vec<u32>,
    }

    impl MockDevice for Camera {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            let pins = |bank: u64| regs.get(bank + 4) & regs.get(bank + 0xc);
            [GPIO3, GPIO4].into_iter().find(|bank| addr == bank + gpio::LEVEL).map(|bank| pins(bank) << 16)
        }
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            let Some(off) = addr.checked_sub(CAMERA).filter(|&o| o < 0x1000) else { return false };
            let pending = regs.get(CAMERA + i2c::IPD);
            match off {
                i2c::IPD => {
                    regs.set(addr, pending & !v);
                    return true;
                }
                i2c::CON if v & i2c::CON_START != 0 => regs.set(CAMERA + i2c::IPD, pending | i2c::IPD_START),
                i2c::CON if v & i2c::CON_STOP != 0 => regs.set(CAMERA + i2c::IPD, pending | i2c::IPD_STOP),
                i2c::MTXCNT => panic!("a write to the camera"),
                i2c::MRXCNT => {
                    let register = regs.get(CAMERA + i2c::MRXRADDR);
                    self.reads.push(register);
                    assert_eq!((v, regs.get(CAMERA + i2c::MRXADDR) & 0xff), (1, 0x37 << 1));
                    assert_eq!((regs.get(CRU + 0x18c) & 0xff00, regs.get(CRU + 0x34c) >> 8 & 1, regs.get(G + 0x70) & 0x77), (0x8000, 0, 1), "24 MHz at the pad");
                    assert_eq!((regs.get(GPIO4 + 4) & 2, regs.get(GPIO3 + 4) & 0x40), (2, 0x40), "out of reset");
                    let byte = match register { 0x0300_f003 => self.id[0], 0x0300_f103 => self.id[1], _ => panic!("{register:#x}") };
                    let answers = self.reads.len() as u32 <= self.answers;
                    if answers { regs.set(CAMERA + i2c::RXDATA0, byte.into()); }
                    regs.set(CAMERA + i2c::IPD, pending | if answers { i2c::IPD_MBRF } else { i2c::IPD_NAKRCV });
                }
                _ => {}
            }
            false
        }
    }

    /// The robot's camera as the loader leaves it: 1.8 V, and a clock without a meaning.
    fn camera(id: [u8; 2], answers: u32) -> MockMmio<Camera> {
        let io = soc(Camera { id, answers, reads: vec![] });
        (io.set(pinmux::PMU_GRF + 0x140, 0x54), io.set(pinmux::PMU_GRF + 0x144, 0xab), io.set(CRU + 0x18c, 0xc001));
        io.set(CAMERA + i2c::CON, 0x0004_0300);
        io
    }

    #[test]
    fn the_camera_tells_its_name_and_goes_back_into_reset() {
        let io = camera([0x20, 0x93], 2);
        let seen = camera_id::probe(&io);
        assert_eq!(seen.to_string(), "vccio6_1v8=true id=0x2093 match=true mclk=24000000 pads(rst=1 pwdn=1) off=ok");
        assert!(seen.is_match() && (40_000..50_000).contains(&io.now_us()), "{}", io.now_us());
        // Outside the bus itself and the pads' functions, this and nothing else.
        let steps: Vec<_> = io.writes().into_iter().filter(|w| w.0 & !0xfff != CAMERA && w.0 & !0xfff != G).collect();
        let (reset, pwdn) = (|on: u32| (GPIO4 + 4, 0x0002_0000 | on << 1), |on: u32| (GPIO3 + 4, 0x0040_0000 | on << 6));
        let (reset_out, pwdn_out) = ((GPIO4 + 0xc, 0x0002_0002), (GPIO3 + 0xc, 0x0040_0040));
        let (clock_off, clock_on) = ((CRU + 0x34c, 0x0100_0100), (CRU + 0x34c, 0x0100_0000));
        let at = steps.iter().position(|w| *w == (CRU + 0x18c, 0xff00_8000)).unwrap();
        let before: Vec<_> = steps[..at].iter().filter(|w| w.0 & !0xfff != CRU || w.0 == CRU + 0x34c).copied().collect();
        assert_eq!(before, [clock_off, reset(0), reset_out, pwdn(0), pwdn_out]);
        assert_eq!(steps[at + 1..], [clock_on, pwdn(1), reset(1), reset(0), reset_out, pwdn(0), pwdn_out, clock_off]);
        let level = io.writes().iter().position(|w| *w == reset(0)).unwrap();
        assert!(io.writes().iter().position(|w| w.0 == G + 0x70).unwrap() > level, "low before the pad is a GPIO");
    }

    #[test]
    fn a_camera_that_does_not_answer_ends_in_reset_too() {
        let is_off = |io: &MockMmio<Camera>| {
            assert_eq!((io.get(GPIO4 + 4) & 2, io.get(GPIO3 + 4) & 0x40, io.get(CRU + 0x34c) >> 8 & 1), (0, 0, 1), "in reset, without a clock");
        };
        for (io, text) in [
            (camera([0x20, 0x53], 2), "vccio6_1v8=true id=0x2053 match=false mclk=24000000 pads(rst=1 pwdn=1) off=ok"),
            (camera([0; 2], 0), "vccio6_1v8=true id=none failed: Read(1008, Nak) match=false mclk=24000000 pads(rst=1 pwdn=1) off=ok"),
            (camera([0; 2], 1), "vccio6_1v8=true id=none failed: Read(1009, Nak) match=false mclk=24000000 pads(rst=1 pwdn=1) off=ok"),
        ] {
            assert_eq!(camera_id::probe(&io).to_string(), text);
            is_off(&io);
        }
        // An unknown I2C controller, and a GPIO bank that is none.
        let io = camera([0x20, 0x93], 2);
        io.set(CAMERA + i2c::CON, 5 << 16);
        assert_eq!(camera_id::probe(&io).to_string(), "vccio6_1v8=true id=none failed: Bus(NoDevice) match=false mclk=0 off=ok");
        is_off(&io);
        let io = camera([0x20, 0x93], 2);
        io.set(GPIO3 + gpio::VERSION, 0);
        assert_eq!(camera_id::probe(&io).to_string(), "vccio6_1v8=true id=none failed: Pins(NoDevice) match=false mclk=0 off=unconfirmed");
        assert!(io.dev.borrow().reads.is_empty() && io.writes().iter().all(|w| w.0 & !0xfff == CRU));
    }

    #[test]
    fn the_cameras_pads_are_only_driven_at_1_8_v() {
        // The robot's own selection, and that with each bit that counts the wrong way round: 1.8 V off,
        // 2.5 V on, 3.3 V on, test mode. Then nothing, and everything.
        for (low, high, is_1v8) in [(0x54, 0xab, true), (0x14, 0xab, false), (0x2054, 0xab, false), (0x54, 0xeb, false), (0x54, 0x20ab, false), (0, 0, false), (0xffff, 0xffff, false)] {
            let io = camera([0x20, 0x93], 2);
            (io.set(pinmux::PMU_GRF + 0x140, low), io.set(pinmux::PMU_GRF + 0x144, high));
            assert_eq!(wiring::vccio6_is_1v8(&&io), is_1v8, "{low:#x} {high:#x}");
            if is_1v8 { continue; }
            assert_eq!(wiring::camera_bus(&io).err(), Some(SocError::ReadOnly));
            assert_eq!(camera_id::probe(&io).to_string(), "vccio6_1v8=false id=none match=false, not started: VCCIO6 is not confirmed at 1.8 V");
            assert_eq!(io.writes(), []);
        }
    }

    const MS: u64 = 1_000_000;

    #[test]
    fn button_presses_are_debounced_and_told_apart() {
        let mut button = Debounce::default();
        let mut at = |down, ms: u64| button.sample(down, ms * MS);
        assert_eq!([at(true, 0), at(false, 5), at(true, 10), at(true, 24)], [None; 4], "it bounces");
        assert_eq!((at(true, 25), at(true, 45)), (Some(Press::Down), None));
        assert_eq!([at(false, 60), at(true, 65), at(false, 70)], [None; 3], "a gap too short to be a release");
        assert_eq!((at(false, 85), at(false, 105)), (Some(Press::Short), None));
        assert_eq!((at(true, 200), at(true, 215)), (None, Some(Press::Down)));
        assert_eq!((at(true, 1_199), at(true, 1_200), at(true, 5_000)), (None, Some(Press::Long), None));
        assert_eq!((at(false, 5_020), at(false, 5_040)), (None, None), "a long press is not also a short one");
        assert_eq!((DEBOUNCE_NS, LONG_NS), (15 * MS, 1_000 * MS));
    }

    #[test]
    fn a_long_hold_is_an_escape_once() {
        let hold = ESCAPE_HOLD_NS;
        let mut button = Debounce::with_escape(hold);
        // A tick every 4 ms, with a gap too short for a release. Then a press that ends right before its time.
        let mut press = |from: u64, ns: u64| (from..from + ns).step_by(4 * MS as usize).filter_map(|t| {
            button.sample(t != from + 400 * MS, t).filter(|p| *p != Press::Down).map(|p| (p, t - from))
        }).collect::<Vec<_>>();
        assert_eq!(press(0, hold - MS), [(Press::Long, LONG_NS)]);
        let up = hold + 20 * MS;
        assert_eq!([button.sample(false, hold), button.sample(false, up)], [None; 2], "let go in time");
        let mut press = |from: u64, ns: u64| (from..from + ns).step_by(4 * MS as usize).filter_map(|t| {
            button.sample(true, t).filter(|p| *p != Press::Down).map(|p| (p, t - from))
        }).collect::<Vec<_>>();
        assert_eq!(press(up + 4 * MS, 2 * hold), [(Press::Long, LONG_NS), (Press::Escape, hold)]);
        let mut plain = Debounce::default();
        assert!((0..10_000).all(|ms| plain.sample(true, ms * MS) != Some(Press::Escape)), "the servo loop's has none");
        assert_eq!((ESCAPE_HOLD_NS, MAX_GAP_NS), (3_000 * MS, 250 * MS));
    }

    #[test]
    fn a_gap_between_the_ticks_is_not_held_time() {
        // The boot core's ticks every 4 ms of a press from 10 s on, without those of a log flush.
        let escape = |flush: std::ops::Range<u64>| {
            let mut button = Debounce::with_escape(ESCAPE_HOLD_NS);
            (0..20_000).step_by(4).filter(|ms| !flush.contains(ms)).find(|&ms| button.sample(ms >= 10_000, ms * MS) == Some(Press::Escape))
        };
        assert_eq!(escape(0..0), Some(13_000));
        assert_eq!(escape(12_004..12_248), Some(13_000), "a short flush costs a hold nothing");
        // In a long one the button may have been let go and pressed again: 3 s more from its end on.
        for end in [12_256, 12_800, 15_000] { assert_eq!(escape(12_004..end), Some(end + 3_000)); }
        assert_eq!(escape(10_004..11_000), Some(14_000), "right after the first look");
        assert_eq!(escape(9_000..11_000), Some(14_000), "nobody saw it go down");
        // Let go in the gap: nothing is left of the first press.
        let mut button = Debounce::with_escape(ESCAPE_HOLD_NS);
        assert!((0..2_900).step_by(4).all(|ms| button.sample(true, ms * MS) != Some(Press::Escape)));
        assert!((4_000..6_000).step_by(4).all(|ms| button.sample(ms >= 4_100, ms * MS) != Some(Press::Escape)));
    }

    /// The face button, up in this time.
    struct UpIn(std::ops::Range<u64>);
    /// Its board, whose clock the device cannot see otherwise, and the looks at the button.
    struct HeldBoard(MockMmio, UpIn, std::cell::Cell<u32>);

    impl MmioSpace for &HeldBoard {
        fn read32(&self, addr: u64) -> u32 {
            if addr != gpio::BASES[4] + gpio::LEVEL { return self.0.read32(addr); }
            self.2.set(self.2.get() + 1);
            u32::from(self.1.0.contains(&self.0.now_us())) << 24
        }
        fn write32(&self, addr: u64, value: u32) { self.0.write32(addr, value) }
        fn delay_us(&self, us: u64) { self.0.delay_us(us) }
        fn now_us(&self) -> u64 { self.0.now_us() }
    }

    #[test]
    fn only_a_button_held_from_the_boot_on_ends_it() {
        // The LED starts at the first look, and takes this long.
        let boot_with = |up: std::ops::Range<u64>, led_us| {
            let board = HeldBoard(plain(), UpIn(up), std::cell::Cell::new(0));
            let button = FaceButton::open(&board).unwrap();
            let (mut looks, opened_us) = (0, board.0.now_us());
            let held = boot_escape_held(&board, &button, |now_ns| {
                looks += 1;
                assert_eq!(board.2.get(), looks, "every look counts, and comes ahead of anything slow");
                if looks == 1 {
                    assert_eq!(now_ns, opened_us * 1000, "the hold starts at the first look");
                    board.0.delay_us(led_us);
                }
            });
            assert!(looks != 0 || board.2.get() == 1, "a button that is up gets one look");
            (held, looks, board.0.now_us())
        };
        let boot = |until_us| boot_with(until_us..u64::MAX, 0);
        let (held, looks, took_us) = boot(0);
        assert!(!held && looks == 0 && took_us < 1_000, "a boot without it loses no time: {took_us} us");
        for until_us in [1, 10_000, 1_000_000, 2_990_000] {
            let (held, _, took_us) = boot(until_us);
            assert!(!held && took_us < until_us + 30_000, "{until_us}: {took_us}");
        }
        let (held, looks, took_us) = boot(u64::MAX);
        assert!(held && looks > 100 && (3_000_000..3_020_000).contains(&took_us), "{looks} {took_us}");
        let never = u64::MAX..u64::MAX;
        let (held, _, took_us) = boot_with(never.clone(), 200_000);
        assert!(held && (3_000_000..3_020_000).contains(&took_us), "the LED's start is part of the hold: {took_us}");
        // Longer than a gap may be: let go and pressed again or not, it takes 3 s from there on.
        for up in [never, 100_000..300_000] {
            let (held, _, took_us) = boot_with(up, 400_000);
            assert!(held && (3_400_000..3_420_000).contains(&took_us), "{took_us}");
        }

        /// A clock that stands still.
        struct Frozen(MockMmio);
        impl MmioSpace for &Frozen {
            fn read32(&self, addr: u64) -> u32 { self.0.read32(addr) }
            fn write32(&self, addr: u64, value: u32) { self.0.write32(addr, value) }
            fn delay_us(&self, _: u64) {}
            fn now_us(&self) -> u64 { 7 }
        }
        let board = Frozen(plain());
        let button = FaceButton::open(&board).unwrap();
        assert!(button.is_down() && !boot_escape_held(&board, &button, |_| {}));
    }

    #[test]
    fn the_face_button_is_low_while_pressed() {
        let io = plain();
        let button = FaceButton::open(&io).unwrap();
        assert!(Route::FaceButton.is_connected(&io));
        assert!(button.is_down());
        io.set(gpio::BASES[4] + gpio::LEVEL, 1 << 24);
        assert!(!button.is_down());
        io.set(gpio::BASES[4] + gpio::VERSION, 0);
        assert_eq!(FaceButton::open(&io).err(), Some(SocError::NoDevice));
    }

    // --- the MicroDuck's head bus ---

    /// Everything on I2C3, by address. A missing chip refuses its address.
    #[derive(Default)]
    struct HeadChips {
        chips: Vec<(u8, Vec<u8>)>,
        /// Fused samples the IMU still has, as FIFO words.
        fifo: Vec<[u8; 7]>,
        /// Chips that stopped answering.
        gone: Vec<u8>,
        /// Address, register and value of every byte written to a register.
        written: Vec<(u8, u8, u8)>,
        /// The target of a read without a register, once it has acknowledged.
        plain: Option<u8>,
    }

    impl HeadChips {
        fn reg(&mut self, addr: u8, reg: u8) -> Option<&mut u8> {
            if self.gone.contains(&addr) { return None; }
            self.chips.iter_mut().find(|c| c.0 == addr).map(|c| &mut c.1[usize::from(reg)])
        }

        fn load(&mut self, addr: u8, reg: u8, n: usize) -> Option<Vec<u8>> {
            self.reg(addr, reg)?;
            if addr == 0x6a && reg == 0x1b { return Some(vec![self.fifo.len() as u8, 0]); }
            if addr == 0x6a && reg == 0x78 { return Some(self.fifo.drain(..n / 7).flatten().collect()); }
            (0..n as u8).map(|i| self.reg(addr, reg + i).copied()).collect()
        }
    }

    impl MockDevice for HeadChips {
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            let Some(off) = addr.checked_sub(HEAD).filter(|&o| o < 0x1000) else { return false };
            let pending = regs.get(HEAD + i2c::IPD);
            let mut raise = |bit| regs.set(HEAD + i2c::IPD, pending | bit);
            match off {
                i2c::IPD => { regs.set(HEAD + i2c::IPD, pending & !v); return true; }
                i2c::CON if v & i2c::CON_START != 0 => raise(i2c::IPD_START),
                i2c::CON if v & i2c::CON_STOP != 0 => raise(i2c::IPD_STOP),
                i2c::MTXCNT => {
                    let [to, reg, value, _] = regs.get(HEAD + i2c::TXDATA0).to_le_bytes();
                    let addr = to >> 1;
                    let known = self.reg(addr, 0).is_some();
                    if to & 1 != 0 {
                        assert_eq!(v, 1);
                        self.plain = known.then_some(addr);
                    } else {
                        assert_eq!(v, 3, "one register at a time");
                        self.written.push((addr, reg, value));
                        match (addr, reg, value) {
                            _ if !known => {}
                            (0x45, 0, 0x55) => self.chips.iter_mut().find(|c| c.0 == addr).unwrap().1[1..].fill(0),
                            // The ID of the AW21009 and the reset bit of the IMU keep what they read.
                            (0x20, 0x70, _) => {}
                            (0x6a, 0x12, v) if v & 1 != 0 => {}
                            _ => *self.reg(addr, reg).unwrap() = value,
                        }
                    }
                    regs.set(HEAD + i2c::IPD, pending | if known { i2c::IPD_MBTF } else { i2c::IPD_NAKRCV });
                }
                i2c::MRXCNT => {
                    let (addr, reg) = match self.plain.take() {
                        Some(addr) => (addr, 0),
                        None => ((regs.get(HEAD + i2c::MRXADDR) >> 1) as u8 & 0x7f, regs.get(HEAD + i2c::MRXRADDR) as u8),
                    };
                    let data = self.load(addr, reg, v as usize);
                    for (i, word) in data.iter().flat_map(|d| d.chunks(4)).enumerate() {
                        let mut bytes = [0; 4];
                        bytes[..word.len()].copy_from_slice(word);
                        regs.set(HEAD + i2c::RXDATA0 + 4 * i as u64, u32::from_le_bytes(bytes));
                    }
                    regs.set(HEAD + i2c::IPD, pending | if data.is_some() { i2c::IPD_MBRF } else { i2c::IPD_NAKRCV });
                }
                _ => {}
            }
            false
        }
    }

    /// A bus with the chips at `addrs`, each with its right ID.
    fn head(addrs: &[u8]) -> MockMmio<HeadChips> {
        let chips = addrs.iter().map(|&addr| {
            let mut regs = vec![0; 256];
            let (at, id) = match addr { 0x45 => (0x00, 0x09), 0x20 => (0x70, 0x12), 0x6a => (0x0f, 0x70), _ => (0, 0) };
            regs[at] = id;
            (addr, regs)
        }).collect();
        let io = soc(HeadChips { chips, ..Default::default() });
        io.set(HEAD + i2c::CON, 3 << 16);
        io
    }

    /// A fused sample of no rotation.
    const LEVEL: [u8; 7] = [0x13 << 3, 0, 0, 0, 0, 0, 0];

    #[test]
    fn one_owner_serves_every_chip_of_the_head_bus() {
        let io = head(&[0x45, 0x20, 0x6a]);
        let blinking = Aw2023::start(&io).unwrap();
        io.clear_writes();
        io.dev.borrow_mut().written.clear();
        let (mut bus, found) = HeadBus::start(&io, Some(blinking)).unwrap();
        assert_eq!(found, Head { green_led: true, face_leds: Ok(()), imu: Ok(()), distance_sensor: false });
        assert!(io.writes().iter().all(|w| w.0 & !0xffff == HEAD), "the running bus is taken over, not opened again");
        let written = std::mem::take(&mut io.dev.borrow_mut().written);
        assert_eq!(written.iter().filter(|w| w.0 == 0x45).collect::<Vec<_>>(), [&(0x45, 0x35, 0)], "the headlight goes dark, and nothing else there changes");
        let face: Vec<_> = written.iter().filter(|w| w.0 == 0x20).map(|w| (w.1, w.2)).collect();
        let mut limited = vec![(0x70, 0), (0x20, 1), (0x58, 0x20)];
        limited.extend((0x46..=0x4e).map(|reg| (reg, 0xff)));
        limited.push((0x45, 0));
        assert_eq!(face, limited, "dark, and limited to an eighth of the maximum");

        io.dev.borrow_mut().fifo = vec![LEVEL, LEVEL];
        let now = io.now_us() * 1000;
        let sample = bus.read_imu(now).unwrap();
        assert_eq!((sample.rotation, sample.gyro), ([1.0, 0.0, 0.0, 0.0], [0.0; 3]));
        assert!(bus.read_imu(now + head_bus::IMU_STALE_NS - 1).is_some());
        assert_eq!(bus.read_imu(now + head_bus::IMU_STALE_NS), None, "too old");

        io.dev.borrow_mut().written.clear();
        for on in [true, true, false] { bus.set_camera_light(on).unwrap(); }
        assert_eq!(std::mem::take(&mut io.dev.borrow_mut().written), [(0x20, 0x31, 0xff), (0x20, 0x45, 0), (0x20, 0x31, 0), (0x20, 0x45, 0)], "channel 9");
        for channel in [0, 10] { assert_eq!(bus.set_face_led(channel, 1), Err(SocError::InvalidArg)); }
        bus.set_face_led(1, 7).unwrap();
        assert_eq!(io.dev.borrow().written, [(0x20, 0x21, 7), (0x20, 0x45, 0)]);
        // The PMIC's bus is never touched, though the PMIC has the address of the LED driver.
        assert!(io.writes().iter().all(|w| w.0 & !0xffff != 0xfdd4_0000));
    }

    #[test]
    fn the_boot_reads_the_imu_once_and_the_heartbeat_goes_on() {
        let with_sample = || {
            let io = head(&[0x45, 0x20, 0x29, 0x6a]);
            {
                let mut dev = io.dev.borrow_mut();
                let regs = &mut dev.chips[3].1;
                regs[0x1e] = 7;
                // 6 degrees above 25, 100, -100 and 0 of 70 mdps, 8192, 0 and -8192 of 0.122 mg.
                regs[0x20..0x2e].copy_from_slice(&[0, 6, 100, 0, 0x9c, 0xff, 0, 0, 0, 0x20, 0, 0, 0, 0xe0]);
            }
            io
        };
        const SEEN: &str = "LSM6DSV16X who_am_i=0x70 addr=0x6a accel=[0.999, 0.000, -0.999] g gyro=[0.122, -0.122, 0.000] rad/s temp=31.0 C";
        let asked = |io: &MockMmio<HeadChips>| io.writes_to(HEAD + i2c::MRXADDR).iter().map(|a| (a >> 1) as u8 & 0x7f).collect::<std::collections::BTreeSet<_>>();

        let io = with_sample();
        let led = Aw2023::start(&io).unwrap();
        io.clear_writes();
        io.dev.borrow_mut().written.clear();
        let start = io.now_us();
        let (led, imu, ids, glow) = head_bus::probe_head(&io, Some(led));
        assert_eq!(glow.to_string(), "AW21009G ok (gb_blue=0x40)");
        assert_eq!((imu.to_string().as_str(), ids.to_string().as_str()), (SEEN, "aw21009=Ok(0x12) distance_0x29=true"));
        assert!((100_000..200_000).contains(&(io.now_us() - start)));
        assert!(io.writes().iter().all(|w| w.0 & !0xffff == HEAD), "the running bus is taken over, and the PMIC's never used");
        assert_eq!(asked(&io), std::collections::BTreeSet::from([0x20, 0x6a]));
        let written = std::mem::take(&mut io.dev.borrow_mut().written);
        assert!(written.iter().all(|w| [0x6a, 0x20].contains(&w.0)), "the two others are left alone");
        led.unwrap().beat(u64::MAX / 2).unwrap();
        assert_eq!(io.dev.borrow().written, [(0x45, 0x35, 0)]);

        // A temperature that is not new is not shown.
        let io = with_sample();
        io.dev.borrow_mut().chips[3].1[0x1e] = 3;
        assert_eq!(head_bus::probe_head(&io, None).1.to_string(), SEEN.replace("31.0 C", "not ready"));

        // No LED, as its chip did not answer: the IMU is read all the same.
        let io = with_sample();
        let (led, imu, ids, _) = head_bus::probe_head(&io, None);
        assert_eq!((led.is_some(), imu.to_string().as_str()), (true, SEEN));
        assert_eq!(ids, HeadIds { aw21009: Ok(0x12), distance_sensor: Ok(true) });
        assert_eq!(asked(&io), std::collections::BTreeSet::from([0x20, 0x6a]));

        // Another ID is shown and not written to, and no chip is no failure of the bus.
        for (gone, line) in [(vec![0x29], "aw21009=Ok(0x33) distance_0x29=false"), (vec![0x20, 0x29], "aw21009=Err(Nak) distance_0x29=false")] {
            let io = with_sample();
            io.dev.borrow_mut().chips[1].1[0x70] = 0x33;
            io.dev.borrow_mut().gone = gone;
            assert_eq!(head_bus::probe_head(&io, None).2.to_string(), line);
            assert!(io.dev.borrow().written.iter().all(|w| w.0 == 0x6a), "{line}");
        }

        // No chip, another chip, and one without a sample. The LED blinks on after each.
        for (case, line) in [(0, "no sample, addr=0x6a: Bus(Nak)"), (1, "none, who_am_i=0x6c addr=0x6a, not written to"), (2, "no sample, addr=0x6a: NoSample")] {
            let io = with_sample();
            let led = Aw2023::start(&io).unwrap();
            {
                let mut dev = io.dev.borrow_mut();
                match case { 0 => dev.gone = vec![0x6a], 1 => dev.chips[3].1[0x0f] = 0x6c, _ => dev.chips[3].1[0x1e] = 1 }
                dev.written.clear();
            }
            let (led, imu, ids, _) = head_bus::probe_head(&io, Some(led));
            assert_eq!((imu.to_string().as_str(), ids.aw21009), (line, Ok(0x12)));
            if case < 2 { assert!(io.dev.borrow().written.iter().all(|w| w.0 == 0x20), "{line}"); }
            io.dev.borrow_mut().written.clear();
            led.unwrap().beat(u64::MAX / 2).unwrap();
            assert_eq!(io.dev.borrow().written, [(0x45, 0x35, 0)], "{line}");
        }

        // A bus that cannot be opened.
        let io = with_sample();
        io.set(HEAD + i2c::CON, 5 << 16);
        let (led, imu, ids, glow) = head_bus::probe_head(&io, None);
        assert_eq!(glow.to_string(), "err(NoDevice)");
        assert_eq!((led.is_none(), imu.to_string().as_str()), (true, "no sample, addr=0x6a: Bus(NoDevice)"));
        assert_eq!(ids.to_string(), "aw21009=Err(NoDevice) distance_0x29=Err(NoDevice)");
        assert_eq!(io.dev.borrow().written, []);
    }

    #[test]
    fn the_face_glows_during_a_trial_and_is_dark_after_it() {
        // With and without the heartbeat, which has nothing to do with it.
        for blinks in [true, false] {
            let io = head(&[0x45, 0x20, 0x6a]);
            let led = blinks.then(|| Aw2023::start(&io).unwrap());
            io.dev.borrow_mut().written.clear();
            let (bus, _, _, glow) = head_bus::probe_head(&io, led);
            let mut bus = bus.unwrap();
            assert_eq!(glow.0, Ok(()));
            let take = || std::mem::take(&mut io.dev.borrow_mut().written).into_iter().filter(|w| w.0 == 0x20).map(|w| (w.1, w.2)).collect::<Vec<_>>();
            let written = take();
            assert_eq!(written[..3], [(0x70, 0), (0x20, 1), (0x58, 0x20)], "limited to 5 mA while dark");
            assert_eq!(written[written.len() - 3..], [(0x45, 0), (0x2b, 0x40), (0x45, 0)], "channel 6 alone, at a quarter of that");
            assert_eq!(bus.darken_face(), Some(Ok(())));
            assert_eq!(take(), [(0x2b, 0), (0x45, 0)]);
            assert!(io.dev.borrow().chips[1].1[0x21..=0x32].iter().all(|&level| level == 0), "every channel is dark");
            assert_eq!((bus.darken_face(), take()), (Some(Ok(())), vec![]), "nothing left to do");
        }
        // Another chip, and none: nothing is written there, and the heartbeat goes on.
        for (id, gone, text) in [(0x33, vec![], "err(NoDevice)"), (0x12, vec![0x20], "err(Nak)")] {
            let io = head(&[0x45, 0x20, 0x6a]);
            let led = Aw2023::start(&io).unwrap();
            io.dev.borrow_mut().chips[1].1[0x70] = id;
            (io.dev.borrow_mut().gone, io.dev.borrow_mut().written) = (gone, vec![]);
            let (bus, _, _, glow) = head_bus::probe_head(&io, Some(led));
            let mut bus = bus.unwrap();
            assert_eq!((glow.to_string().as_str(), bus.darken_face()), (text, None));
            assert!(io.dev.borrow().written.iter().all(|w| w.0 != 0x20), "{text}");
            bus.beat(u64::MAX / 2).unwrap();
            assert_eq!(io.dev.borrow().written.last(), Some(&(0x45, 0x35, 0)));
        }
        // One that is gone at the end costs a moment, and the reset goes ahead.
        let io = head(&[0x45, 0x20, 0x6a]);
        let mut bus = head_bus::probe_head(&io, None).0.unwrap();
        io.dev.borrow_mut().gone = vec![0x20];
        let before = io.now_us();
        assert_eq!((bus.darken_face(), bus.darken_face()), (Some(Err(SocError::Nak)), None));
        assert!(io.now_us() - before < 5_000);
    }

    #[test]
    fn missing_and_other_chips_are_not_written_to() {
        let io = head(&[0x29]);
        let (mut bus, found) = HeadBus::start(&io, None).unwrap();
        assert_eq!(found, Head { green_led: false, face_leds: Err(SocError::Nak),
            imu: Err(ImuError::Bus(SocError::Nak)), distance_sensor: true });
        assert_eq!((bus.read_imu(0), bus.set_camera_light(true)), (None, Err(SocError::NoDevice)));
        bus.beat(u64::MAX / 2).unwrap();
        assert_eq!(io.dev.borrow().written, []);

        let io = head(&[0x45, 0x20, 0x6a]);
        for (chip, at) in [(0, 0x00), (1, 0x70), (2, 0x0f)] { io.dev.borrow_mut().chips[chip].1[at] = 0x33; }
        let (_, found) = HeadBus::start(&io, None).unwrap();
        assert_eq!((found.face_leds, found.imu), (Err(SocError::NoDevice), Err(ImuError::WrongChipId(0x33))));
        assert_eq!(io.dev.borrow().written, [], "an unknown chip");
    }

    #[test]
    fn a_chip_that_fails_is_left_alone_and_the_others_go_on() {
        let io = head(&[0x45, 0x20, 0x6a]);
        let (mut bus, _) = HeadBus::start(&io, Aw2023::start(&io).ok()).unwrap();
        io.dev.borrow_mut().gone = vec![0x20, 0x6a];
        assert_eq!((bus.set_camera_light(true), bus.set_camera_light(true)), (Err(SocError::Nak), Err(SocError::NoDevice)));
        for _ in 0..head_bus::IMU_FAULTS { assert_eq!(bus.read_imu(0), None); }
        io.clear_writes();
        assert_eq!((bus.read_imu(0), io.writes()), (None, vec![]), "given up");
        io.dev.borrow_mut().written.clear();
        // The servo loop could not start after all: the boot core blinks on.
        let (mut bus, mut led) = bus.into_heartbeat().unwrap().into_parts();
        for beat in 0..2 { led.beat(&mut bus, u64::MAX / 2 + beat * microduck::HALF_PERIOD_NS).unwrap(); }
        assert_eq!(io.dev.borrow().written, [(0x45, 0x35, 0xff), (0x45, 0x35, 0)]);

        // A headlight that does not go dark is left alone as well.
        let io = head(&[0x45, 0x20, 0x6a]);
        let blinking = Aw2023::start(&io).ok();
        io.dev.borrow_mut().gone = vec![0x45];
        let (bus, found) = HeadBus::start(&io, blinking).unwrap();
        assert_eq!(found, Head { green_led: false, face_leds: Ok(()), imu: Ok(()), distance_sensor: false });
        assert!(bus.into_heartbeat().is_none());
    }

    #[test]
    fn a_heartbeat_that_failed_is_not_tried_again() {
        // At the boot, and at a later blink. The chip would answer again by now.
        for late in [false, true] {
            let io = head(&[0x45, 0x20, 0x6a]);
            if !late { io.dev.borrow_mut().gone = vec![0x45]; }
            let led = Aw2023::start(&io).ok();
            assert_eq!(led.is_some(), late);
            // The version bits, which the real controller keeps over a write.
            io.set(HEAD + i2c::CON, 3 << 16);
            let mut boot = head_bus::probe_head(&io, led).0.unwrap();
            io.dev.borrow_mut().gone = vec![0x45];
            assert_eq!(boot.beat(u64::MAX / 2), if late { Err(SocError::Nak) } else { Ok(()) });
            io.dev.borrow_mut().gone.clear();
            io.dev.borrow_mut().written.clear();
            assert_eq!((boot.beat(u64::MAX), io.dev.borrow().written.len()), (Ok(()), 0), "nothing more is sent");
            let led = boot.into_heartbeat();
            assert!(led.is_none());
            // The version bits, which the real controller keeps over a write.
            io.set(HEAD + i2c::CON, 3 << 16);
            io.clear_writes();
            let (mut bus, found) = HeadBus::start(&io, led).unwrap();
            assert_eq!(found, Head { green_led: false, face_leds: Ok(()), imu: Ok(()), distance_sensor: false });
            bus.beat(u64::MAX).unwrap();
            assert!(io.dev.borrow().written.iter().all(|w| w.0 != 0x45));
            assert!(io.writes_to(HEAD + i2c::MRXADDR).iter().all(|a| (a >> 1) as u8 & 0x7f != 0x45), "nor read");
            assert!(bus.into_heartbeat().is_none());
        }
    }

    // --- the MicroDuck's servo loop ---

    /// Fifteen made-up servo IDs. The robot's are not known.
    const IDS: [u8; 15] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

    /// XL330s on a wire. Checks every packet: none may write to more than one device.
    pub(super) struct Servos {
        ids: Vec<u8>,
        pub(super) tables: Vec<[u8; 256]>,
        rx: std::collections::VecDeque<u8>,
        /// Servos that no longer answer or obey.
        pub(super) dead: Vec<u8>,
        /// ID, instruction and parameters of every packet.
        sent: Vec<(u8, u8, Vec<u8>)>,
        /// The error byte that every servo answers this instruction at this address with, 0 for a
        /// Ping. `None`: no answer.
        odd: Vec<((u8, usize), Option<u8>)>,
    }

    impl Servos {
        fn new() -> Self { Self::with_ids(&IDS) }

        pub(super) fn with_ids(ids: &[u8]) -> Self {
            let tables = ids.iter().map(|&id| {
                let mut t = [0; 256];
                // Torque left on by whoever ran before.
                (t[0], t[1], t[11], t[12], t[63], t[64], t[146]) = (0xb0, 4, 3, 255, 53, 1, 30 + id);
                t[48..50].copy_from_slice(&4095u16.to_le_bytes());
                t[132..136].copy_from_slice(&(2000 + i32::from(id)).to_le_bytes());
                t
            }).collect();
            Self { ids: ids.to_vec(), tables, rx: Default::default(), dead: vec![], sent: vec![], odd: vec![] }
        }

        fn reply(&mut self, id: u8, status: u8, data: &[u8]) {
            let mut packet = vec![0xff, 0xff, 0xfd, 0, id, data.len() as u8 + 4, 0, 0x55, status];
            packet.extend(data);
            packet.extend(dxl2::crc::crc16(0, &packet).to_le_bytes());
            self.rx.extend(packet);
        }

        /// A hardware error that turns servo `i` off.
        fn shut_down(&mut self, i: usize) { (self.tables[i][64], self.tables[i][70]) = (0, 0x20); }

        fn goals_sent(&self) -> usize { self.sent.iter().filter(|(_, i, p)| *i == 3 && p[0] == 116).count() }

        pub(super) fn torque(&self) -> Vec<u8> { self.tables.iter().map(|t| t[64]).collect() }
    }

    /// The loop's end of the wire. A test keeps the servos.
    pub(super) struct ServoLine<'a>(pub(super) &'a std::cell::RefCell<Servos>);

    impl HalfDuplexSerial for ServoLine<'_> {
        type Error = ();
        fn write_all(&mut self, bytes: &[u8]) -> Result<(), ()> {
            let mut line = self.0.borrow_mut();
            let (id, instruction, params) = (bytes[4], bytes[7], bytes[8..bytes.len() - 2].to_vec());
            // Ping, Read and Write to one device, or the two Sync Reads.
            assert!(matches!((id, instruction), (0..=252, 1..=3) | (0xfe, 0x82 | 0x8a)), "instruction {instruction:#x} to {id:#x}");
            line.sent.push((id, instruction, params.clone()));
            let word = |at: usize| usize::from(params[at]) | usize::from(params[at + 1]) << 8;
            let ids = if id == 0xfe { params[4..].to_vec() } else { vec![id] };
            for id in ids {
                let Some(i) = line.ids.iter().position(|&known| known == id && !line.dead.contains(&id)) else { continue };
                let at = if instruction == 1 { 0 } else { word(0) };
                let odd = line.odd.iter().find(|(what, _)| *what == (instruction, at)).map(|(_, status)| *status);
                let Some(status) = odd.unwrap_or(Some(0)) else { continue };
                let data = match instruction {
                    _ if status & 0x7f != 0 => vec![],
                    1 => vec![0xb0, 4, 46],
                    3 => {
                        line.tables[i][word(0)..word(0) + params.len() - 2].copy_from_slice(&params[2..]);
                        vec![]
                    }
                    _ => line.tables[i][word(0)..word(0) + word(2)].to_vec(),
                };
                let alert = u8::from(line.tables[i][70] != 0) << 7;
                line.reply(id, status | alert, &data);
            }
            Ok(())
        }
        fn read_byte_timeout(&mut self, _: u32) -> Result<Option<u8>, ()> { Ok(self.0.borrow_mut().rx.pop_front()) }
        fn flush_rx(&mut self) -> Result<(), ()> { self.0.borrow_mut().rx.clear(); Ok(()) }
    }

    fn joints() -> Vec<Joint> { IDS.iter().map(|&id| Joint { id, min: 1000, max: 3000 }).collect() }

    /// The loop with a clock that moves one period per tick.
    struct Rig<'a, P: Motion> {
        line: &'a std::cell::RefCell<Servos>,
        servo: RtServo<ServoLine<'a>, P>,
        now: u64,
        senses: Senses,
    }

    impl<'a, P: Motion> Rig<'a, P> {
        fn new(line: &'a std::cell::RefCell<Servos>, motion: P, on_trial: bool) -> Self {
            let servo = RtServo::new(ServoLine(line), rt_servo::Config::new(&joints()).unwrap(), motion, on_trial);
            Self { line, servo, now: 0, senses: Senses { soc_temp_mc: Some(50_000), ..Default::default() } }
        }

        fn tick(&mut self, command: Option<RtCommand>) -> RtTelemetry {
            self.now += PERIOD_NS;
            let command = command.map(|c| RtCommand { published_ns: self.now, ..c });
            self.receive(Received { command, estop: false })
        }

        fn receive(&mut self, received: Received) -> RtTelemetry {
            self.servo.tick(self.now, received, self.senses);
            *self.servo.telemetry()
        }

        /// A command that clears the stop seen last.
        fn clear(&self) -> RtCommand { RtCommand { clear_stop: self.servo.telemetry().stop_gen, ..OFF } }

        fn armed(line: &'a std::cell::RefCell<Servos>, motion: P) -> Self {
            let mut rig = Self::new(line, motion, false);
            for _ in 0..40 { rig.tick(Some(ON)); }
            assert_eq!((rig.servo.telemetry().state, line.borrow().torque()), (State::Armed, vec![1; 15]));
            assert!(!rig.servo.telemetry().torque_off);
            rig
        }

        fn assert_stopped(&self, reason: StopReason) {
            let seen = self.servo.telemetry();
            assert_eq!((seen.state, seen.stop, seen.torque_off), (State::Disarmed, Some(reason), true));
            assert_eq!(self.line.borrow().torque(), [0; 15]);
        }
    }

    const ON: RtCommand = RtCommand { motion: [0.0; 3], skill: 0, torque: true, estop: false, clear_stop: 0, camera_light: false, published_ns: 0 };
    const OFF: RtCommand = RtCommand { torque: false, ..ON };

    #[test]
    fn ticks_stay_on_their_grid_and_missed_ones_are_dropped() {
        const T: u64 = PERIOD_NS;
        let mut c = Cadence::new(1_000);
        let mut run = |due: u64, late: u64, work: u64| {
            assert_eq!(c.next_ns, 1_000 + due * T);
            c.begin(c.next_ns + late);
            c.end(1_000 + due * T + late + work);
            (c.jitter_us, c.max_jitter_us, c.overruns)
        };
        assert_eq!(run(1, 0, 5 * MS), (0, 0, 0));
        assert_eq!(run(2, 40_000, 5 * MS), (40, 40, 0));
        assert_eq!(run(3, 7_000, 5 * MS), (7, 40, 0), "a late tick does not move the next");
        assert_eq!(run(4, 0, 20 * MS), (0, 40, 1), "work past the next deadline");
        // The fifth was missed meanwhile, and nothing makes up for it. Three and a half periods
        // late: three deadlines are gone, and one tick runs, not four.
        assert_eq!(run(6, 70 * MS, MS), (70_000, 70_000, 4));
        assert_eq!(run(10, 0, 50 * MS), (0, 70_000, 6), "work past two deadlines");
        assert_eq!(run(13, 0, MS), (0, 70_000, 6));
    }

    #[test]
    fn deadlines_go_on_where_the_clock_wraps() {
        let start = u64::MAX - PERIOD_NS / 2;
        let mut c = Cadence::new(start);
        assert!(!c.is_due(start) && !c.is_due(u64::MAX) && c.is_due(c.next_ns));
        assert_eq!(c.next_ns, PERIOD_NS / 2 - 1);
        c.begin(c.next_ns);
        c.end(c.next_ns + PERIOD_NS);
        assert_eq!((c.next_ns, c.overruns, c.jitter_us), (PERIOD_NS / 2 - 1 + 3 * PERIOD_NS, 2, 0));
        let mut c = Cadence::new(u64::MAX - 5 * PERIOD_NS);
        c.begin(u64::MAX - PERIOD_NS);
        c.end(u64::MAX);
        assert_eq!((c.next_ns, c.overruns), (PERIOD_NS - 1, 4));
    }

    #[test]
    fn the_watchdog_is_fed_while_the_loop_runs() {
        let heartbeat = Heartbeat::new();
        assert!(heartbeat.may_feed(u64::MAX), "without the loop nothing changes");
        heartbeat.beat(5);
        assert!(heartbeat.may_feed(4 + Heartbeat::STALE_NS) && heartbeat.may_feed(0));
        assert!(!heartbeat.may_feed(5 + Heartbeat::STALE_NS));
        heartbeat.beat(6 + Heartbeat::STALE_NS);
        assert!(heartbeat.may_feed(5 + 2 * Heartbeat::STALE_NS));
        assert_eq!(heartbeat.seq(), 2);
        heartbeat.cancel();
        assert!(heartbeat.may_feed(u64::MAX));
    }

    #[test]
    fn a_mailbox_keeps_the_newest_value_whole() {
        let mut shared = Mailbox::<8>::new();
        let (mut tx, mut rx) = shared.split();
        assert_eq!(rx.take(), None);
        tx.publish(&[1; 8]);
        tx.publish(&[2; 8]);
        assert_eq!((rx.take(), rx.take()), (Some([2; 8]), None));
        std::thread::scope(|scope| {
            scope.spawn(move || for n in 3..=20_000 { tx.publish(&[n; 8]); });
            let mut last = 2;
            while last < 20_000 {
                let Some(words) = rx.take() else { std::hint::spin_loop(); continue };
                assert!(words[0] > last && words == [words[0]; 8], "{words:?} after {last}");
                last = words[0];
            }
        });
    }

    #[test]
    fn commands_and_telemetry_survive_their_mailboxes() {
        let command = RtCommand { motion: [0.25, -1.5, 3.0], skill: 0xabcd, torque: true, estop: true, clear_stop: 0xfedc_ba98, camera_light: true,
            published_ns: 0x0123_4567_89ab_cdef };
        for c in [command, RtCommand::default(), RtCommand { estop: false, ..command }] { assert_eq!(RtCommand::from_words(c.to_words()), c); }
        let mut seen = RtTelemetry { ticks: 1, jitter_us: 2, max_jitter_us: 3, overruns: 4, state: State::Arming, stop: Some(StopReason::ArmingFailed), stop_gen: 0x8000_0001,
            torque_off: true, button_pressed: true, short_presses: 0xffff, long_presses: 5, soc_temp_mc: Some(-7), servo_count: 16,
            head_imu: Some(head_bus::ImuSample { rotation: [0.5, -0.5, 0.25, 1.0], gyro: [1.0, 2.0, -3.0] }), ..Default::default() };
        for (i, s) in seen.servos.iter_mut().enumerate() {
            *s = rt_servo::ServoState { position: -(i as i32), temp_c: 200, hardware_error: 0x3d, faults: 0xfff0 + i as u16 };
        }
        for t in [seen, RtTelemetry::default(), RtTelemetry { stop: Some(StopReason::ServoError), state: State::Armed, head_imu: None, ..seen }] {
            assert_eq!(RtTelemetry::from_words(&t.to_words()), t);
        }
    }

    #[test]
    fn servo_lists_are_checked() {
        let ok = Joint { id: 1, min: 0, max: 4095 };
        assert!(rt_servo::Config::new(&[ok, Joint { id: 252, ..ok }]).is_some());
        for bad in [vec![], vec![ok, ok], vec![Joint { id: 253, ..ok }], vec![Joint { id: 254, ..ok }], vec![Joint { min: 5, max: 4, ..ok }],
            vec![Joint { min: -1, ..ok }], vec![Joint { max: 4096, ..ok }], (0..17).map(|id| Joint { id, ..ok }).collect()] {
            assert!(rt_servo::Config::new(&bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn the_loop_starts_with_torque_off_and_keeps_it_off() {
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::new(&line, HoldPose, false);
        assert_eq!(rig.tick(None).state, State::Disarmed);
        assert_eq!(line.borrow().torque(), [0; 15], "even if it was left on");
        for n in 0..50 { rig.tick((n % 5 == 0).then_some(OFF)); }
        let seen = rig.tick(None);
        assert_eq!((seen.state, seen.stop, seen.torque_off, seen.servo_count), (State::Disarmed, None, true, 15), "silence is no fault with torque off");
        assert_eq!((seen.servos[4].position, seen.servos[4].temp_c), (2005, 35));
        assert!(line.borrow().sent.iter().all(|(_, instruction, p)| *instruction != 3 || p == &[64, 0, 0]), "only torque off is written");
    }

    #[test]
    fn a_boot_trial_never_sends_a_packet() {
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::new(&line, HoldPose, true);
        for _ in 0..100 { assert_eq!(rig.tick(Some(ON)).state, State::Disarmed); }
        rig.senses.button_down = true;
        for _ in 0..5 { rig.tick(Some(ON)); }
        assert_eq!(rig.tick(Some(RtCommand { estop: true, ..ON })).stop, Some(StopReason::Button));
        assert!(line.borrow().sent.is_empty());
    }

    #[test]
    fn torque_comes_on_servo_by_servo_where_each_one_stands() {
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::new(&line, HoldPose, false);
        rig.tick(None);
        line.borrow_mut().sent.clear();
        let mut on = 0;
        for _ in 0..31 {
            assert!(!rig.tick(Some(ON)).torque_off, "from the first tick of arming on");
            let torque: usize = line.borrow().torque().iter().map(|&t| usize::from(t)).sum();
            assert!(torque == on || torque == on + 1);
            on = torque;
        }
        assert_eq!((rig.servo.telemetry().state, on), (State::Armed, 15));
        let line = line.borrow();
        let first_goal = line.sent.iter().position(|(_, i, p)| *i == 3 && p[0] == 116).unwrap();
        let last_check = line.sent.iter().rposition(|(_, i, p)| *i == 2 && p[..2] == [10, 0]).unwrap();
        assert!(last_check < first_goal, "every servo is checked before one gets a goal");
        for (t, id) in line.tables.iter().zip(IDS) {
            assert_eq!(t[116..120], (2000 + i32::from(id)).to_le_bytes(), "no jump");
            assert_eq!((t[98], u16::from_le_bytes([t[100], t[101]])), (5, 200), "its own watchdog and a low PWM");
        }
    }

    #[test]
    fn a_servo_that_is_not_as_expected_keeps_all_torque_off() {
        // Velocity mode, torque on by goal, a second ID, a place outside its range, none at all, position
        // limits inside the joint's range, a Return Delay, a Shutdown mask without overload, position
        // limits outside a turn.
        let faults: [fn(&mut Servos); 12] = [|s| s.tables[14][11] = 1, |s| s.tables[14][10] = 8, |s| s.tables[14][12] = 3,
            |s| s.tables[14][132..136].copy_from_slice(&3001i32.to_le_bytes()), |s| s.dead.push(15),
            |s| s.tables[14][48..50].copy_from_slice(&2999u16.to_le_bytes()), |s| s.tables[14][52..54].copy_from_slice(&1001u16.to_le_bytes()),
            |s| s.tables[14][9] = 250, |s| s.tables[14][63] = 0x15, |s| s.tables[14][48..52].copy_from_slice(&4096i32.to_le_bytes()),
            |s| s.tables[14][48..52].copy_from_slice(&i32::MAX.to_le_bytes()), |s| s.tables[14][52..56].copy_from_slice(&(-1i32).to_le_bytes())];
        for (n, fault) in faults.into_iter().enumerate() {
            let line = std::cell::RefCell::new(Servos::new());
            let mut rig = Rig::new(&line, HoldPose, false);
            rig.tick(None);
            fault(&mut line.borrow_mut());
            for _ in 0..40 { rig.tick(Some(ON)); }
            let seen = *rig.servo.telemetry();
            assert_eq!((seen.state, seen.stop), (State::Disarmed, Some(StopReason::ArmingFailed)), "fault {n}");
            assert_eq!(line.borrow().torque(), [0; 15], "fault {n}");
            assert!(seen.servos[14].faults > 0, "it names the servo");
            assert_eq!(line.borrow().goals_sent(), if n == 3 { 14 } else { 0 }, "fault {n}");
        }
        for (goal_pwm, state) in [(0, State::Disarmed), (886, State::Disarmed), (885, State::Armed)] {
            let line = std::cell::RefCell::new(Servos::new());
            let mut rig = Rig::new(&line, HoldPose, false);
            let mut config = rt_servo::Config::new(&joints()).unwrap();
            config.goal_pwm = goal_pwm;
            rig.servo = RtServo::new(ServoLine(&line), config, HoldPose, false);
            for _ in 0..40 { rig.tick(Some(ON)); }
            assert_eq!(rig.servo.telemetry().state, state, "PWM {goal_pwm}");
        }
    }

    #[test]
    fn a_servo_with_a_hardware_error_stops_all_of_them() {
        // Seen by the alert in its next reply, before any other servo gets a goal.
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        line.borrow_mut().shut_down(9);
        let goals = line.borrow().goals_sent();
        rig.tick(Some(ON));
        rig.assert_stopped(StopReason::ServoError);
        assert_eq!(line.borrow().goals_sent(), goals);
        for _ in 0..15 { rig.tick(Some(OFF)); }
        assert_eq!(rig.servo.telemetry().servos[9].hardware_error, 0x20, "it names the servo");
        // It keeps the robot from arming until it was restarted.
        assert_eq!(rig.tick(Some(rig.clear())).stop, None);
        for _ in 0..3 { rig.tick(Some(ON)); }
        rig.assert_stopped(StopReason::ServoError);

        // While the others are still being turned on.
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::new(&line, HoldPose, false);
        while line.borrow().goals_sent() < 5 { rig.tick(Some(ON)); }
        line.borrow_mut().shut_down(2);
        rig.tick(Some(ON));
        rig.assert_stopped(StopReason::ServoError);
        assert_eq!(line.borrow().goals_sent(), 5);

        // In the middle of a round of goals.
        struct Overload<'a>(&'a std::cell::RefCell<Servos>, std::rc::Rc<std::cell::Cell<bool>>);
        impl Motion for Overload<'_> {
            fn step(&mut self, _: &RtCommand, _: &RtTelemetry, _: &mut [i32]) { if self.1.get() { self.0.borrow_mut().shut_down(3); } }
        }
        let line = std::cell::RefCell::new(Servos::new());
        let overload = std::rc::Rc::new(std::cell::Cell::new(false));
        let mut rig = Rig::armed(&line, Overload(&line, overload.clone()));
        overload.set(true);
        let goals = line.borrow().goals_sent();
        rig.tick(Some(ON));
        rig.assert_stopped(StopReason::ServoError);
        assert_eq!(line.borrow().goals_sent(), goals + 4, "none after the one that failed");
    }

    #[test]
    fn an_alert_in_any_reply_stops_arming_at_once() {
        // Every request of arming, and how many goals went out by then.
        for (what, goals) in [((1, 0), 0), ((2, 9), 0), ((2, 48), 0), ((2, 63), 0), ((2, 64), 0), ((2, 10), 0), ((0x82, 132), 0), ((2, 146), 0),
            ((2, 70), 0), ((3, 98), 0), ((2, 132), 0), ((3, 100), 0), ((3, 116), 1), ((3, 64), 1)] {
            // Alone, and along with a refused access.
            for status in [0x80, 0x87] {
                let line = std::cell::RefCell::new(Servos::new());
                let mut rig = Rig::new(&line, HoldPose, false);
                rig.tick(None);
                line.borrow_mut().odd = vec![(what, Some(status))];
                for _ in 0..40 { rig.tick(Some(ON)); }
                let seen = *rig.servo.telemetry();
                assert_eq!((seen.state, seen.stop), (State::Disarmed, Some(StopReason::ServoError)), "{what:?} {status:#x}");
                assert_eq!((line.borrow().goals_sent(), line.borrow().torque()), (goals, vec![0; 15]), "{what:?} {status:#x}");
                let turned_on = line.borrow().sent.iter().any(|(_, i, p)| *i == 3 && p == &[64, 0, 1]);
                assert_eq!(turned_on, what == (3, 64), "{what:?} {status:#x}");
            }
        }
    }

    #[test]
    fn no_torque_comes_on_while_a_health_read_fails() {
        for at in [146, 70] {
            let line = std::cell::RefCell::new(Servos::new());
            let mut rig = Rig::new(&line, HoldPose, false);
            rig.tick(None);
            line.borrow_mut().odd = vec![((2, at), None)];
            for _ in 0..40 { rig.tick(Some(ON)); }
            rig.assert_stopped(StopReason::ArmingFailed);
            assert_eq!(line.borrow().goals_sent(), 0, "register {at}");
        }
    }

    #[test]
    fn an_alert_counts_even_if_the_rest_fails() {
        // A temperature with an alert, then no Hardware Error. A refused read or goal with an alert.
        for (odd, goals) in [(vec![((2, 146), Some(0x80)), ((2, 70), None)], 0), (vec![((2, 146), Some(0x87))], 0),
            (vec![((0x82, 132), Some(0x87))], 0), (vec![((3, 116), Some(0x87))], 1)] {
            let line = std::cell::RefCell::new(Servos::new());
            let mut rig = Rig::armed(&line, HoldPose);
            let before = line.borrow().goals_sent();
            line.borrow_mut().odd = odd.clone();
            rig.tick(Some(ON));
            rig.assert_stopped(StopReason::ServoError);
            assert_eq!(line.borrow().goals_sent(), before + goals, "{odd:?}");
        }
        // Refused without one, it is a fault like others.
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        line.borrow_mut().odd = vec![((3, 116), Some(0x07))];
        for _ in 0..4 { assert_eq!(rig.tick(Some(ON)).state, State::Armed); }
        rig.tick(Some(ON));
        rig.assert_stopped(StopReason::BusFaults);
    }

    #[test]
    fn only_a_stop_that_was_seen_can_be_cleared() {
        let mut commands = CommandLine::default();
        let (mut tx, mut rx) = commands.split();
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        // First while armed, then with that stop still latched.
        for old_gen in [0, 1] {
            assert_eq!(rig.servo.telemetry().stop_gen, old_gen);
            // Core 1 finds the mailbox empty, core 0 sends both, and core 1 then reads the count.
            tx.send(&RtCommand { estop: true, ..ON }, rig.now);
            tx.send(&RtCommand { clear_stop: old_gen, ..OFF }, rig.now);
            let Received { command, estop } = rx.take();
            assert_eq!(rig.receive(Received { command: None, estop }).stop_gen, old_gen + 1);
            rig.receive(Received { command, estop: false });
            rig.assert_stopped(StopReason::Commanded);
        }
        tx.send(&rig.clear(), rig.now);
        assert_eq!(rig.receive(rx.take()).stop, None);
        // The same command again does not clear the next stop.
        let old = RtCommand { clear_stop: 2, ..OFF };
        rig.tick(Some(RtCommand { estop: true, ..OFF }));
        assert_eq!((rig.tick(Some(old)).stop, rig.servo.telemetry().stop_gen), (Some(StopReason::Commanded), 3));
        // Nor does one sent before the button was pressed.
        let old = rig.clear();
        rig.senses.button_down = true;
        for _ in 0..3 { rig.tick(Some(OFF)); }
        rig.senses.button_down = false;
        for _ in 0..3 { assert_eq!(rig.tick(Some(old)).stop, Some(StopReason::Commanded)); }
        assert_eq!(rig.tick(Some(rig.clear())).stop, None);
        // An overheat while the button is already held also advances stop_gen.
        rig.senses.button_down = true;
        for _ in 0..3 { rig.tick(Some(OFF)); }
        let button_gen = rig.servo.telemetry().stop_gen;
        let stale_clear = RtCommand { clear_stop: button_gen, ..OFF };
        rig.senses.soc_temp_mc = Some(115_000);
        rig.tick(Some(OFF));
        assert_eq!(rig.servo.telemetry().stop_gen, button_gen + 1);
        rig.senses.soc_temp_mc = Some(104_000);
        rig.tick(Some(OFF));
        rig.senses.button_down = false;
        for _ in 0..3 { rig.tick(Some(OFF)); }
        assert_eq!(rig.tick(Some(stale_clear)).stop, Some(StopReason::Button));
        assert_eq!(rig.tick(Some(rig.clear())).stop, None);
    }

    #[test]
    fn no_later_command_hides_a_stop() {
        let mut commands = CommandLine::default();
        let (mut tx, mut rx) = commands.split();
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        // Within one tick: a stop, a wish to clear it, and torque again.
        rig.now += PERIOD_NS;
        for command in [RtCommand { estop: true, ..ON }, RtCommand { clear_stop: 1, ..OFF }, RtCommand { clear_stop: 1, ..ON }] { tx.send(&command, rig.now); }
        let received = rx.take();
        assert_eq!(received, Received { command: Some(RtCommand { clear_stop: 1, published_ns: rig.now, ..ON }), estop: true });
        rig.receive(received);
        rig.assert_stopped(StopReason::Commanded);
        assert_eq!(rx.take(), Received::default(), "each stop comes once");
        // Nor may a clear that came along with a stop end an older one.
        tx.send(&RtCommand { estop: true, ..OFF }, rig.now);
        tx.send(&rig.clear(), rig.now);
        rig.receive(rx.take());
        rig.assert_stopped(StopReason::Commanded);
        // One sent after the stop was seen does.
        tx.send(&rig.clear(), rig.now);
        assert_eq!(rig.receive(rx.take()).stop, None);
        // With torque off it counts as well.
        tx.send(&RtCommand { estop: true, ..OFF }, rig.now);
        tx.send(&RtCommand { torque: true, ..rig.clear() }, rig.now);
        rig.receive(rx.take());
        rig.assert_stopped(StopReason::Commanded);
    }

    #[test]
    fn a_command_that_comes_too_late_stops_the_robot() {
        // The next tick itself is late, and brings a new command.
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        rig.now += rt_servo::DEADMAN_NS - PERIOD_NS - 1;
        assert_eq!(rig.tick(Some(ON)).state, State::Armed);
        rig.now += rt_servo::DEADMAN_NS - PERIOD_NS;
        rig.tick(Some(ON));
        rig.assert_stopped(StopReason::Deadman);

        // What counts is when a command was sent, not when it was taken.
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        let sent = rig.now;
        for _ in 0..12 {
            rig.now += PERIOD_NS;
            assert_eq!(rig.receive(Received { command: Some(RtCommand { published_ns: sent, ..ON }), estop: false }).state, State::Armed);
        }
        rig.now += PERIOD_NS;
        rig.receive(Received { command: Some(RtCommand { published_ns: sent, ..ON }), estop: false });
        rig.assert_stopped(StopReason::Deadman);

        // A time to come does not hold it off.
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        rig.receive(Received { command: Some(RtCommand { published_ns: rig.now + 10 * rt_servo::DEADMAN_NS, ..ON }), estop: false });
        for _ in 0..12 { assert_eq!(rig.tick(None).state, State::Armed); }
        rig.tick(None);
        rig.assert_stopped(StopReason::Deadman);

        // Nor does a clock that wraps.
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::new(&line, HoldPose, false);
        rig.now = u64::MAX - 100 * MS - 40 * PERIOD_NS;
        for _ in 0..40 { rig.tick(Some(ON)); }
        assert_eq!((rig.now, rig.servo.telemetry().state), (u64::MAX - 100 * MS, State::Armed));
        for after in [200, 249] {
            rig.now = (u64::MAX - 100 * MS).wrapping_add(after * MS);
            assert_eq!(rig.receive(Received::default()).state, State::Armed, "{after} ms");
        }
        rig.now = (u64::MAX - 100 * MS).wrapping_add(250 * MS);
        rig.receive(Received::default());
        rig.assert_stopped(StopReason::Deadman);
    }

    #[test]
    fn every_reason_stops_the_servos_at_once_and_stays() {
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        rig.senses.button_down = true;
        assert_eq!(rig.tick(Some(ON)).state, State::Armed, "one sample may be a spike");
        rig.tick(Some(ON));
        rig.assert_stopped(StopReason::Button);
        // Held, it cannot be cleared. Nor while the command still wants torque.
        assert_eq!(rig.tick(Some(rig.clear())).stop, Some(StopReason::Button));
        rig.senses.button_down = false;
        rig.tick(Some(OFF));
        assert_eq!(rig.tick(Some(OFF)).short_presses, 1);
        assert_eq!(rig.tick(Some(RtCommand { torque: true, ..rig.clear() })).stop, Some(StopReason::Button));
        for wrong in [0, 2, u32::MAX] { assert_eq!(rig.tick(Some(RtCommand { clear_stop: wrong, ..OFF })).stop, Some(StopReason::Button), "{wrong}"); }
        let clear = rig.clear();
        assert_eq!((clear.clear_stop, rig.tick(Some(clear)).stop), (1, None));
        assert_eq!(rig.tick(Some(clear)).state, State::Disarmed);

        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        rig.senses.soc_temp_mc = Some(114_999);
        assert_eq!(rig.tick(Some(ON)).state, State::Armed);
        rig.senses.soc_temp_mc = Some(115_000);
        rig.tick(Some(ON));
        rig.assert_stopped(StopReason::Overheated);
        rig.senses.button_down = true;
        for _ in 0..5 { rig.tick(Some(ON)); }
        rig.assert_stopped(StopReason::Overheated);
        rig.senses.button_down = false;
        for _ in 0..5 { rig.tick(Some(OFF)); }
        // Only a temperature that was read and is low enough ends it, not a lost sensor.
        for (temp, stop) in [(None, Some(StopReason::Overheated)), (Some(105_000), Some(StopReason::Overheated)), (None, Some(StopReason::Overheated)),
            (Some(104_999), None)] {
            rig.senses.soc_temp_mc = temp;
            assert_eq!(rig.tick(Some(rig.clear())).stop, stop, "{temp:?}");
        }

        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        rig.tick(Some(RtCommand { estop: true, ..ON }));
        rig.assert_stopped(StopReason::Commanded);

        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        for _ in 0..12 { assert_eq!(rig.tick(None).state, State::Armed, "240 ms of silence"); }
        rig.tick(None);
        rig.assert_stopped(StopReason::Deadman);
        for _ in 0..40 { rig.tick(Some(ON)); }
        rig.assert_stopped(StopReason::Deadman);

        // Without a stop: torque is just not wanted any more.
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        assert_eq!((rig.tick(Some(OFF)).stop, line.borrow().torque()), (None, vec![0; 15]));
    }

    #[test]
    fn lost_replies_are_counted_and_a_lasting_fault_stops_the_robot() {
        let line = std::cell::RefCell::new(Servos::new());
        let mut rig = Rig::armed(&line, HoldPose);
        for _ in 0..3 {
            line.borrow_mut().dead = vec![7];
            for _ in 0..4 { assert_eq!(rig.tick(Some(ON)).state, State::Armed); }
            line.borrow_mut().dead.clear();
            assert_eq!(rig.tick(Some(ON)).state, State::Armed);
        }
        let faults = rig.servo.telemetry().servos.map(|s| s.faults);
        assert!(faults[6] >= 12);
        assert_eq!(faults[5], 0);
        line.borrow_mut().dead = vec![7];
        for _ in 0..4 { rig.tick(Some(ON)); }
        let goals = line.borrow().goals_sent();
        rig.tick(Some(ON));
        let seen = *rig.servo.telemetry();
        assert_eq!((seen.stop, seen.state, seen.torque_off), (Some(StopReason::BusFaults), State::Disarmed, false));
        assert_eq!(line.borrow().goals_sent(), goals, "no last round of goals");
        assert_eq!(line.borrow().torque().iter().sum::<u8>(), 1, "all that can be reached are off");
        assert_eq!(rig.tick(Some(rig.clear())).stop, Some(StopReason::BusFaults), "one is still on");
        // It is asked again until it confirms.
        line.borrow_mut().dead.clear();
        for _ in 0..60 { rig.tick(Some(OFF)); }
        rig.assert_stopped(StopReason::BusFaults);
    }

    #[test]
    fn goals_stay_in_range_and_bad_commands_mean_no_motion() {
        struct Wild(std::rc::Rc<std::cell::Cell<[f32; 3]>>);
        impl Motion for Wild {
            fn step(&mut self, command: &RtCommand, _: &RtTelemetry, goals: &mut [i32]) {
                self.0.set(command.motion);
                (goals[0], goals[1], goals[2]) = (i32::MAX, i32::MIN, 1500);
            }
        }
        let line = std::cell::RefCell::new(Servos::new());
        let motion = std::rc::Rc::new(std::cell::Cell::new([9.0; 3]));
        let mut rig = Rig::armed(&line, Wild(motion.clone()));
        rig.tick(Some(RtCommand { motion: [1.0, f32::NAN, 0.0], ..ON }));
        assert_eq!(motion.get(), [0.0; 3]);
        rig.tick(Some(RtCommand { motion: [1.0, 2.0, 0.5], ..ON }));
        assert_eq!(motion.get(), [1.0, 2.0, 0.5]);
        let goal = |i: usize| i32::from_le_bytes(line.borrow().tables[i][116..120].try_into().unwrap());
        assert_eq!([goal(0), goal(1), goal(2), goal(3)], [3000, 1000, 1500, 2004]);
    }

    #[test]
    fn a_whole_tick_runs_between_the_mailboxes() {
        struct Desk(std::rc::Rc<std::cell::Cell<bool>>);
        impl BoardIo for Desk {
            fn sense(&mut self, _: u64) -> Senses { Senses { button_down: false, soc_temp_mc: Some(42_000), head_imu: None } }
            fn set_camera_light(&mut self, on: bool) { self.0.set(on); }
        }
        let line = std::cell::RefCell::new(Servos::new());
        let (mut commands, mut telemetry) = (CommandLine::default(), Mailbox::new());
        let ((mut command, command_rx), (telemetry_tx, mut seen)) = (commands.split(), telemetry.split());
        let (light, heartbeat, now) = (std::rc::Rc::new(std::cell::Cell::new(false)), Heartbeat::new(), std::cell::Cell::new(0));
        let mut job = RtLoop { cadence: Cadence::new(0), servo: RtServo::new(ServoLine(&line), rt_servo::Config::new(&joints()).unwrap(), HoldPose, false),
            board: Desk(light.clone()), commands: command_rx, telemetry: telemetry_tx };
        for n in 0..35 {
            now.set(job.cadence.next_ns + 30_000);
            command.send(&RtCommand { camera_light: n >= 34, ..ON }, now.get());
            assert!(!light.get());
            job.tick(&heartbeat, || now.get());
        }
        let seen = RtTelemetry::from_words(&seen.take().unwrap());
        assert_eq!((seen.ticks, seen.state, seen.jitter_us, seen.overruns, seen.soc_temp_mc), (35, State::Armed, 30, 0, Some(42_000)));
        assert_eq!((heartbeat.seq(), light.get()), (35, true));
    }

    /// UART3 with a peer that hears every byte.
    #[derive(Default)]
    struct Wire3 { sent: Vec<u8>, incoming: std::collections::VecDeque<u8>, stuck: bool }

    impl MockDevice for Wire3 {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            match addr.checked_sub(wiring::SERVO_BUS)? {
                uart::LSR => Some(u32::from(!self.incoming.is_empty()) | if self.stuck { 0 } else { 0x60 }),
                uart::USR => Some(if self.stuck { 0 } else { 2 }),
                0 if regs.get(wiring::SERVO_BUS + uart::LCR) & uart::LCR_DLAB == 0 => Some(self.incoming.pop_front().unwrap_or(0).into()),
                _ => None,
            }
        }
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            if addr == wiring::SERVO_BUS && regs.get(wiring::SERVO_BUS + uart::LCR) & uart::LCR_DLAB == 0 { self.sent.push(v as u8); }
            false
        }
    }

    #[test]
    fn the_servo_line_runs_at_1_mbaud_and_every_wait_ends() {
        let io = soc(Wire3::default());
        let mut line = ServoUart::open(&io).unwrap();
        assert_eq!(io.writes()[0], (CRU + 0x1e0, 0x337f_0024), "1188 MHz over 37");
        // The divisor's low byte, then its high one goes where the interrupts are.
        assert_eq!((io.writes_to(wiring::SERVO_BUS), io.get(CRU + 0x1e0)), (vec![2], 0x24));
        assert_eq!(io.writes_to(CRU + 0x464), [0x000c_000c, 0x000c_0000]);
        assert!(Route::ServoBus.is_connected(&io));
        assert!(io.dev.borrow().sent.is_empty(), "opening it sends nothing");
        line.write_all(&[1, 2, 3]).unwrap();
        assert_eq!(io.dev.borrow().sent, [1, 2, 3]);
        io.dev.borrow_mut().incoming.extend([7, 8]);
        assert_eq!((line.read_byte_timeout(100), line.read_byte_timeout(100)), (Ok(Some(7)), Ok(Some(8))));
        let start = io.now_us();
        assert_eq!(line.read_byte_timeout(100), Ok(None));
        assert!((100..110).contains(&(io.now_us() - start)));
        io.dev.borrow_mut().incoming.extend([0; 100]);
        assert_eq!(line.flush_rx(), Ok(()));
        io.dev.borrow_mut().incoming.extend([0; 1000]);
        assert_eq!(line.flush_rx(), Err(SocError::Io), "a line that babbles");
        io.dev.borrow_mut().stuck = true;
        assert_eq!(line.write_all(&[1]), Err(SocError::Timeout));
        assert!(io.now_us() - start < 10_000);
    }

    /// A device that goes by the time.
    trait Clocked: MockDevice { fn pass(&mut self, regs: &mut MockRegs, now_us: u64); }

    struct Timed<D: Clocked>(MockMmio<D>);

    impl<D: Clocked> Timed<D> {
        fn pass(&self) { self.0.dev.borrow_mut().pass(&mut self.0.regs.borrow_mut(), self.0.now_us()); }
    }

    impl<D: Clocked> MmioSpace for Timed<D> {
        fn read32(&self, addr: u64) -> u32 { (self.pass(), self.0.read32(addr)).1 }
        fn write32(&self, addr: u64, value: u32) { (self.pass(), self.0.write32(addr, value)).1 }
        fn delay_us(&self, us: u64) { (self.0.delay_us(us), self.pass()).0 }
        fn now_us(&self) -> u64 { self.0.now_us() }
    }

    /// A byte of the silicon's port: 11 bits of 16 x `divisor` input clocks, and 3 more.
    const fn byte_ns(hz: u64, divisor: u64) -> u64 { (11 * 16 * divisor + 3) * 1_000_000_000 / hz }

    /// A register of the body's IMU: a model number, and a sample with a counter of the ms.
    fn body_imu(at: u8, now_ns: u64) -> u8 {
        match at {
            0 => 0xb0,
            // What the robot's IMU sent, but for the counter.
            124..=141 => [0xeb, 0xff, 0x15, 0, 7, 0, 0x91, 0xb6, 0x06, 0x39, 0x2a, 0xb9, 0x20, 0x0b, 0x94, 0xe2, 0x02, 0xfc][usize::from(at) - 124],
            142 => (now_ns / 1_000_000) as u8,
            _ => 0,
        }
    }

    /// UART3 with its clocks, and 15 servos behind its pads.
    struct Bus3 {
        /// All its times are in ns.
        now: u64,
        /// The time of a byte on each of the probe's clocks. `None`: that one stands still.
        byte_ns: [Option<u64>; 4],
        /// The same on the crystal, with a divisor of 1 and of 2.
        crystal_ns: [Option<u64>; 2],
        /// The port's own divisor.
        divisor: u32,
        /// On the wire inside, one bit of every 0x5a flips.
        garbles: bool,
        echoes: bool,
        rx_low: bool,
        silent: Vec<u8>,
        /// Servos that do not answer a Sync Read.
        unread: Vec<u8>,
        /// Devices that are no servos: ID, model and firmware.
        others: Vec<(u8, u16, u8)>,
        /// The CRC of this one's answers is wrong.
        damaged: Option<u8>,
        /// How much of `sent` is answered.
        answered: usize,
        /// Bytes that somebody else sends, by the us since the pads were connected, and the errors with them.
        chatter: Vec<(u64, u32)>,
        errors: u32,
        received: std::collections::VecDeque<(u64, u8)>,
        sent: Vec<u8>,
        sent_until: u64,
        /// By how many us an interrupt holds back the last byte of each of the next loopback rounds.
        late: std::collections::VecDeque<u64>,
        /// The same for the rounds on the crystal.
        crystal_late: std::collections::VecDeque<u64>,
        /// The bytes of this round.
        looped: usize,
    }

    impl Bus3 {
        fn new() -> Self {
            Self { now: 0, byte_ns: [Some(byte_ns(16_000_000, 1)), Some(byte_ns(32_108_108, 2)), Some(byte_ns(16_054_054, 1)), Some(byte_ns(16_000_000, 1))],
                crystal_ns: [Some(byte_ns(XIN24M_HZ, 1)), Some(byte_ns(XIN24M_HZ, 2))], divisor: 0, garbles: false, echoes: false, rx_low: false, silent: vec![], unread: vec![], others: vec![], damaged: None, answered: 0, chatter: vec![], errors: 0, received: Default::default(), sent: vec![], sent_until: 0, late: Default::default(), crystal_late: Default::default(), looped: 0 }
        }

        fn is_on_crystal(regs: &MockRegs) -> bool { regs.get(CRU + 0x1e0) & 0x3000 == 0x2000 }

        fn byte_time(&self, regs: &MockRegs) -> Option<u64> {
            if Self::is_on_crystal(regs) { return self.crystal_ns[self.divisor as usize - 1]; }
            match (regs.get(CRU + 0x1e0) & 0x337f, self.divisor) {
                (0x021d, 1) => self.byte_ns[0],
                (0x0024, 2) => self.byte_ns[1],
                (0x0049, 1) => self.byte_ns[2],
                (0x1002, 1) if regs.get(CRU + 0x1e4) == 0x0004_0063 && regs.get(CRU + 0x370) & 0x40 == 0 => self.byte_ns[3],
                other => panic!("sends on clock {other:x?}"),
            }
        }

        /// A whole packet gets its answers, each 250 us after the last byte on the wire. The servos have model
        /// 1200 and firmware 46 and up by the ID's last digit, and the first one has had an overload.
        fn answer(&mut self) {
            let packet = &self.sent[self.answered..];
            if packet.len() < 7 || packet.len() < 7 + usize::from(packet[5]) { return; }
            let (packet, crc) = packet.split_at(packet.len() - 2);
            assert_eq!((&packet[..4], packet[6], crc), (&[0xff, 0xff, 0xfd, 0][..], 0, &dxl2::crc::crc16(0, packet).to_le_bytes()[..]));
            let (id, packet) = (packet[4], packet[7..].to_vec());
            self.answered = self.sent.len();
            let mut at = self.sent_until;
            let mut reply = |id: u8, data: &[u8]| {
                let mut status = vec![0xff, 0xff, 0xfd, 0, id, data.len() as u8 + 4, 0, 0x55, if id == SERVOS[0] { 0x80 } else { 0 }];
                status.extend(data);
                let crc = dxl2::crc::crc16(0, &status) ^ u16::from(self.damaged == Some(id));
                status.extend(crc.to_le_bytes());
                at += 250_000;
                for byte in status {
                    at += 10_000;
                    self.received.push_back((at, byte));
                }
            };
            match packet[..] {
                [1] if SERVOS.contains(&id) => if !self.silent.contains(&id) { reply(id, &[0xb0, 0x04, 46 + id % 10]) },
                [1] => if let Some((id, model, firmware)) = self.others.iter().find(|other| other.0 == id) { reply(*id, &[model.to_le_bytes()[0], model.to_le_bytes()[1], *firmware]) },
                [2, 9, 0, 1, 0] if id == 10 => reply(id, &[250]),
                [2, 9, 0, 55, 0] if SERVOS.contains(&id) => {
                    let mut eeprom = [0u8; 55];
                    eeprom[0] = 0;
                    eeprom[1] = u8::from((20..30).contains(&id));
                    eeprom[2] = 3;
                    eeprom[48 - 9..52 - 9].copy_from_slice(&4095i32.to_le_bytes());
                    eeprom[52 - 9..56 - 9].copy_from_slice(&0i32.to_le_bytes());
                    eeprom[63 - 9] = 0x34;
                    reply(id, &eeprom);
                }
                [2, 70, 0, 1, 0] if id == 10 => reply(id, &[0x20]),
                [2, 32, 0, 6, 0] if id == 10 => reply(id, &[70, 0, 35, 0, 0x75, 0x03]),
                [2, 63, 0, 2, 0] if id == 10 => reply(id, &[0x35, 0]),
                [2, 100, 0, 2, 0] if id == 10 => reply(id, &[0x75, 0x03]),
                [2, addr, 0, len, 0] if id == servo_probe::BODY_IMU => {
                    let data: Vec<u8> = (addr..=u8::MAX).take(len.into()).map(|at| body_imu(at, self.now)).collect();
                    assert_eq!(data.len(), usize::from(len));
                    reply(id, &data);
                }
                [0x82, 126, 0, 12, 0, ref ids @ ..] if id == 0xfe => {
                    assert_eq!(ids, [&SERVOS[..], &[200]].concat());
                    for &id in ids.iter().filter(|id| !self.unread.contains(id)) { reply(id, &[id; 12]); }
                }
                [0x82, 132, 0, 15, 0, ref ids @ ..] if id == 0xfe => for &id in ids.iter().filter(|id| !self.unread.contains(id)) {
                    let mut data = [0; 15];
                    data[..4].copy_from_slice(&(2000 + i32::from(id)).to_le_bytes());
                    (data[12], data[14]) = (70 + id % 10, 30 + id / 10);
                    reply(id, &data);
                },
                _ => panic!("{packet:02x?} to {id} is sent"),
            }
        }
    }

    impl Clocked for Bus3 { fn pass(&mut self, _: &mut MockRegs, now_us: u64) { self.now = now_us * 1000; } }

    impl MockDevice for Bus3 {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            if addr == gpio::BASES[3] + gpio::LEVEL { return Some(u32::from(!self.rx_low) << 16); }
            let is_sent = self.now >= self.sent_until;
            match addr.checked_sub(wiring::SERVO_BUS)? {
                uart::LSR => {
                    let has_byte = self.received.front().is_some_and(|r| r.0 <= self.now);
                    let errors = if has_byte { std::mem::take(&mut self.errors) } else { 0 };
                    Some(u32::from(has_byte) | errors | if is_sent { 0x60 } else { 0 })
                }
                uart::USR => Some(2 | u32::from(!is_sent)),
                0 if regs.get(wiring::SERVO_BUS + uart::LCR) & uart::LCR_DLAB == 0 => Some(self.received.pop_front().expect("a byte").1.into()),
                _ => None,
            }
        }
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            if addr == CRU + 0x1e4 { regs.set(addr, v); return true; }
            // The receive pad is connected.
            if addr == G + 0x50 {
                for (at, errors) in std::mem::take(&mut self.chatter) {
                    self.received.push_back((self.now + at * 1000, 0x55));
                    self.errors |= errors;
                }
            }
            if (addr, v) == (CRU + 0x464, 0x000c_000c) { self.received.clear(); self.sent_until = self.now; }
            if addr == wiring::SERVO_BUS + uart::IIR_FCR { self.looped = 0; self.received.retain(|r| r.0 > self.now); }
            if addr != wiring::SERVO_BUS { return false; }
            if regs.get(wiring::SERVO_BUS + uart::LCR) & uart::LCR_DLAB != 0 {
                self.divisor = v;
                return false;
            }
            let (byte, inside) = (v as u8, regs.get(wiring::SERVO_BUS + uart::MCR) == 0x10);
            assert_eq!(inside, regs.get(G + 0x4c) & 0x7000 != 0x4000, "the pads are connected once the loopback is over, and only then");
            let Some(byte_ns) = self.byte_time(regs) else { self.sent_until = u64::MAX; return false };
            self.sent_until = self.sent_until.max(self.now) + byte_ns;
            if inside {
                self.looped += 1;
                let late = if Self::is_on_crystal(regs) { &mut self.crystal_late } else { &mut self.late };
                let late = if self.looped == 48 { late.pop_front().unwrap_or(0) } else { 0 };
                self.received.push_back((self.sent_until + late * 1000, byte ^ u8::from(self.garbles && byte == 0x5a)));
            } else {
                if self.echoes { self.received.push_back((self.sent_until, byte)); }
                self.sent.push(byte);
                self.answer();
            }
            false
        }
    }

    /// The registers that the servo probe borrows, with what stands in them before it: the loader's clock and
    /// closed gates of the port, and pads with another function, pull and group.
    const PORT_3: [(u64, u32); 8] = [(CRU + 0x1e0, 0x200b), (CRU + 0x1e4, 0x0001_0002), (CRU + 0x370, 0x1f5f), (G + 0x4c, 0x2111), (G + 0x50, 0x1112),
        (G + 0xa4, 0x8555), (G + 0xa8, 0x5556), (G + 0x30c, 0x4400)];

    fn bus3(change: impl FnOnce(&mut Bus3)) -> Timed<Bus3> {
        let mut bus = Bus3::new();
        change(&mut bus);
        let io = Timed(soc(bus));
        for (reg, value) in PORT_3 { io.0.set(reg, value); }
        io
    }

    fn assert_port_3_is_back(io: &MockMmio<Bus3>) {
        for (reg, value) in PORT_3 { assert_eq!(io.get(reg), value, "{reg:#x}"); }
        assert_eq!((io.get(wiring::SERVO_BUS + uart::MCR), io.get(CRU + 0x464) & 0xc), (0, 0), "out of the loopback and its reset");
        assert_eq!(io.writes_to(CRU + 0x464).last(), Some(&0x000c_0000));
        assert!(io.dev.borrow().received.is_empty() && io.dev.borrow().sent_until <= io.now_us() * 1000, "nothing left to send");
    }

    #[test]
    fn the_servo_probe_proves_its_clock_then_only_reads() {
        const PLLS: [(u64, u32); 4] = [(0x40, 0x63), (0x44, 0x1442), (0x20, 0x64), (0x60, 0x7d)];
        let probe = |change: fn(&mut Bus3)| {
            let io = bus3(change);
            for (reg, value) in PLLS { io.0.set(CRU + reg, value); }
            let seen = servo_probe::probe(&io);
            assert!(io.0.writes().iter().all(|w| !(CRU..CRU + 0xc0).contains(&w.0)), "the PLLs are only read");
            assert!(io.now_us() < if seen.survey.is_some() { 1_150_000 } else { 300_000 }, "{} us", io.now_us());
            assert_port_3_is_back(&io.0);
            (io, seen)
        };
        for echoes in [false, true] {
            let (io, seen) = probe(if echoes { |bus| bus.echoes = true } else { |_| () });
            let line = seen.to_string();
            assert!(matches!(seen.loops, [Some(Ok(LoopTime { span: 523..=529, total: 536..=548, max_gap: 11..=14 })), None, None, None]), "{line}");
            assert!(matches!(seen.references, [Some(Ok(LoopTime { span: 348..=353, max_gap: 7..=10, .. })), Some(Ok(LoopTime { span: 693..=698, max_gap: 14..=17, .. }))]), "{line}");
            assert!(line.starts_with("loopback ref_div1=ok(span=3") && line.contains(" us) ref_div2=ok(span=69") && line.contains(" us) usb480m/30=ok(span=52"), "{line}");
            assert!(line.contains(&format!("clock=usb480m/30 cru_pll(40=00000063 44=00001442 20=00000064 60=0000007d) rx_idle=true at_connect=00 first=[ff, ff, fd, 00, 0a, {}", if echoes { "03, 00, 01, " } else { "07, 00, 55, 80, b0, 04, 2e" })), "{line}");
            assert!(line.contains(&format!("] echo={echoes} found=15/15 10=(1200, 46) 11=(1200, 47) ")) && line.contains(" 34=(1200, 50) syncread=15/15 in "), "{line}");
            assert!(line.ends_with(" us voltage=7000..7400 mV temp=31..33 C positions(10=2010!alert 11=2011 12=2012 13=2013 14=2014 20=2020 21=2021 22=2022 23=2023 24=2024 30=2030 31=2031 \
                32=2032 33=2033 34=2034) id10(return_delay=0xfa x 2 us, hw_err=0x20) id10_cfg(max_v=70 min_v=35 pwm_lim=885 shutdown=0x35 torque=0 goal_pwm=885) extra_devs=[] found=0 asked=237"), "{line}");
            // 29 bytes, then 15 answers of 26, each 250 us later.
            let expected = (290..=330, 15 * 510);
            let took = seen.survey.unwrap().syncread_us;
            assert!(expected.0.contains(&(took - expected.1)), "{took} us");
            let asked = asked(&io);
            assert_eq!(asked[..16], [&SERVOS[..1], &SERVOS[..]].concat().iter().map(|&id| (id, 1)).collect::<Vec<_>>());
            assert_eq!(asked[16..22], [(0xfe, 0x82), (10, 2), (10, 2), (10, 2), (10, 2), (10, 2)]);
            // One read-only EEPROM block (addr 9..=63) for each of the 15 servos.
            assert_eq!(asked[22..37], SERVOS.map(|id| (id, 2)));
            assert!(seen.survey.unwrap().eeproms.iter().all(|e| matches!(e, Ok(e) if e.operating_mode == 3 && e.shutdown == 0x34)));
            // No IMU here: two Pings more, and nothing else.
            let (scan, imu) = asked[37..].split_at(237);
            assert!(scan.iter().copied().eq((1..=252).filter(|id| !SERVOS.contains(id)).map(|id| (id, 1))));
            assert_eq!((imu, seen.survey.unwrap().imu), (&[(200, 1); 2][..], Err(dxl2::DxlError::Timeout)));
            // It can be asked again.
            let again = servo_probe::probe(&io);
            assert!(again.to_string().contains(" found=15/15 "), "{again}");
            assert_port_3_is_back(&io.0);
        }
        // A servo that stays silent is asked twice and costs the others nothing.
        let (io, seen) = probe(|bus| bus.silent = vec![10, 23]);
        let line = seen.to_string();
        assert!(line.contains(" first=[] echo=false found=13/15 10=Timeout 11=(1200, 47)") && line.contains(" 23=Timeout 24=(1200, 50) ") && line.ends_with(" syncread=skipped, a servo is missing"), "{line}");
        assert_eq!(io.0.dev.borrow().sent.len(), 10 * (1 + 15 + 2));
        // The USB PHY's PLL stands still, or runs at another rate, 4% fast and slow among them: by the us that
        // 47 bytes take. The next clock has a divisor of 2.
        for (change, span) in [((|bus| bus.byte_ns[0] = None) as fn(&mut Bus3), None), (|bus| bus.byte_ns[0] = Some(7_458), Some(351)), (|bus| bus.byte_ns[0] = Some(10_757), Some(506)),
            (|bus| bus.byte_ns[0] = Some(11_635), Some(547)), (|bus| bus.byte_ns[0] = Some(22_375), Some(1_052))] {
            let (_, seen) = probe(change);
            let line = seen.to_string();
            match (seen.loops[0], span) {
                (Some(Err(LoopFault::WrongRate(time))), Some(span)) => assert!(time.span.abs_diff(span) <= 3 && time.total > time.span, "{time:?}"),
                (found, _) => assert_eq!((found, span), (Some(Err(LoopFault::Stalled(0))), None)),
            }
            assert!(line.contains(" usb480m/30=failed(") && line.contains(" gpll/37=ok(span=") && seen.loops[2..] == [None; 2] && line.contains(" clock=gpll/37 cru_pll(40=00000063 44=00001442 20=00000064 60=0000007d) rx_idle=true ") && line.contains(" found=15/15 "), "{line}");
        }
        // Each clock gets its turn once those before it have failed. At the divisor of 2, 4% off is too much as well.
        for (change, last, name, spans) in [((|bus| bus.byte_ns[0] = None) as fn(&mut Bus3), 1, "gpll/37", 517..=523),
            (|bus| bus.byte_ns[..2].copy_from_slice(&[None, Some(10_667)]), 2, "gpll/74", 521..=527), (|bus| bus.byte_ns[..2].copy_from_slice(&[None, Some(11_537)]), 2, "gpll/74", 521..=527),
            (|bus| bus.byte_ns[..3].copy_from_slice(&[None, Some(10_667), None]), 3, "gpll/3*4/99", 523..=529)] {
            let (_, seen) = probe(change);
            let passed: Vec<_> = seen.loops.iter().map(|looped| looped.map(|time| time.is_ok())).collect();
            assert_eq!(passed, (0..4).map(|n| (n <= last).then_some(n == last)).collect::<Vec<_>>(), "{seen}");
            assert!(matches!(seen.loops[last], Some(Ok(time)) if spans.contains(&time.span)), "{seen}");
            assert!(seen.to_string().contains(&format!(" clock={name} ")) && seen.to_string().contains(" found=15/15 "), "{seen}");
        }
        // Without the crystal's span at its divisor no clock passes, however right it looks. The other divisor's
        // clocks still can.
        let has_no_reference = |looped| matches!(looped, Some(Err(LoopFault::NoReference(_))));
        for (change, passes) in [((|bus| bus.crystal_ns[0] = Some(8_950)) as fn(&mut Bus3), Some(1)), (|bus| bus.crystal_ns[0] = Some(6_000), Some(1)), (|bus| bus.crystal_ns[0] = None, Some(1)),
            (|bus| bus.crystal_late = [20, 20].into(), Some(1)), (|bus| (bus.crystal_ns[1], bus.byte_ns[0]) = (Some(17_750), None), Some(2)),
            (|bus| (bus.crystal_late, bus.byte_ns[0]) = ([0, 0, 20, 20].into(), None), Some(2)), (|bus| bus.crystal_ns = [Some(8_950), Some(17_750)], None)] {
            let (io, seen) = probe(change);
            assert_eq!((seen.loops.iter().position(|looped| matches!(looped, Some(Ok(_)))), seen.servos.is_ok()), (passes, passes.is_some()), "{seen}");
            assert!(has_no_reference(seen.loops[if passes == Some(2) { 1 } else { 0 }]), "{seen}");
            assert_eq!(io.0.dev.borrow().sent.is_empty(), passes.is_none());
        }
        // No clock passes: no pad is connected, and nothing leaves.
        let (io, seen) = probe(|bus| bus.byte_ns = [None; 4]);
        assert!(seen.to_string().ends_with(" us) usb480m/30=failed(Stalled(0)) gpll/37=failed(Stalled(0)) gpll/74=failed(Stalled(0)) gpll/3*4/99=failed(Stalled(0)) clock=none cru_pll(40=00000063 44=00001442 20=00000064 60=0000007d) nothing sent: no clock passed the loopback"), "{seen}");
        assert!(io.0.writes().iter().all(|w| w.0 & !0xfff != G));
        assert_eq!(servo_probe::probe(&io).servos, Err(servo_probe::Fault::NoClock), "and not that a pad is connected");
        let (io, seen) = probe(|bus| bus.garbles = true);
        assert_eq!(seen.loops, [Some(Err(LoopFault::Garbled)); 4]);
        assert!(io.0.dev.borrow().sent.is_empty());
        // A line that is held low gets nothing.
        let (io, seen) = probe(|bus| bus.rx_low = true);
        assert!(seen.to_string().ends_with(" clock=usb480m/30 cru_pll(40=00000063 44=00001442 20=00000064 60=0000007d) nothing sent: rx_idle=false, low in 100 of 100 looks, line_status=00 at_connect=00"), "{seen}");
        assert!(io.0.dev.borrow().sent.is_empty());
        io.0.dev.borrow_mut().rx_low = false;
        assert!(servo_probe::probe(&io).to_string().contains(" found=15/15 "), "asked again once the line is idle");
        // Nor does one that somebody else uses, at any time of the watch. The pad never looks low here.
        for (chatter, line_status) in [((|bus| bus.chatter = vec![(150, 0)]) as fn(&mut Bus3), "01"), (|bus| bus.chatter = vec![(600, uart::LSR_FE)], "09"),
            (|bus| bus.chatter = vec![(1_090, uart::LSR_BI)], "11"), (|bus| bus.chatter = vec![(300, uart::LSR_OE)], "03")] {
            let (io, seen) = probe(chatter);
            assert!(seen.to_string().ends_with(&format!("nothing sent: rx_idle=false, low in 0 of 100 looks, line_status={line_status} at_connect=00")), "{seen}");
            assert!(matches!(seen.servos, Err(servo_probe::Fault::BusBusy { low: 0, .. })) && io.0.dev.borrow().sent.is_empty());
        }
        // What the connection itself leaves is over before the watch, and told.
        let (_, seen) = probe(|bus| bus.chatter = vec![(50, uart::LSR_FE)]);
        assert!(seen.to_string().contains(" rx_idle=true at_connect=09 ") && seen.to_string().contains(" found=15/15 "), "{seen}");
        // With a pad of the port connected from the start, not even the loopback runs.
        for (reg, value) in [(G + 0x4c, 4 << 12), (G + 0x50, 4)] {
            let io = Timed(soc(Bus3::new()));
            io.0.set(reg, value);
            let seen = servo_probe::probe(&io);
            assert_eq!((seen.servos, seen.loops, seen.references), (Err(servo_probe::Fault::AlreadyConnected), [None; 4], [None; 2]));
            assert_eq!(seen.to_string(), "loopback clock=none cru_pll(40=00000000 44=00000000 20=00000000 60=00000000) nothing sent: a pad was already connected");
            assert!(io.0.writes().is_empty());
        }
    }

    /// The ID and the instruction of every packet that left.
    fn asked(io: &Timed<Bus3>) -> Vec<(u8, u8)> {
        let sent = &io.0.dev.borrow().sent;
        let (mut at, mut asked) = (0, vec![]);
        while at < sent.len() {
            asked.push((sent[at + 4], sent[at + 7]));
            at += 7 + usize::from(sent[at + 5]);
        }
        asked
    }

    #[test]
    fn the_servo_probe_finds_what_else_is_on_the_bus() {
        let survey = |change: fn(&mut Bus3)| {
            let io = bus3(change);
            let survey = servo_probe::probe(&io).survey.expect("every servo answers");
            assert_port_3_is_back(&io.0);
            (io, survey)
        };
        let (io, seen) = survey(|bus| bus.others = vec![(50, 300, 7), (100, 0x1234, 1)]);
        assert_eq!((seen.others.asked, seen.others.found, &seen.others.first[..3]), (237, 2, &[(50, 300, 7), (100, 0x1234, 1), (0, 0, 0)][..]));
        assert_eq!((seen.readings[0], seen.return_delay, seen.hardware_error), (Ok(Reading { position: 2010, millivolts: 7000, celsius: 31, alert: true }), Ok(250), Ok(0x20)));
        assert!(seen.to_string().ends_with(" extra_devs=[(50, 300, 7), (100, 4660, 1)] found=2 asked=237"), "{seen}");
        assert!(asked(&io).iter().filter(|packet| matches!(packet.0, 50 | 100)).all(|packet| packet.1 == 1), "they only get a Ping");
        // More than it keeps are still counted. A servo that stays out of the Sync Read costs the others nothing.
        let (_, seen) = survey(|bus| (bus.others, bus.unread) = ((40..=49).map(|id| (id, 9, 9)).collect(), vec![12]));
        assert_eq!((seen.others.found, seen.others.first.map(|other| other.0)), (10, [40, 41, 42, 43, 44, 45, 46, 47]));
        assert!(seen.to_string().starts_with("syncread=14/15 in ") && seen.to_string().contains(" 11=2011 12=Timeout 13=2013 "), "{seen}");
        // An answer that cannot be read is told apart from silence, and the scan goes on.
        let (_, seen) = survey(|bus| (bus.others, bus.damaged) = (vec![(60, 1, 1), (70, 2, 2)], Some(60)));
        let first = [(70, 2, 2), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0)];
        assert_eq!(seen.others, Others { asked: 237, found: 1, first, fault: Some((60, dxl2::DxlError::CrcMismatch)) });
        assert!(seen.to_string().ends_with(" first_fault=60:CrcMismatch"), "{seen}");
    }

    #[test]
    fn the_bodys_imu_is_only_read_and_shows_what_moves() {
        let look = |change: fn(&mut Bus3)| {
            let io = bus3(|bus| (bus.others = vec![(200, 1200, 7)], change(bus)).1);
            let survey = servo_probe::probe(&io).survey.expect("every servo answers");
            assert_port_3_is_back(&io.0);
            (io, survey)
        };
        let (io, seen) = look(|_| ());
        let imu = seen.imu.unwrap();
        let line = imu.to_string();
        assert_eq!((seen.others.found, imu.together.iter().filter(|answer| answer.is_ok()).count()), (1, 16));
        assert!(line.starts_with("imu200_read@126=[15, 00, 07, 00, 91, ") && line.contains(" imu200_read32@126=[15, ") && line.contains(" syncread=16/16 in ") && line.contains(" us sync200=[c8, c8, c8, "), "{line}");
        assert!(line.contains(" imu200@000=[b0, 00, ") && line.contains(" imu200@128=[07, 00, ") && !line.contains("imu200@064="), "{line}");
        assert!(line.contains(" zero=[16, 32, 48, 64, 80, 96, 144, 160, 176, 192, 208, 224, 240] imu200_t2@126=[") && line.contains(" imu200_t2@128=[") && line.ends_with(" t2_same=[0, 112]"), "{line}");
        let (Ok(before), Some(Ok(after))) = (imu.pieces[8], imu.later[8]) else { panic!("{line}") };
        assert!((50..60).contains(&after[14].wrapping_sub(before[14])) && after[12] == 2, "{line}");
        let decoded = imu.samples.to_string();
        let servo_probe::BodySamples([Ok(first), Ok(second)], us) = imu.samples else { panic!("{decoded}") };
        assert_eq!((first.gyro, first.quat, first.accel), ([-21, 21, 7], [-18799, 14598, -18134], [2848, -7532, -1022]));
        assert!((50_000..52_000).contains(&us) && (50..=52).contains(&(second.seq as u8).wrapping_sub(first.seq as u8)), "{decoded}");
        assert_eq!(decoded, format!("gyro_raw=[-21, 21, 7] quat_q15=[-18799, 14598, -18134] accel_g=[0.348, -0.919, -0.125] norm_g=0.991 seq={} -> {} in {us} us, \
            then gyro_raw=[-21, 21, 7] quat_q15=[-18799, 14598, -18134] norm_g=0.991", first.seq, second.seq));
        let extreme = servo_probe::BodySample::parse(&[0, 0x80].repeat(10).try_into().unwrap());
        assert!((extreme.seq, extreme.accel) == (0x8000, [i16::MIN; 3]) && (6.9..7.0).contains(&extreme.norm_g()));
        // Its Ping of its own, both lengths, the Sync Read, 2 samples, 16 pieces, then 3 of them and the first again.
        let asked = asked(&io);
        assert_eq!(asked[asked.len() - 26..], [&[(200, 1), (200, 2), (200, 2), (0xfe, 0x82)][..], &[(200, 2); 22]].concat());
        assert!(io.now_us() < 1_250_000, "{}", io.now_us());
        // One that stays out of the Sync Read is named, and the rest goes on.
        let (_, seen) = look(|bus| bus.unread = vec![200]);
        assert!(seen.imu.unwrap().to_string().contains(" syncread=15/16 in ") && seen.imu.unwrap().to_string().contains(" us sync200=Timeout imu200@000="), "{}", seen.imu.unwrap());
        assert!(seen.to_string().starts_with("syncread=15/15 in "), "{seen}");
    }

    #[test]
    fn an_interrupt_does_not_make_a_wrong_rate_look_right() {
        // Its clock is 4% fast: 47 bytes take 506 us, and 526 with the last one seen 20 us late.
        let fast = |late: &[u64]| {
            let io = bus3(|bus| (bus.byte_ns, bus.late) = ([Some(10_757), None, None, None], late.iter().copied().collect()));
            let seen = servo_probe::probe(&io);
            assert!(seen.servos == Err(servo_probe::Fault::NoClock) && io.0.dev.borrow().sent.is_empty(), "{seen}");
            assert_port_3_is_back(&io.0);
            seen.loops[0]
        };
        let found = fast(&[20, 20]);
        assert!(matches!(found, Some(Err(LoopFault::Uneven(LoopTime { span: 523..=529, max_gap: 29..=34, .. })))), "{found:?}");
        // One late round is taken again. A delay too short to tell passes one round, and not the next.
        for late in [20, 10] {
            let found = fast(&[late]);
            assert!(matches!(found, Some(Err(LoopFault::WrongRate(LoopTime { span: 503..=508, .. })))), "{late} us: {found:?}");
        }
        // The right clock gets one more round, whichever one is late, and no second one.
        for (late, passes) in [(&[20][..], true), (&[0, 20], true), (&[20, 20], false), (&[20, 0, 20], false)] {
            let io = bus3(|bus| (bus.byte_ns, bus.late) = ([Some(byte_ns(16_000_000, 1)), None, None, None], late.iter().copied().collect()));
            let seen = servo_probe::probe(&io);
            assert_eq!((matches!(seen.loops[0], Some(Ok(_))), matches!(seen.loops[0], Some(Err(LoopFault::Uneven(_))))), (passes, !passes), "{late:?}: {seen}");
            assert_eq!(io.0.dev.borrow().sent.is_empty(), !passes);
        }
        // A delay too short to tell in either round on the crystal does not get into the reference: the right
        // clock still passes, and the one 4% slow does not.
        for late in [&[14][..], &[0, 14]] {
            for (ns, passes) in [(byte_ns(16_000_000, 1), true), (11_635, false)] {
                let io = bus3(|bus| (bus.byte_ns, bus.crystal_late) = ([Some(ns), None, None, None], late.iter().copied().collect()));
                let seen = servo_probe::probe(&io);
                assert!(matches!(seen.references[0], Some(Ok(LoopTime { span: 348..=353, .. }))) && seen.servos.is_ok() == passes, "{late:?}: {seen}");
            }
        }
    }

    #[test]
    fn a_wait_for_a_servo_ends_on_a_clock_that_stands_still() {
        struct Frozen(MockMmio<Wire3>);
        impl MmioSpace for Frozen {
            fn read32(&self, addr: u64) -> u32 { self.0.read32(addr) }
            fn write32(&self, addr: u64, value: u32) { self.0.write32(addr, value) }
            fn delay_us(&self, _: u64) {}
            fn now_us(&self) -> u64 { 7 }
        }
        let io = Frozen(soc(Wire3::default()));
        let mut line = ServoUart::on_open_port(&io);
        assert_eq!((line.read_byte_timeout(0), line.read_byte_timeout(500)), (Ok(None), Ok(None)));
        io.0.dev.borrow_mut().incoming.push_back(9);
        assert_eq!(line.read_byte_timeout(500), Ok(Some(9)));
    }

    #[test]
    fn the_loopback_ends_on_a_clock_that_stands_still() {
        /// Its clock stops with one of the loopbacks, by how many are ahead of it, while the port goes on.
        struct Stops(Timed<Bus3>, std::cell::Cell<Option<u64>>, std::cell::Cell<u32>);
        impl MmioSpace for Stops {
            fn read32(&self, addr: u64) -> u32 { self.0.read32(addr) }
            fn write32(&self, addr: u64, value: u32) {
                if (addr, value) == (wiring::SERVO_BUS + uart::MCR, 0x10) {
                    match self.2.get() {
                        0 if self.1.get().is_none() => self.1.set(Some(self.0.now_us())),
                        ahead => self.2.set(ahead.saturating_sub(1)),
                    }
                }
                self.0.write32(addr, value)
            }
            fn delay_us(&self, us: u64) { self.0.delay_us(us) }
            fn now_us(&self) -> u64 { self.1.get().unwrap_or_else(|| self.0.now_us()) }
        }
        // On the crystal first, then on the first clock under test, whose crystal spans are known by then.
        let at_once = LoopFault::WrongRate(LoopTime { span: 0, total: 0, max_gap: 0 });
        for (ahead, byte_ns, fault) in [(0, Some(11_187), at_once), (2, Some(11_187), at_once), (2, None, LoopFault::Stalled(0))] {
            let io = Stops(Timed(soc(Bus3 { byte_ns: [byte_ns; 4], ..Bus3::new() })), Default::default(), ahead.into());
            let seen = servo_probe::probe(&io);
            let (stopped, crystal_passed) = if ahead == 0 { (seen.references[0], false) } else { (seen.loops[0], true) };
            assert_eq!((stopped, seen.servos), (Some(Err(fault)), Err(servo_probe::Fault::NoClock)));
            assert!(seen.references.iter().all(|time| matches!(time, Some(Ok(_))) == crystal_passed), "{seen}");
            assert!(io.0.0.dev.borrow().sent.is_empty() && io.0.0.writes().iter().all(|w| w.0 & !0xfff != G), "nothing sent, no pad connected");
        }
    }

    #[test]
    fn only_reads_reach_the_servo_bus() {
        let io = soc(Wire3::default());
        let mut line = ReadOnlyBus(ServoUart::on_open_port(&io));
        let packet = |id: u8, body: &[u8]| {
            let mut packet = vec![0xff, 0xff, 0xfd, 0, id, body.len() as u8 + 2, 0];
            packet.extend(body);
            packet.extend(dxl2::crc::crc16(0, &packet).to_le_bytes());
            packet
        };
        let sync_read = |ids: &[u8]| packet(0xfe, &[&[0x82, 132, 0, 15, 0], ids].concat());
        let good = [packet(24, &[1]), packet(252, &[1]), packet(10, &[2, 70, 0, 1, 0]), sync_read(&SERVOS), sync_read(&[34]), sync_read(&servo_probe::DEVICES), packet(200, &[2, 126, 0, 12, 0])];
        for bytes in &good {
            assert_eq!(line.write_all(bytes), Ok(()), "{bytes:02x?}");
            assert_eq!(std::mem::take(&mut io.dev.borrow_mut().sent), *bytes);
            // No bit of the header, the length or the CRC may be wrong, and nothing missing or added.
            for bit in (0..bytes.len() * 8).filter(|bit| bit / 8 != 4) {
                let mut other = bytes.clone();
                other[bit / 8] ^= 1 << (bit % 8);
                assert_eq!(line.write_all(&other), Err(SocError::ReadOnly), "bit {bit} of {bytes:02x?}");
                if bit / 8 < 7 {
                    let crc_at = other.len() - 2;
                    let crc = dxl2::crc::crc16(0, &other[..crc_at]).to_le_bytes();
                    other[crc_at..].copy_from_slice(&crc);
                    assert_eq!(line.write_all(&other), Err(SocError::ReadOnly), "bit {bit} of {bytes:02x?}, its CRC right");
                }
            }
            for other in [&bytes[..bytes.len() - 1], &[&bytes[..], &[0]].concat(), &[&bytes[..], bytes].concat(), &bytes[1..]] {
                assert_eq!(line.write_all(other), Err(SocError::ReadOnly));
            }
        }
        // Every other instruction, to one servo, to a whole list and to all, with and without parameters.
        for instruction in (0..=255).filter(|instruction| ![1, 2, 0x82].contains(instruction)) {
            for id in [10, 0xfe] {
                for params in [&[][..], &[64, 0, 1, 0], &[64, 0, 1, 0, 10], &[64, 0, 1, 0, 10, 0]] {
                    assert_eq!(line.write_all(&packet(id, &[&[instruction], params].concat())), Err(SocError::ReadOnly), "{instruction:#x}");
                }
            }
        }
        let refused = [packet(0xfe, &[1]), packet(253, &[1]), packet(0xff, &[1]), packet(10, &[1, 0]), packet(0xfe, &[2, 70, 0, 1, 0]), packet(10, &[2, 70, 0, 1]), packet(10, &[2, 70, 0, 1, 0, 0]),
            packet(10, &[0x82, 132, 0, 15, 0, 10]), sync_read(&[]), sync_read(&[10, 50]), sync_read(&[0xfe]), sync_read(&[&SERVOS[..], &[10]].concat()), sync_read(&[10, 10]), sync_read(&[11, 10]), sync_read(&[200, 201]), vec![], vec![0xff; 9]];
        for bytes in refused { assert_eq!(line.write_all(&bytes), Err(SocError::ReadOnly), "{bytes:02x?}"); }
        let mut bus = dxl2::DxlBus::new(line, dxl2::BusConfig { policy: dxl2::BusPolicy::VerifiedSyncWriteSafe(dxl2::SyncWriteAllowed::after_bench_check()), ..Default::default() });
        assert!(bus.set_torque(24, false).is_err() && bus.reboot(24).is_err() && bus.sync_write(64, 1, &SERVOS, &[0; 15]).is_err());
        assert!(io.dev.borrow().sent.is_empty(), "nothing of it got out");
        assert!(!bus.emergency_stop(&[24]).all_off());
        let read_back = packet(24, &[2, 64, 0, 1, 0]);
        let sent = std::mem::take(&mut io.dev.borrow_mut().sent);
        assert!(!sent.is_empty() && sent.chunks(read_back.len()).all(|bytes| bytes == read_back), "of a stop, only its reads get out");
        assert!(bus.ping(24).is_err());
        assert_eq!(io.dev.borrow().sent, good[0]);
    }

    const I2C0: u64 = 0xfdd4_0000;
    const I2S: u64 = 0xfe41_0000;
    const PDM: u64 = 0xfe44_0000;
    const AMP: u64 = 0xfe74_0000;

    /// The RK809 on I2C0, the speaker's FIFO, and microphones in the same head.
    struct TalkingHead {
        chip: [u8; 256],
        /// Every byte written to the chip, and every register read.
        written: Vec<(u8, u8)>,
        read: Vec<u8>,
        now: u64,
        /// Frames of the 48 kHz clock so far.
        ticks: u64,
        /// That the microphones gave since they run.
        frames: u32,
        speaker: std::collections::VecDeque<i16>,
        mic: std::collections::VecDeque<u32>,
        /// The level of the pad that turns the amplifier on. `None`: nothing is ever heard.
        on_at: Option<bool>,
        mic_is_dead: bool,
        /// The receiver gives half the rate whatever it is told.
        is_slow: bool,
        is_no_pdm: bool,
        /// The first write to the codec also changes this supply.
        drifts: Option<u8>,
        is_absent: bool,
        /// It does not take writes to this register.
        refuses: Option<u8>,
        /// The amplifier's pad each time the DAC lost its power.
        pad_at_dac_off: Vec<bool>,
        /// What the transmitter sent while the amplifier was on.
        aloud: Vec<i16>,
    }

    impl TalkingHead {
        fn new() -> Self {
            let mut chip = [0; 256];
            for (n, reg) in SUPPLIES.into_iter().enumerate() { chip[usize::from(reg)] = 0x40 + n as u8; }
            (chip[0xed], chip[0xee]) = (0x80, 0x95);
            Self { chip, written: vec![], read: vec![], now: 0, ticks: 0, frames: 0, speaker: Default::default(), mic: Default::default(), on_at: Some(true), mic_is_dead: false, is_slow: false, is_no_pdm: false,
                drifts: None, is_absent: false, refuses: None, pad_at_dac_off: vec![], aloud: vec![] }
        }
    }

    impl Clocked for TalkingHead {
        fn pass(&mut self, regs: &mut MockRegs, now_us: u64) {
            self.now = now_us;
            while self.ticks < now_us * 48 / 1000 {
                self.ticks += 1;
                let mut sample = 0;
                if regs.get(I2S + 0x1c) & 1 != 0 {
                    match self.speaker.pop_front() {
                        Some(next) => sample = next,
                        None => { let old = regs.get(I2S + 0x18); regs.set(I2S + 0x18, old | 2); }
                    }
                }
                if self.on_at == Some(regs.get(AMP) & 1 << 8 != 0) { self.aloud.push(sample); }
                // The silicon gave 8,000 frames a second with the 16-fold CIC filter.
                let each = (16 >> (regs.get(PDM + 0x0c) & 3)) * if self.is_slow { 6 } else { 3 } / 8;
                if self.ticks % each != 0 || regs.get(PDM) & 4 == 0 || self.mic_is_dead { continue; }
                let is_on = self.on_at == Some(regs.get(AMP) & 1 << 8 != 0);
                self.frames += 1;
                // A little noise, a lot of it for 300 ms after the start, and the speaker at a quarter.
                let noise = (self.ticks / each % 5) as i16 - 2;
                let heard = noise * if u64::from(self.frames) * each < 14_400 { 400 } else { 1 } + if is_on { sample / 4 } else { 0 };
                if self.mic.len() == 128 { regs.set(PDM + 0x24, 2); } else { self.mic.push_back(u32::from(heard as u16) * 0x1_0001); }
            }
        }
    }

    impl MockDevice for TalkingHead {
        fn read(&mut self, _: &mut MockRegs, addr: u64) -> Option<u32> {
            match addr {
                0xfe41_000c => Some(self.speaker.len() as u32),
                0xfe41_003c => Some(0x2015_0001),
                0xfe44_0014 => Some(self.mic.len() as u32),
                0xfe44_0030 => Some(self.mic.pop_front().expect("a frame")),
                0xfe44_0058 => Some(if self.is_no_pdm { 0 } else { 0x5931_3031 }),
                _ => None,
            }
        }
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            assert_ne!(addr, PMU_CRU + 0x200, "I2C0 is never reset");
            match addr {
                0xfdd2_0140 => { regs.set(addr, v); return true; }
                0xfe41_0024 => { self.speaker.push_back(v as i16); assert!(self.speaker.len() <= 32); return true; }
                0xfe41_0020 => { self.speaker.clear(); return true; }
                0xfe41_0014 => { if v & 4 != 0 { regs.set(I2S + 0x18, 0); } return false; }
                0xfe44_0000 if v & 1 != 0 => { self.mic.clear(); regs.set(addr, v & !1); return true; }
                0xfe44_0020 => { regs.set(PDM + 0x24, 0); return true; }
                _ => {}
            }
            let Some(off) = addr.checked_sub(I2C0).filter(|&off| off < 0x1000) else { return false };
            let pending = regs.get(I2C0 + i2c::IPD);
            let raise = |regs: &mut MockRegs, bit| regs.set(I2C0 + i2c::IPD, pending | bit);
            match off {
                i2c::IPD => { regs.set(addr, pending & !v); return true; }
                i2c::CON => {
                    regs.set(addr, v & 0xffff | 4 << 16);
                    if v & i2c::CON_START != 0 { raise(regs, i2c::IPD_START); }
                    if v & i2c::CON_STOP != 0 { raise(regs, i2c::IPD_STOP); }
                    return true;
                }
                i2c::MTXCNT => {
                    let [to, reg, value, _] = regs.get(I2C0 + i2c::TXDATA0).to_le_bytes();
                    assert_eq!((v, to), (3, 0x40), "one byte to the RK809 and nobody else");
                    assert!((0x12..=0x4f).contains(&reg), "{reg:#x} is not the codec's");
                    self.written.push((reg, value));
                    if self.refuses == Some(reg) {
                        raise(regs, i2c::IPD_NAKRCV);
                        return false;
                    }
                    self.chip[usize::from(reg)] = value;
                    if (reg, value) == (0x2f, 7) { self.pad_at_dac_off.push(regs.get(AMP) & 1 << 8 != 0); }
                    if let Some(supply) = self.drifts.take() { self.chip[usize::from(supply)] ^= 1; }
                    raise(regs, i2c::IPD_MBTF);
                }
                i2c::MRXCNT => {
                    assert_eq!((v, regs.get(I2C0 + i2c::MRXADDR) as u8), (1, 0x40));
                    let reg = regs.get(I2C0 + i2c::MRXRADDR) as u8;
                    self.read.push(reg);
                    regs.set(I2C0 + i2c::RXDATA0, self.chip[usize::from(reg)].into());
                    raise(regs, if self.is_absent { i2c::IPD_NAKRCV } else { i2c::IPD_MBRF });
                }
                _ => {}
            }
            false
        }
    }

    /// The robot's head, with I2C0 as its loader leaves it.
    fn talking_head(change: fn(&mut TalkingHead)) -> Timed<TalkingHead> {
        let mut head = TalkingHead::new();
        change(&mut head);
        let io = soc(head);
        for (reg, value) in [(I2C0, 4 << 16), (I2C0 + i2c::CLKDIV, 0x0011_0012), (CRU + 0x22c, 0x0302)] { io.set(reg, value); }
        Timed(io)
    }

    #[test]
    fn the_codecs_bus_lets_nothing_else_out() {
        use rk3566_audio::{I2cBus, I2cError};
        let io = talking_head(|_| ());
        let mut bus = CodecOnlyI2c::open(&io).unwrap();
        for addr in (0..=0x7f).filter(|&addr| addr != 0x20) {
            assert_eq!((bus.write_reg(addr, 0x38, &[1]), bus.read_reg(addr, 0x38, &mut [0])), (Err(I2cError::Bus), Err(I2cError::Bus)), "{addr:#x}");
        }
        for reg in (0..=0xff).filter(|reg| !(0x12..=0x4f).contains(reg)) { assert_eq!(bus.write_reg(0x20, reg, &[1]), Err(I2cError::Bus), "{reg:#x}"); }
        for data in [&[][..], &[1, 2]] { assert_eq!(bus.write_reg(0x20, 0x4f, data), Err(I2cError::Bus), "on into the gauge"); }
        assert!(io.0.writes_to(I2C0 + i2c::CON).iter().all(|con| con & i2c::CON_START == 0), "not even a START");
        for reg in [0x12, 0x4f] { bus.write_reg(0x20, reg, &[7]).unwrap(); }
        assert_eq!(io.0.dev.borrow().written, [(0x12, 7), (0x4f, 7)]);
        // A port without its clock is opened, one in reset or of another kind is left alone.
        for (reg, value) in [(PMU_CRU + 0x200, 1 << 3), (PMU_CRU + 0x200, 1 << 4), (I2C0, 2 << 16)] {
            let io = talking_head(|_| ());
            io.0.set(reg, value);
            assert_eq!(CodecOnlyI2c::open(&io).err(), Some(SocError::NoDevice));
            assert_eq!(io.0.writes(), [(PMU_CRU + 0x184, 0x0003_0000)]);
        }
    }

    #[test]
    fn the_speaker_check_hears_which_level_turns_the_amplifier_on() {
        let supplies: [u8; 18] = std::array::from_fn(|n| 0x40 + n as u8);
        // They share the sound's ring, so one after the other.
        // With the amplifier's pad as the loader left it, its level and its direction, and as it ends.
        type Pad = (u32, u32);
        let cases: [(fn(&mut TalkingHead), &str, &str, Pad, Pad); 6] = [(|_| (), "true", "off(low)", (1, 1), (0, 1)), (|head| head.on_at = Some(false), "false", "off(high)", (0, 0), (1, 1)),
            (|head| head.on_at = None, "inconclusive", "restored_initial", (0, 0), (0, 0)), (|head| head.on_at = None, "inconclusive", "restored_initial", (1, 1), (1, 1)),
            (|head| head.on_at = None, "inconclusive", "restored_initial", (0, 1), (0, 1)), (|head| head.mic_is_dead = true, "inconclusive", "restored_initial", (1, 1), (1, 1))];
        for (change, polarity, state, found, left) in cases {
            let io = talking_head(change);
            (io.0.set(AMP, found.0 << 8), io.0.set(AMP + 8, found.1 << 8));
            let seen = speaker_check::check(&io);
            let line = seen.to_string();
            assert!(line.starts_with("pmic_drift=0/18 pmic=[40, 41, ") && line.ends_with(&format!(" underruns=0 overruns=0 amp_active_high={polarity} stopped=ok amp_state={state}")), "{line}");
            assert!(seen.is_sound());
            assert_eq!(seen.supplies, [Some(supplies); 2]);
            assert!((1_400_000..2_600_000).contains(&io.now_us()), "{}", io.now_us());
            // The codec is muted, the transmitter and the microphones stand still, the port is as it was.
            let head = io.0.dev.borrow();
            assert_eq!((head.chip[0x38] & 1, io.0.get(I2S + 0x1c), io.0.get(PDM) & 4), (1, 0, 0));
            assert_eq!((io.0.get(AMP) >> 8 & 1, io.0.get(AMP + 8) >> 8 & 1), left, "{line}");
            assert_eq!(head.pad_at_dac_off.last(), Some(&(polarity == "false")), "a known amplifier is off before the codec, an unknown one is left alone until after it");
            assert_eq!(io.0.get(I2C0 + i2c::CLKDIV), 0x0011_0012);
            let gate = io.0.writes().iter().position(|w| *w == (CRU + 0x37c, 0x000c_0000)).unwrap();
            assert!(gate < io.0.writes().iter().position(|w| w.0 == AMP).unwrap(), "GPIO1 has its clock before its first write");
        }
        let io = talking_head(|head| head.drifts = Some(0xbb));
        let line = speaker_check::check(&io).to_string();
        assert!(line.starts_with("pmic_drift=1/18 ") && line.contains(" CHANGED bb:44->45"), "{line}");
        assert!(!speaker_check::check(&talking_head(|head| head.drifts = Some(0xbb))).is_sound());
        // A codec that does not take its power-down: do not restore the pad while mute is unconfirmed, and bar audio.
        let io = talking_head(|head| head.refuses = Some(0x3d));
        (io.0.set(AMP, 1 << 8), io.0.set(AMP + 8, 1 << 8));
        let seen = speaker_check::check(&io);
        assert!(seen.to_string().ends_with(" failed: Audio(I2c(Nak)) stopped=err(I2c(Nak)) amp_state=left_after_stop_error"), "{seen}");
        assert!(!seen.is_sound() && seen.drift() == Some(0));
        assert_eq!((io.0.get(AMP), io.0.get(AMP + 8), io.0.get(I2S + 0x1c), io.0.dev.borrow().chip[0x38] & 1), (0, 1 << 8, 0, 1));
        // Without a proven chip on the bus, neither it nor the amplifier is touched.
        for (change, text) in [((|head| head.is_absent = true) as fn(&mut TalkingHead), "pmic_drift=unknown failed: Chip(I2c(Nak)) never started"),
            (|head| head.chip[0xed] = 0x81, "pmic_drift=unknown failed: Chip(WrongChip { name: 129, version: 149 }) never started")] {
            let io = talking_head(change);
            let seen = speaker_check::check(&io);
            assert_eq!((seen.to_string().as_str(), seen.is_sound()), (text, true), "nothing was switched on");
            assert!(io.0.dev.borrow().written.is_empty() && io.0.writes_to(AMP).is_empty());
        }
        let io = talking_head(|_| ());
        io.0.set(gpio::BASES[1] + gpio::VERSION, 1);
        assert_eq!(speaker_check::check(&io).to_string(), "pmic_drift=unknown failed: Pins(NoDevice) never started");
        assert_eq!(io.0.writes(), [(CRU + 0x37c, 0x000c_0000)]);
    }

    use super::lines::live_speaker::{Host as SpeakerHost, Lifecycle, Live, LiveSpeaker};
    use microduck_runtime::AudioStream;

    type HeadIo = &'static Timed<TalkingHead>;
    /// What happens on the other threads, with the time in ms. True wakes the speaker's thread.
    type Meanwhile = Box<dyn FnMut(u64) -> bool>;

    /// The kernel around the speaker's thread. While that sleeps, I2S1's line interrupts the boot core.
    struct Desk {
        io: HeadIo,
        live: &'static Live<HeadIo>,
        unmasked: std::cell::Cell<bool>,
        /// The line never gets to the core, or stays up whatever the device does.
        is_cut: bool,
        is_stuck: std::cell::Cell<bool>,
        /// Whoever waits for the end of a stop was woken so often.
        wakes: std::cell::Cell<u32>,
        others: std::cell::RefCell<Meanwhile>,
    }

    impl SpeakerHost for &Desk {
        fn now_ns(&self) -> u64 { self.io.now_us() * 1000 }
        fn sleep(&self, ns: u64) {
            let end_us = self.io.now_us().saturating_add(ns.div_ceil(1000));
            while self.io.now_us() < end_us {
                self.io.delay_us(100);
                let regs = |off| self.io.0.get(I2S + off);
                // Until the line is low or masked.
                for n in 0.. {
                    let is_up = self.io.0.dev.borrow().speaker.len() as u32 <= regs(0x14) >> 4 & 0x1f && regs(0x14) & 1 != 0 || regs(0x18) & 2 != 0;
                    if !self.unmasked.get() || self.is_cut || !(is_up || self.is_stuck.get()) { break; }
                    assert!(n <= 17, "the line holds the boot core");
                    if self.live.interrupt(|| self.unmasked.set(false)) { return; }
                }
                if self.others.borrow_mut()(self.io.now_us() / 1000) { return; }
            }
        }
        fn wake_stopper(&self, resting: &std::sync::atomic::AtomicU32) {
            assert!(resting.load(std::sync::atomic::Ordering::Relaxed) == 1 && !self.unmasked.get(), "woken once everything is off");
            self.wakes.set(self.wakes.get() + 1);
        }
        fn mask(&self) { self.unmasked.set(false); }
        fn unmask(&self) { self.unmasked.set(true); }
    }

    fn desk(change: fn(&mut TalkingHead)) -> Desk {
        Desk { io: Box::leak(Box::new(talking_head(change))), live: Box::leak(Box::new(Live::new())), unmasked: false.into(), is_cut: false, is_stuck: false.into(), wakes: 0.into(), others: std::cell::RefCell::new(Box::new(|_| false)) }
    }

    /// Off, in order: the pad low ahead of the DAC, the codec muted, the transmitter and its line silent.
    fn assert_off(desk: &Desk) {
        let (io, head) = (&desk.io.0, desk.io.0.dev.borrow());
        assert_eq!((io.get(AMP) >> 8 & 1, io.get(AMP + 8) >> 8 & 1, head.chip[0x38] & 1, io.get(I2S + 0x1c), desk.unmasked.get()), (0, 1, 1, 0, false));
        assert!(head.pad_at_dac_off.iter().all(|pad| !pad));
        assert_eq!(io.get(I2C0 + i2c::CLKDIV), 0x0011_0012, "the port is as it was");
    }

    #[test]
    fn the_robot_says_all_it_is_told_and_goes_off_by_itself() {
        let desk = desk(|_| ());
        let mut voice = LiveSpeaker::new(desk.live, || ());
        assert!(!voice.has_speaker() && voice.play(&[1; 320]) == 0, "nobody has found the codec yet");
        let mut speaker = Lifecycle::new(desk.live, desk.io, &desk).unwrap();
        assert!(voice.has_speaker() && desk.io.0.dev.borrow().written.is_empty(), "the codec was only read");
        assert_eq!((desk.io.0.get(AMP) >> 8 & 1, desk.io.0.get(AMP + 8) >> 8 & 1), (0, 1));

        // 400 ms of speech in frames of 20 ms. The first wakes the thread, which only then turns anything on.
        let mut frames = 0;
        *desk.others.borrow_mut() = Box::new(move |ms| {
            if frames == 20 || ms < 1_000 + 20 * frames { return false; }
            frames += 1;
            assert_eq!(voice.play(&[2_000; 320]), 320);
            frames == 1
        });
        let session = speaker.serve().unwrap();
        assert!(session.is_sound() && session.played.is_ok(), "{session}");
        assert!(session.to_string().ends_with(" underruns=0 pmic_drift=Some(0)/18 stopped=Some(Ok(()))"), "{session}");
        {
            let head = desk.io.0.dev.borrow();
            let first = head.aloud.iter().position(|&sample| sample != 0).unwrap();
            let said = head.aloud.iter().filter(|&&sample| sample != 0).count();
            assert!(first >= 2_400, "the amplifier had its 50 ms: {first}");
            assert!((19_190..=19_200 + 260).contains(&said), "all 6,400 samples, three frames each: {said}");
            assert!(head.aloud.windows(2).all(|two| (two[0] - two[1]).abs() <= 24), "no click");
            let ms = desk.io.now_us() / 1000 - 1_000;
            assert!((3_500..4_200).contains(&ms), "on for the 0.5 s of the talk, 3 s and at most one look more: {ms}");
        }
        assert_off(&desk);
    }

    #[test]
    fn a_hush_and_a_stop_end_the_talk_and_the_next_word_is_whole() {
        let desk = desk(|_| ());
        let mut voice = LiveSpeaker::new(desk.live, || ());
        let mut speaker = Lifecycle::new(desk.live, desk.io, &desk).unwrap();
        let (live, mut step) = (desk.live, 0);
        voice.play(&[2_000; 8_000]);
        *desk.others.borrow_mut() = Box::new(move |ms| {
            let (at, what): (u64, fn(&mut LiveSpeaker<HeadIo>, &Live<HeadIo>) -> bool) = match step {
                0 => (300, |voice, _| { voice.hush_speaker(); voice.play(&[-1_000; 640]); false }),
                1 => (600, |voice, _| { voice.play(&[2_000; 8_000]); false }),
                2 => (700, |_, live| { assert!(!live.stop()); true }),
                3 => (800, |_, live| { assert!(live.stop(), "off within 100 ms"); false }),
                // A word after a stop ends it. Nothing of what was stopped comes back.
                4 => (900, |voice, _| { voice.play(&[500; 640]); true }),
                _ => return false,
            };
            if ms < at { return false; }
            step += 1;
            what(&mut voice, live)
        });
        let stopped = speaker.serve().unwrap();
        assert!(stopped.is_sound() && stopped.played.is_ok() && desk.io.now_us() < 800_000 && desk.wakes.get() == 1, "{stopped}");
        assert_off(&desk);
        {
            let mut head = desk.io.0.dev.borrow_mut();
            let word = head.aloud.iter().filter(|&&sample| sample < 0).count();
            assert!((1_900..=1_920 + 260).contains(&word), "the word behind the hush is whole: {word}");
            let old = head.aloud.iter().position(|&sample| sample < 0).unwrap();
            assert!(old < 2_400 + 48 * 300, "and comes at once: {old}");
            assert!(head.aloud.windows(2).all(|two| (two[0] - two[1]).abs() <= 24), "no click");
            head.aloud.clear();
        }
        let next = speaker.serve().unwrap();
        assert!(next.is_sound() && next.played.is_ok(), "{next}");
        assert_eq!(desk.io.0.dev.borrow().aloud.iter().max(), Some(&500));
        assert_off(&desk);
    }

    #[test]
    fn a_speaker_with_a_fault_goes_off_and_one_that_touched_a_supply_stays_off() {
        // The interrupt does not come: that is found ahead of the amplifier. Three in a row are enough.
        let cut = Desk { is_cut: true, ..desk(|_| ()) };
        let mut voice = LiveSpeaker::new(cut.live, || ());
        let mut speaker = Lifecycle::new(cut.live, cut.io, &cut).unwrap();
        for n in 1..=3 {
            assert!(voice.play(&[2_000; 640]) == 640);
            let session = speaker.serve().unwrap();
            assert!(session.is_sound() && session.to_string().ends_with(" failed: Audio(TransmitterStalled)"), "{session}");
            assert_eq!(voice.has_speaker(), n < 3);
            assert_off(&cut);
        }
        assert!(speaker.serve().is_none() && voice.play(&[1; 320]) == 0 && cut.io.0.dev.borrow().aloud.is_empty());

        // The line stays up in the middle of a word. The boot core gets away, and the next word plays.
        let stuck: &'static Desk = Box::leak(Box::new(desk(|_| ())));
        let mut voice = LiveSpeaker::new(stuck.live, || ());
        let mut speaker = Lifecycle::new(stuck.live, stuck.io, stuck).unwrap();
        voice.play(&[2_000; 8_000]);
        *stuck.others.borrow_mut() = Box::new(|ms| {
            stuck.is_stuck.set((300..310).contains(&ms));
            false
        });
        let session = speaker.serve().unwrap();
        assert!(session.is_sound() && session.to_string().ends_with(" failed: Audio(InterruptStuck)"), "{session}");
        assert_off(stuck);
        voice.play(&[700; 640]);
        stuck.io.0.dev.borrow_mut().aloud.clear();
        assert!(speaker.serve().unwrap().played.is_ok() && voice.has_speaker());
        assert_eq!(stuck.io.0.dev.borrow().aloud.iter().max(), Some(&700));

        // A supply that changed, or a codec that does not go off, is the end of it.
        for change in [(|head| head.drifts = Some(0xbb)) as fn(&mut TalkingHead), |head| head.refuses = Some(0x3d)] {
            let desk = desk(change);
            let mut voice = LiveSpeaker::new(desk.live, || ());
            let mut speaker = Lifecycle::new(desk.live, desk.io, &desk).unwrap();
            voice.play(&[2_000; 640]);
            assert!(!speaker.serve().unwrap().is_sound() && !voice.has_speaker() && speaker.serve().is_none());
            assert_eq!((desk.io.0.get(AMP) >> 8 & 1, desk.io.0.get(I2S + 0x1c), desk.unmasked.get(), desk.live.stop()), (0, 0, false, true));
        }

        // Without a proven chip there is no speaker, and nothing was written to it.
        for change in [(|head| head.is_absent = true) as fn(&mut TalkingHead), |head| head.chip[0xed] = 0x81] {
            let desk = desk(change);
            let voice = LiveSpeaker::new(desk.live, || ());
            assert!(Lifecycle::new(desk.live, desk.io, &desk).is_err() && !voice.has_speaker());
            assert!(desk.io.0.dev.borrow().written.is_empty() && desk.io.0.get(AMP) >> 8 & 1 == 0);
        }
    }

    use super::lines::live_mic::{self, LiveAudio, LiveMic};
    use duck_ctl::wire::Message;
    use makepad_os_core::net_proto::Endpoint;
    use microduck_runtime::{io::SESSION_US, Bridge, DuckTransport, IoCore, NoCamera};

    /// The kernel around the microphones, whose line interrupts the boot core as time passes.
    struct Ears {
        io: HeadIo,
        live: &'static live_mic::Live<HeadIo>,
        unmasked: std::cell::Cell<bool>,
        is_cut: std::cell::Cell<bool>,
        is_stuck: std::cell::Cell<bool>,
        /// How often the Wi-Fi thread was woken.
        wakes: std::cell::Cell<u32>,
    }

    impl live_mic::Host for &Ears {
        fn now_ns(&self) -> u64 { self.io.now_us() * 1000 }
        fn sleep(&self, ns: u64) {
            for _ in 0..ns.div_ceil(100_000) {
                self.io.delay_us(100);
                let regs = |off| self.io.0.get(PDM + off);
                // Until the line is low or masked.
                for n in 0.. {
                    let level = self.io.0.dev.borrow().mic.len() as u32;
                    let is_up = regs(0x1c) & 1 != 0 && level > regs(0x14) >> 8 & 0x7f || regs(0x1c) & regs(0x24) & 2 != 0;
                    if !self.unmasked.get() || self.is_cut.get() || !(is_up || self.is_stuck.get()) { break; }
                    assert!(n <= 17, "the line holds the boot core");
                    if self.live.interrupt(|| self.unmasked.set(false)) { self.wakes.set(self.wakes.get() + 1); }
                }
            }
        }
        fn mask(&self) { self.unmasked.set(false); }
        fn unmask(&self) { self.unmasked.set(true); }
    }

    fn ears(change: fn(&mut TalkingHead)) -> &'static Ears {
        Box::leak(Box::new(Ears { io: Box::leak(Box::new(talking_head(change))), live: Box::leak(Box::new(live_mic::Live::new())), unmasked: false.into(), is_cut: false.into(), is_stuck: false.into(), wakes: 0.into() }))
    }

    impl Ears {
        /// The receiver and the microphones' clock run, and the line is open.
        fn is_open(&self) -> bool {
            let is_open = self.unmasked.get();
            assert_eq!((self.io.0.get(PDM) & 4 != 0, self.io.0.get(PDM + 0x0c) & 1 << 5 != 0), (is_open, is_open));
            is_open
        }
        fn pass(&'static self, ms: u64) { live_mic::Host::sleep(&self, ms * 1_000_000); }
    }

    /// One driver's datagrams, and what the duck answered.
    #[derive(Default)]
    struct Driver { said: std::collections::VecDeque<Vec<u8>>, heard: Vec<i16>, frames: usize, others: usize, is_gone: bool }

    impl Driver {
        fn say(&mut self, message: Message) {
            let mut bytes = [0; 64];
            let len = message.encode_into(&mut bytes).unwrap();
            self.said.push_back(bytes[..len].to_vec());
        }
    }

    impl DuckTransport for Driver {
        fn receive(&mut self, take: &mut dyn FnMut(&Endpoint, &[u8])) -> bool {
            self.said.pop_front().inspect(|bytes| take(&Endpoint::new([2; 6], [192, 0, 2, 9], 7788), bytes)).is_some()
        }
        fn send(&mut self, _: &Endpoint, datagram: &[u8]) -> bool {
            match Message::decode(datagram) {
                Ok(Some((Message::Mic16k(pcm), _))) => {
                    self.heard.extend(pcm.iter().map(|sample| i16::from_le_bytes(*sample)));
                    self.frames += 1;
                }
                _ => self.others += 1,
            }
            true
        }
        fn is_up(&self) -> bool { !self.is_gone }
    }

    #[test]
    fn a_driver_that_listens_hears_what_the_robot_hears() {
        let desk = ears(|_| ());
        let mut audio = LiveAudio { speaker: LiveSpeaker::new(Box::leak(Box::new(Live::new())), || ()), mic: LiveMic::new(desk.live, desk) };
        let (mut bridge, mut driver) = (Bridge::new(), Driver::default());
        let mut core = IoCore::new(bridge.split().0);
        let mut poll = |driver: &mut Driver, audio: &mut _| core.poll(desk.io.now_us(), &mut [driver], audio, &mut NoCamera);
        // Before the check there is no microphone to be opened.
        driver.say(Message::Listen(true));
        poll(&mut driver, &mut audio);
        assert!(!audio.has_mic() && driver.others == 1 && desk.io.0.writes().is_empty(), "refused, and no register touched");

        // The mock's clock also passes with each register access, so the second is a little longer.
        let check = desk.live.check(desk.io, &desk).unwrap();
        let line = check.to_string();
        let frames: u32 = line.strip_prefix("mic 1s: frames=").and_then(|rest| rest.split(' ').next()).unwrap().parse().unwrap();
        assert!(check.is_sound() && (15_900..=16_400).contains(&frames) && line.contains(" overruns=0 L=[-2..2, ") && line.ends_with(" mclk=297000000 Hz, rate=16000 Hz"), "{line}");
        assert!(audio.has_mic() && !desk.is_open() && desk.wakes.get() == 0, "off until somebody listens");
        assert!(desk.live.check(desk.io, &desk).is_none(), "the receiver has one owner");

        // 200 ms, each frame sent as soon as the interrupt says that it is there, and no sample is missing.
        driver.say(Message::Listen(true));
        poll(&mut driver, &mut audio);
        assert!(desk.is_open() && driver.frames == 0);
        for _ in 0..200 {
            let wakes = desk.wakes.get();
            desk.pass(1);
            if desk.wakes.get() != wakes { poll(&mut driver, &mut audio); }
        }
        assert!((9..=10).contains(&driver.frames) && driver.heard.len() == 320 * driver.frames, "{}", driver.frames);
        assert!(driver.heard.windows(2).all(|two| (two[1] - two[0]).rem_euclid(5) == 1), "one after the other");

        // To close it ends the sound at once.
        driver.say(Message::Listen(false));
        poll(&mut driver, &mut audio);
        let (frames, recorded) = (driver.frames, desk.io.0.dev.borrow().frames);
        desk.pass(100);
        poll(&mut driver, &mut audio);
        assert!(!desk.is_open() && driver.frames == frames && desk.io.0.dev.borrow().frames == recorded);

        // The Wi-Fi thread is away: the interrupt closes the microphones after 256 ms, and then the driver hears the present.
        driver.say(Message::Listen(true));
        poll(&mut driver, &mut audio);
        desk.pass(250);
        assert!(desk.is_open());
        desk.pass(50);
        assert!(!desk.is_open() && audio.has_mic());
        poll(&mut driver, &mut audio);
        assert!(desk.is_open() && driver.frames == frames, "nothing old");
        desk.pass(30);
        poll(&mut driver, &mut audio);
        assert_eq!(driver.frames, frames + 1);

        // Closed ahead of an image that is not written after all, they open again. A second stop finds nothing to do.
        assert!(desk.live.close(&desk).is_some_and(|closed| closed.is_ok()) && !desk.is_open() && desk.live.close(&desk).is_none());
        poll(&mut driver, &mut audio);
        assert!(desk.is_open());

        // The driver leaves, or falls silent.
        driver.is_gone = true;
        poll(&mut driver, &mut audio);
        assert!(!desk.is_open());
        driver.is_gone = false;
        driver.say(Message::Listen(true));
        poll(&mut driver, &mut audio);
        assert!(desk.is_open());
        for _ in 0..=SESSION_US / 50_000 { desk.pass(50); poll(&mut driver, &mut audio); }
        assert!(!desk.is_open() && audio.has_mic());
    }

    #[test]
    fn microphones_with_a_fault_are_not_offered() {
        // Dead ones, a line that does not come, and a receiver that gives half the rate whatever it is told.
        for (change, is_cut) in [((|head| head.mic_is_dead = true) as fn(&mut TalkingHead), false), (|_| (), true)] {
            let desk = ears(change);
            desk.is_cut.set(is_cut);
            let check = desk.live.check(desk.io, &desk).unwrap();
            assert!(!check.is_sound() && check.to_string().starts_with("mic 1s: frames=0 ") && !desk.live.has_mic() && !desk.is_open(), "{check}");
        }
        let desk = ears(|head| head.is_slow = true);
        let check = desk.live.check(desk.io, &desk).unwrap();
        assert!(!check.is_sound() && !desk.live.has_mic() && check.to_string().starts_with("mic 1s: frames=8"), "{check}");
        // Another block: nothing is written to it.
        let desk = ears(|head| head.is_no_pdm = true);
        let check = desk.live.check(desk.io, &desk).unwrap();
        assert!(!check.is_sound() && check.to_string().contains(" failed: WrongController") && desk.io.0.writes_to(PDM).is_empty(), "{check}");

        // A line that stays up while somebody listens: the boot core gets away, and the microphones are off for good.
        let desk = ears(|_| ());
        assert!(desk.live.check(desk.io, &desk).unwrap().is_sound());
        let mut mic = LiveMic::new(desk.live, desk);
        mic.set_listening(true);
        desk.pass(10);
        desk.is_stuck.set(true);
        desk.pass(1);
        assert!(!desk.is_open() && !mic.has_mic() && desk.wakes.get() == 1, "the Wi-Fi thread hears of it");
        assert!(!mic.read(&mut [0; 320]));
        mic.set_listening(false);
        mic.set_listening(true);
        assert!(!desk.is_open() && !mic.read(&mut [0; 320]));
    }

    #[test]
    fn a_doubtful_chime_says_nothing_about_the_amplifier() {
        let level = |mean_square| Level { mean_square, peak: 0, frames: 3_200 };
        let heard = |high, low| Heard { before: level(900), high: level(high), low: level(low), after: level(1_000), underruns: 0, overruns: 0 };
        for (high, low, expected) in [(4_000, 1_000, Some(true)), (1_000, 4_000, Some(false)), (3_999, 1_000, None), (4_000, 1_001, None), (9_000, 9_000, None), (900, 900, None)] {
            assert_eq!(heard(high, low).amp_active_high(), expected, "{high} {low}");
        }
        let good = heard(9_000, 900);
        assert_eq!(Heard { underruns: 1, ..good }.amp_active_high(), None);
        assert_eq!(Heard { overruns: 1, ..good }.amp_active_high(), None);
        for (frames, expected) in [(speaker_check::MIN_FRAMES, Some(true)), (speaker_check::MIN_FRAMES - 1, None), (0, None)] {
            for stalls in [|h: &mut Heard| &mut h.before, |h| &mut h.high, |h| &mut h.low, |h| &mut h.after] as [fn(&mut Heard) -> &mut Level; 4] {
                let mut heard = good;
                stalls(&mut heard).frames = frames;
                assert_eq!(heard.amp_active_high(), expected, "{frames} of 3,200 frames");
            }
        }
        assert_eq!(Heard { before: level(0), high: level(3), low: level(0), after: level(0), ..good }.amp_active_high(), None, "a few counts are no sound");
        assert_eq!(Level { mean_square: 861, peak: 92, frames: 3_200 }.to_string(), "(rms=29.3 peak=92 frames=3200)");
    }

    /// UART3 before anyone has set it up. Nobody may touch it while its clock may be off or it is in reset.
    struct Untouched3 { readable: bool }

    impl MockDevice for Untouched3 {
        fn read(&mut self, _regs: &mut MockRegs, addr: u64) -> Option<u32> {
            let reg = addr.checked_sub(wiring::SERVO_BUS).filter(|&reg| reg < 0x1_0000)?;
            assert!(self.readable, "{reg:#x} read without a clock or in reset");
            Some(match reg { uart::LCR => 3, uart::USR => 6, _ => panic!("{reg:#x} read") })
        }
        fn write(&mut self, _regs: &mut MockRegs, addr: u64, _v: u32) -> bool { panic!("{addr:#x} written") }
    }

    #[test]
    fn the_boot_only_looks_at_the_servo_bus() {
        let (gates, resets) = (CRU + 0x370, CRU + 0x464);
        // As after a reset: the crystal, and the pads still GPIOs, both high.
        let untouched = |readable| {
            let io = soc(Untouched3 { readable });
            io.set(CRU + 0x1e0, 2 << 12);
            io.set(gpio::BASES[3] + gpio::LEVEL, 1 << 15 | 1 << 16);
            io
        };
        let io = untouched(true);
        assert_eq!(wiring::servo_bus_state(&io).to_string(),
            "nothing sent, gates open=true reset=false select=0x2000 frac=0x0 sclk=xin24m set_for_1mbaud=false, \
            USB PHY clocks on=true (usb480m PLL state: no known register), connected=false, pads TX=1 RX=1, LCR=0x3 USR=0x6");
        assert_eq!(io.writes(), []);
        // What the loader left, and what the stock system runs: 480 MHz over 30.
        for (select, clock, is_set) in [(0x200b, "xin24m", false), (0x021d, "usb480m/30", true), (0x021c, "usb480m/29", false), (0x001d, "gpll/30", false),
            (0x121d, "usb480m/30*frac", false), (0x321d, "reserved", false)] {
            let io = untouched(select >> 12 == 2);
            (io.set(CRU + 0x1e0, select), io.set(CRU + 0x1e4, 0x0001_0002));
            let seen = wiring::servo_bus_state(&io);
            assert!(seen.to_string().contains(&format!("select={select:#x} frac=0x10002 sclk={clock} set_for_1mbaud={is_set}, ")), "{seen}");
            for (reg, bits) in [(gates, 0x20), (resets, 4), (CRU + 0x388, 0x80)] {
                let io = untouched(false);
                (io.set(CRU + 0x1e0, 0x021d), io.set(reg, bits));
                assert!(!wiring::servo_bus_state(&io).is_set_for_1m(), "{reg:#x}");
            }
        }

        // Another port's gate does not matter, each of its own does.
        io.set(gates, 0xff0f);
        assert!(wiring::servo_bus_state(&io).port.is_some());
        for (reg, bits) in [(gates, 0x10), (gates, 0x20), (gates, 0x80), (resets, 4), (resets, 8)] {
            let io = untouched(false);
            io.set(reg, bits);
            let seen = wiring::servo_bus_state(&io);
            assert_eq!((seen.gates_open, seen.held_in_reset, seen.port), (reg != gates, reg == resets, None), "{reg:#x} {bits:#x}");
            assert!(seen.to_string().ends_with(", port not read"));
        }
        // The fractional clock behind its closed gate, then with every gate open each source but the crystal.
        for (select, gate) in [(0x1000, 0x40), (0x1000, 0), (0, 0), (0x0100, 0), (0x0200, 0), (0x3000, 0)] {
            let io = untouched(false);
            io.set(CRU + 0x1e0, select);
            io.set(gates, gate);
            let seen = wiring::servo_bus_state(&io);
            assert_eq!((seen.gates_open, seen.held_in_reset, seen.clock_select, seen.port), (true, false, select, None), "{select:#x} {gate:#x}");
            assert!(seen.to_string().ends_with(", port not read"));
            assert_eq!(io.writes(), []);
        }

        let io = untouched(true);
        io.set(CRU + 0x37c, 0x00c0);
        io.set(CRU + 0x388, 0x80);
        for (reg, value) in [(0x30c, 0x1000), (0x4c, 0x4000), (0x50, 0x0004)] { io.set(pinmux::SYS_GRF + reg, value); }
        let seen = wiring::servo_bus_state(&io);
        assert_eq!((seen.pads, seen.usb_phy_clocked, seen.connected), (None, false, true));
        assert_eq!(io.writes(), []);
    }

    /// Notes every read, and refuses the NPU, the RGA and every write.
    #[derive(Default)]
    struct NpuAlone { reads: Vec<u64> }

    impl MockDevice for NpuAlone {
        fn read(&mut self, _regs: &mut MockRegs, addr: u64) -> Option<u32> {
            assert!(!(0xfde4_0000..0xfde5_0000).contains(&addr), "the NPU was read at {addr:#x}");
            assert!(!(0xfdeb_0000..0xfdec_0000).contains(&addr), "the RGA was read at {addr:#x}");
            self.reads.push(addr);
            None
        }
        fn write(&mut self, _regs: &mut MockRegs, addr: u64, _v: u32) -> bool { panic!("{addr:#x} written") }
    }

    #[test]
    fn the_boot_looks_at_the_npus_power_and_clocks_and_never_at_the_npu() {
        let survey = |set: &[(u64, u32)]| {
            let io = soc(NpuAlone::default());
            for &(reg, value) in set { io.set(reg, value); }
            let seen = npu::survey(&io);
            assert_eq!(io.dev.borrow().reads, [0xfdd9_0050, 0xfdd9_0060, 0xfdd9_0068, 0xfdd9_0098, 0xfdd9_00a0,
                0xfdd2_011c, 0xfdd2_0120, 0xfdd2_030c, 0xfdd2_0310, 0xfdd2_0408]);
            assert_eq!(io.writes(), []);
            seen
        };
        // Everything allows a read of the NPU as far as anyone knows, and still there is none.
        let clear = [0x50, 0x60, 0x68, 0x98, 0xa0].map(|reg| (PMU + reg, 0)).into_iter()
            .chain([0x11c, 0x120, 0x30c, 0x310, 0x408].map(|reg| (CRU + reg, 0))).collect::<Vec<_>>();
        assert_eq!(survey(&clear).to_string(), "powered=true reset_asserted=false power_raw=[0, 0] bus_idle_raw=[0, 0, 0] clk_sel_raw=[0, 0] \
            clk_gate_con03_raw=0x0 clk_gate_con04_raw=0x0 softrst_con02_raw=0x0 version: skipped (PMU+CRU-only Trial 8; BusGate locked)");

        // Each register shows in its own place.
        let marked = [(PMU + 0x50, 0x11), (PMU + 0x60, 0x12), (PMU + 0x68, 0x13), (PMU + 0x98, 0x3ff), (PMU + 0xa0, 0x15), (CRU + 0x11c, 0x8180),
            (CRU + 0x120, 0x21), (CRU + 0x30c, 0x1ff), (CRU + 0x310, 0x1f), (CRU + 0x408, 0x1800)];
        assert_eq!(survey(&marked).to_string(), "powered=false reset_asserted=true power_raw=[3ff, 15] bus_idle_raw=[11, 12, 13] clk_sel_raw=[8180, 21] \
            clk_gate_con03_raw=0x1ff clk_gate_con04_raw=0x1f softrst_con02_raw=0x1800 version: skipped (PMU+CRU-only Trial 8; BusGate locked)");

        // Only the NPU's own power and reset bits are decoded, each of them alone.
        for bit in 0..16 {
            for reg in [0x98, 0xa0] { assert_eq!(survey(&[(PMU + reg, 1 << bit)]).powered(), bit != 1, "{reg:#x} bit {bit}"); }
            assert_eq!(survey(&[(CRU + 0x408, 1 << bit)]).reset_asserted(), (8..=12).contains(&bit), "bit {bit}");
        }
    }

    const EMMC: u64 = 0xfe31_0000;
    const DISK: u64 = 122_388_480;
    const P5: u64 = 98_304;
    const LOG_SECTORS: usize = 128;
    /// Records in the file, and the text in each.
    const RECORDS: u64 = 126;
    const TEXT: usize = 480;
    /// The interrupt status of a command nobody answers.
    const SILENCE: u32 = 0x1_8000;

    /// The eMMC behind its controller, in the state the loader leaves it. It panics on every command
    /// but the five the log may use.
    pub struct Emmc {
        /// The sectors that are not all zero.
        disk: std::collections::BTreeMap<u64, [u8; 512]>,
        ext_csd: [u8; 512],
        address: u32,
        commands: Vec<(u32, u32)>,
        /// Whether a register of the controller was read or written.
        touched: bool,
        /// The transfer under way, and its bytes so far.
        target: Option<u64>,
        data: Vec<u8>,
        /// This command from this occurrence on ends with this interrupt status, 0 for never.
        fail: Option<(u32, usize, u32)>,
        /// Answers of "still programming" after each write.
        busy: u32,
        programming: u32,
        /// What the card reports in its next answer to this command.
        verdict: (u32, u32),
        /// How often the lines read as in use before each command.
        drag: u32,
        dragged: u32,
        /// The lines never leave their reset.
        stuck: bool,
        /// The watchdog does not start.
        no_watchdog: bool,
        /// Another core fails during this write.
        failure: Option<(usize, std::rc::Rc<Latch>)>,
        /// What the other cores do during the next command `at`, a write unless told otherwise.
        meanwhile: Option<fn()>,
        at: u32,
        /// This sector keeps something else than what is written to it.
        worn: Option<u64>,
        /// The controller does not tell of the data of the next read with this command, or of the end of the next write.
        silent: Option<u32>,
        /// The card stays in a transfer that the host leaves, until CMD12 ends it.
        keeps: bool,
        /// The state it is in then, and for how many questions: after those it has ended the block by itself.
        left: Option<(u32, u32)>,
    }

    impl Emmc {
        fn new() -> Self {
            let mut ext_csd = [0; 512];
            ext_csd[212..216].copy_from_slice(&(DISK as u32).to_le_bytes());
            Self { disk: Default::default(), ext_csd, address: 1, commands: vec![], touched: false, target: None, data: vec![], fail: None, busy: 2,
                programming: 0, verdict: (0, 0), drag: 0, dragged: 0, stuck: false, no_watchdog: false, failure: None, meanwhile: None, at: 24, worn: None, silent: None, keeps: false, left: None }
        }
        fn count(&self, index: u32) -> usize { self.commands.iter().filter(|c| c.0 == index).count() }
        fn written(&self) -> Vec<u64> { self.commands.iter().filter(|c| c.0 == 24).map(|c| u64::from(c.1)).collect() }
        fn sector(&mut self, lba: u64) -> &mut [u8; 512] { self.disk.entry(lba).or_insert([0; 512]) }
        /// Bytes of p5.
        fn put(&mut self, at: u64, bytes: &[u8]) {
            for (at, &b) in (at..).zip(bytes) { self.sector(P5 + at / 512)[(at % 512) as usize] = b; }
        }
        fn get(&self, at: u64, len: u64) -> Vec<u8> {
            (at..at + len).map(|at| self.disk.get(&(P5 + at / 512)).map_or(0, |s| s[(at % 512) as usize])).collect()
        }
        /// The records with a right CRC in their place, by generation: that, the boot, where the
        /// text starts in the boot's, the reason, the ticks and the text.
        fn records(&self, start: u64) -> Vec<(u32, u32, u32, u16, u32, Vec<u8>)> {
            let mut found: Vec<_> = (start + 1..=start + RECORDS).filter_map(|lba| {
                let mut s = *self.disk.get(&lba)?;
                let word = |at: usize| u32::from_le_bytes(s[at..at + 4].try_into().unwrap());
                let (words, crc) = ([4, 8, 12, 16, 24].map(word), word(28));
                s[28..32].fill(0);
                let sound = s[..4] == *b"MKPR" && crc == crc32_ieee(&s) && start + 1 + u64::from(words[0]) % RECORDS == lba;
                sound.then(|| (words[0], words[1], words[2], (words[3] >> 16) as u16, words[4], s[32..32 + (words[3] & 0xffff) as usize].to_vec()))
            }).collect();
            found.sort();
            found
        }
        /// The text of one boot, which must have no gap.
        fn text(&self, start: u64, boot: u32) -> Vec<u8> {
            let mut text: Vec<u8> = vec![];
            let mut first = None;
            for r in self.records(start).into_iter().filter(|r| r.1 == boot) {
                assert_eq!(r.2 as usize, *first.get_or_insert(r.2 as usize) + text.len(), "a gap");
                text.extend(r.5);
            }
            text
        }
    }

    impl LbaWrite for Emmc {
        fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
            for (lba, bytes) in (lba..).zip(buf.chunks_exact(512)) {
                if bytes.iter().any(|&b| b != 0) { self.sector(lba).copy_from_slice(bytes); } else { self.disk.remove(&lba); }
            }
            Ok(())
        }
    }

    impl MockDevice for Emmc {
        fn read(&mut self, regs: &mut MockRegs, addr: u64) -> Option<u32> {
            if !(EMMC..EMMC + 0x1_0000).contains(&addr) { return None; }
            self.touched = true;
            if addr == EMMC + 0x24 && self.dragged < self.drag {
                self.dragged += 1;
                return Some(1);
            }
            if addr != EMMC + 0x20 { return None; }
            let word = u32::from_le_bytes(self.data.drain(..4).as_slice().try_into().unwrap());
            if self.data.is_empty() { regs.set(EMMC + 0x30, regs.get(EMMC + 0x30) | 2); }
            Some(word)
        }
        fn write(&mut self, regs: &mut MockRegs, addr: u64, value: u32) -> bool {
            if !(EMMC..EMMC + 0x1_0000).contains(&addr) { return self.no_watchdog && addr == wdog::BASE; }
            self.touched = true;
            match addr - EMMC {
                0x0c => {
                    let (index, argument) = (value >> 24, regs.get(EMMC + 8));
                    self.commands.push((index, argument));
                    self.dragged = 0;
                    assert_eq!(regs.get(EMMC + 0x30), 0, "stale events");
                    let expected = match index {
                        8 | 17 => (0x3a, 0x10),
                        24 => (0x3a, 0),
                        13 => (0x1a, 0),
                        12 => (0xdb, 0),
                        _ => panic!("CMD{index}"),
                    };
                    assert_eq!((value >> 16 & 0xff, value & 0xffff), expected, "CMD{index}: PIO, one block");
                    if !matches!(index, 12 | 13) { assert_eq!(regs.get(EMMC + 4), 0x0001_7200); }
                    if let Some((_, latch)) = self.failure.as_ref().filter(|f| index == 24 && self.count(24) == f.0) { latch.set(Reason::Fatal); }
                    if let Some(meanwhile) = self.meanwhile.take_if(|_| index == self.at) { meanwhile(); }
                    if let Some((_, _, status)) = self.fail.filter(|f| f.0 == index && self.count(index) >= f.1) {
                        regs.set(EMMC + 0x30, status);
                        return true;
                    }
                    if index == 13 && argument != self.address << 16 {
                        regs.set(EMMC + 0x30, SILENCE);
                        return true;
                    }
                    let mut answer = 0x900;
                    if let Some((state, questions)) = self.left {
                        assert!(matches!(index, 12 | 13), "the card is in a transfer");
                        answer = state << 9;
                        self.left = Some((state, questions - 1)).filter(|left| index == 13 && left.1 > 0);
                    } else if index == 12 {
                        // There is nothing to stop: no answer, and the next one tells of it.
                        self.verdict = (13, 1 << 22);
                        regs.set(EMMC + 0x30, SILENCE);
                        return true;
                    }
                    if self.programming > 0 {
                        assert_eq!(index, 13, "the card is busy");
                        self.programming -= 1;
                        answer = 0xe00;
                    }
                    if self.verdict.0 == index { answer |= std::mem::take(&mut self.verdict).1; }
                    let mut events = 1;
                    // The card does not start a transfer it reports an error for.
                    match index {
                        _ if answer & !0x1f00 != 0 => {}
                        8 | 17 => {
                            self.data = if index == 8 { self.ext_csd } else { self.disk.get(&u64::from(argument)).copied().unwrap_or([0; 512]) }.to_vec();
                            if self.silent.take_if(|silent| *silent == index).is_none() { events |= 1 << 5; }
                        }
                        24 => {
                            self.target = Some(u64::from(argument));
                            events |= 1 << 4;
                        }
                        _ => {}
                    }
                    regs.set(EMMC + 0x10, answer);
                    regs.set(EMMC + 0x30, events);
                }
                0x20 => {
                    self.data.extend(value.to_le_bytes());
                    if self.data.len() == 512 {
                        let lba = self.target.take().expect("data without a write");
                        *self.sector(lba) = std::mem::take(&mut self.data).try_into().unwrap();
                        if self.worn == Some(lba) { self.sector(lba)[511] ^= 0x10; }
                        self.programming = self.busy;
                        if self.silent.take_if(|silent| *silent == 24).is_none() { regs.set(EMMC + 0x30, regs.get(EMMC + 0x30) | 2); }
                    }
                }
                0x2c => {
                    if value & 3 << 25 != 0 {
                        let state = if self.target.is_some() { Some(6) } else if !self.data.is_empty() { Some(5) } else { None };
                        if let Some(state) = state.filter(|_| self.keeps) { self.left = Some((state, u32::MAX)); }
                        (self.target, self.data) = (None, vec![]);
                    }
                    regs.set(addr, if self.stuck { value } else { value & !(7 << 24) });
                }
                0x30 => regs.set(addr, regs.get(addr) & !value),
                _ => return false,
            }
            true
        }
    }

    const NAMES: [&str; 7] = ["v_storage", "uboot_env", "uboot", "boot", "rootfs_a", "rootfs_b", "data"];

    fn partitions() -> Vec<GptEntry> {
        let guid = |s: u8| [s, 0, 0x4e, 0x61, 0, 0, 0x53, 0x4b, 0x80, 0, 0x1d, 0x28, 0, 0, 0x54, 0xa9];
        let bounds = [(7168, 7679), (8128, 8191), (16384, 24575), (32768, 40959), (98304, 8486911), (8486912, 16875519), (16875520, 122388446)];
        let unique = [[0x11; 16], [0x12; 16], [0x13; 16], [0x14; 16], guid(0), guid(1), [0x17; 16]];
        bounds.into_iter().zip(unique).map(|((first_lba, last_lba), unique_guid)| GptEntry { type_guid: [0xaf; 16], unique_guid, first_lba, last_lba, attrs: 0 }).collect()
    }

    fn table(card: &mut Emmc, entries: &[GptEntry], names: &[&str]) {
        gpt::write_named_table(card, &NsGeometry { lba_count: DISK, lba_shift: 9 }, [0xd1; 16], entries, names).unwrap();
    }

    fn le(words: &[(usize, u64, usize)], len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        for &(at, value, size) in words { out[at..at + size].copy_from_slice(&value.to_le_bytes()[..size]); }
        out
    }

    /// Extents as (first in the file, block, length) in a tree node.
    fn node(extents: &[(u64, u64, u64)], room: u64, len: usize) -> Vec<u8> {
        let mut words = vec![(0, 0xf30a, 2), (2, extents.len() as u64, 2), (4, room, 2)];
        for (n, &(logical, start, blocks)) in extents.iter().enumerate() {
            let at = 12 + 12 * n;
            words.extend([(at, logical, 4), (at + 4, blocks, 2), (at + 6, start >> 32, 2), (at + 8, start, 4)]);
        }
        le(&words, len)
    }

    /// A directory's block, with the entry that holds its checksum.
    fn entries(list: &[(u64, &str)], block: usize) -> Vec<u8> {
        let mut out = vec![];
        for (n, (number, name)) in list.iter().enumerate() {
            let len = if n + 1 == list.len() { block - 12 - out.len() } else { (8 + name.len()).next_multiple_of(4) };
            let mut entry = le(&[(0, *number, 4), (4, len as u64, 2), (6, name.len() as u64, 1), (7, 1, 1)], len);
            entry[8..8 + name.len()].copy_from_slice(name.as_bytes());
            out.extend(entry);
        }
        out.extend(le(&[(4, 0xde00_000c, 4)], 12));
        out
    }

    /// ext4's CRC-32C, one bit at a time.
    fn crc32c(state: u32, bytes: &[u8]) -> u32 {
        bytes.iter().fold(state, |c, &b| (0..8).fold(c ^ u32::from(b), |c, _| c >> 1 ^ if c & 1 != 0 { 0x82f6_3b78 } else { 0 }))
    }

    /// Slot A with `/boot/makepados.log`, over blocks of `block` bytes.
    struct Files {
        block: u64,
        /// Where the log file starts.
        log: u64,
        extents: Vec<(u64, u64, u64)>,
        /// The extents are in a block of their own.
        deep: bool,
        size: u64,
    }

    /// Blocks of group 0: its inode table and bitmaps, the resize inode's list and the journal.
    const INODES: u64 = 10;
    const BITMAP: u64 = 18;
    /// The inodes of each group.
    const PER_GROUP: u64 = 32;
    const LEAF: u64 = 30;
    const RESIZE: u64 = 1490;
    const JOURNAL: u64 = 1500;
    const LOG_BLOCK: u64 = 2048;
    const BLOCKS: u64 = 1 << 20;
    const BOOT_FILES: [(u64, &str); 4] = [(11, "."), (2, ".."), (15, "Image"), (12, "makepados.log")];

    impl Files {
        fn new(block: u64) -> Self { Self::at(block, LOG_BLOCK) }
        fn at(block: u64, log: u64) -> Self { Self { block, log, extents: vec![(0, log, (64 << 10) / block)], deep: false, size: 64 << 10 } }
        fn start(&self) -> u64 { P5 + self.log * self.block / 512 }
        /// The first block of a group. Each has as many as one block of bitmap has bits.
        fn group(&self, n: u64) -> u64 { u64::from(self.block == 1024) + n * 8 * self.block }
        fn groups(&self) -> u64 { (BLOCKS - self.group(0)).div_ceil(8 * self.block) }
        /// The bitmap of a group. All are in group 0, as flexible groups have them.
        fn bitmap(&self, group: u64) -> u64 { if group == 0 { BITMAP } else { 100 + 10 * group } }
        /// The groups the log file is in.
        fn log_groups(&self) -> std::ops::RangeInclusive<u64> {
            let group = |block: u64| (block - self.group(0)) / (8 * self.block);
            group(self.log)..=group(self.log + self.size.div_ceil(self.block) - 1)
        }
        fn inode(&self, number: u64) -> u64 { INODES * self.block + (number - 1) * 256 }
        fn descriptor(&self) -> u64 { if self.block == 1024 { 2048 } else { self.block } }

        fn write(&self, card: &mut Emmc) {
            let block = self.block;
            card.put(1024, &le(&[(0, PER_GROUP * self.groups(), 4), (4, BLOCKS, 4), (20, u64::from(block == 1024), 4), (24, u64::from((block / 1024).ilog2()), 4), (32, 8 * block, 4),
                (36, 8 * block, 4), (224, 8, 4), (40, PER_GROUP, 4), (56, 0xef53, 2), (58, 1, 2), (76, 1, 4), (88, 256, 2), (92, 0x3c, 4), (96, 0x2c2, 4), (100, 0x46b, 4), (104, 0x1234_5678_9abc, 8),
                (254, 64, 2), (373, 1, 1)], 1024));
            for n in 0..self.groups() {
                let bitmap = self.bitmap(n);
                card.put(self.descriptor() + 64 * n, &le(&[(0, bitmap, 4), (4, bitmap + 1, 4), (8, if n == 0 { INODES } else { bitmap + 2 }, 4)], 64));
            }
            // Everything before the usual place of the log is in use, and the log.
            card.put(BITMAP * block, &[0xff; 255]);
            // Inodes 1 to 15 are too, and the bits after the last one.
            card.put((BITMAP + 1) * block, &[0xff, 0x7f, 0, 0, 0xff, 0xff]);
            for used in self.log..self.log + self.size.div_ceil(block) { self.mark(card, used, true); }
            card.put(self.inode(7), &le(&[(0, 0x8180, 2), (26, 1, 2), (92, RESIZE, 4), (128, 32, 2)], 256));
            card.put(self.inode(8), &inode(0x8180, 100 * block, node(&[(0, JOURNAL, 100)], 4, 60)));
            // The root has a second block, and its first holds neither directory.
            card.put(self.inode(2), &inode(0x41ed, 2 * block, node(&[(0, 20, 1), (1, 22, 1)], 4, 60)));
            card.put(20 * block, &entries(&[(2, "."), (2, ".."), (0, "boot"), (13, "bootx")], block as usize));
            card.put(22 * block, &entries(&[(14, "etc"), (11, "boot")], block as usize));
            card.put(self.inode(11), &inode(0x41ed, block, node(&[(0, 21, 1)], 4, 60)));
            card.put(21 * block, &entries(&BOOT_FILES, block as usize));
            let map = if self.deep {
                card.put(LEAF * block, &node(&self.extents, (block - 12) / 12, block as usize));
                le(&[(0, 0xf30a, 2), (2, 1, 2), (4, 4, 2), (6, 1, 2), (16, LEAF, 4)], 60)
            } else { node(&self.extents, 4, 60) };
            card.put(self.inode(12), &inode(0x81a4, self.size, map));
            self.seal(card);
            let (head, tail) = marks(self.start(), LOG_SECTORS as u32);
            card.sector(self.start())[..24].copy_from_slice(&head);
            card.sector(self.start() + LOG_SECTORS as u64 - 1)[480..].copy_from_slice(&tail);
        }

        /// Marks a block as used or free.
        fn mark(&self, card: &mut Emmc, block: u64, used: bool) {
            let (group, bit) = ((block - self.group(0)) / (8 * self.block), (block - self.group(0)) % (8 * self.block));
            let at = self.bitmap(group) * self.block + bit / 8;
            let old = card.get(at, 1)[0] & !(1 << (bit % 8));
            card.put(at, &[old | u8::from(used) << (bit % 8)]);
        }

        /// Makes every checksum right for what is on the disk now.
        fn seal(&self, card: &mut Emmc) {
            let block = self.block;
            let seed = crc32c(!0, &card.get(1024 + 104, 16));
            card.put(1024 + 1020, &crc32c(!0, &card.get(1024, 1020)).to_le_bytes());
            for n in self.log_groups() {
                let (at, sum) = (self.descriptor() + 64 * n, crc32c(seed, &card.get(self.bitmap(n) * block, block)).to_le_bytes());
                (card.put(at + 24, &sum[..2]), card.put(at + 56, &sum[2..]));
            }
            let (at, sum) = (self.descriptor(), crc32c(seed, &card.get((BITMAP + 1) * block, PER_GROUP / 8)).to_le_bytes());
            (card.put(at + 26, &sum[..2]), card.put(at + 58, &sum[2..]));
            for n in 0..self.groups() {
                let at = self.descriptor() + 64 * n;
                card.put(at + 30, &[0; 2]);
                let sum = crc32c(crc32c(seed, &(n as u32).to_le_bytes()), &card.get(at, 64));
                card.put(at + 30, &sum.to_le_bytes()[..2]);
            }
            self.seal_inodes(card, &[(2, &[20, 22]), (7, &[]), (8, &[]), (11, &[21]), (12, &[])]);
        }

        /// The same for these inodes alone, each with its blocks of names.
        fn seal_inodes(&self, card: &mut Emmc, inodes: &[(u32, &[u64])]) {
            let block = self.block;
            let seed = crc32c(!0, &card.get(1024 + 104, 16));
            for &(number, blocks) in inodes {
                let at = self.inode(u64::from(number));
                (card.put(at + 124, &[0; 2]), card.put(at + 130, &[0; 2]));
                let raw = card.get(at, 256);
                let seed = crc32c(crc32c(seed, &number.to_le_bytes()), &raw[100..104]);
                let sum = crc32c(seed, &raw).to_le_bytes();
                (card.put(at + 124, &sum[..2]), card.put(at + 130, &sum[2..]));
                for &n in blocks { card.put((n + 1) * block - 4, &crc32c(seed, &card.get(n * block, block - 12)).to_le_bytes()); }
                if number == 12 && self.deep {
                    let len = 12 + (block - 12) / 12 * 12;
                    card.put(LEAF * block + len, &crc32c(seed, &card.get(LEAF * block, len)).to_le_bytes());
                }
            }
        }
    }

    /// An inode with an extent tree.
    fn inode(mode: u64, size: u64, map: Vec<u8>) -> Vec<u8> {
        let mut raw = le(&[(0, mode, 2), (4, size, 4), (26, 1, 2), (32, 0x8_0000, 4), (100, mode * size, 4), (108, size >> 32, 4), (128, 32, 2)], 256);
        raw[40..100].copy_from_slice(&map);
        raw
    }

    fn marks(start: u64, count: u32) -> ([u8; 24], [u8; 32]) {
        let mut head = [0; 24];
        head[..8].copy_from_slice(b"MKPLOG01");
        head[8..16].copy_from_slice(&start.to_le_bytes());
        head[16..20].copy_from_slice(&count.to_le_bytes());
        let crc = crc32_ieee(&head[..20]);
        head[20..].copy_from_slice(&crc.to_le_bytes());
        let mut tail = [0; 32];
        tail[..10].copy_from_slice(b"MKPLOGEND1");
        tail[16..24].copy_from_slice(&start.to_le_bytes());
        (head, tail)
    }

    fn duck_disk(files: &Files) -> Emmc {
        let mut card = Emmc::new();
        table(&mut card, &partitions(), &NAMES);
        files.write(&mut card);
        put_env(&mut card, &SLOT_VARS);
        card
    }

    /// Where the loader's environment is, and how it is while a kernel in slot A runs that is not confirmed.
    const P2: u64 = 8128;
    const SLOT_VARS: [&str; 5] = ["BOOT_A_LEFT=0x0", "BOOT_B_LEFT=0x3", "BOOT_ORDER=A B", "rauc_slot=A", "bootdelay=0"];

    fn put_env(card: &mut Emmc, entries: &[&str]) {
        let mut env = vec![0; 4];
        for entry in entries { env.extend([entry.as_bytes(), &[0]].concat()); }
        env.resize(ENV_BYTES, 0);
        let crc = crc32_ieee(&env[4..]);
        env[..4].copy_from_slice(&crc.to_le_bytes());
        LbaWrite::write(card, P2, &env).unwrap();
    }

    /// `BOOT_A_LEFT` in a whole environment.
    fn left_a(card: &Emmc) -> u32 {
        let env: Vec<u8> = (P2..P2 + 64).flat_map(|lba| card.disk.get(&lba).copied().unwrap_or([0; 512])).collect();
        UbootEnv::validate(env.as_slice().try_into().unwrap()).unwrap().boot_a_left.unwrap()
    }

    fn emmc(card: Emmc) -> MockMmio<Emmc> {
        let io = MockMmio::with_device(card);
        io.set(EMMC + 0x2c, 0x000e_000f);
        io
    }

    /// A reset that is not in sight.
    const NEVER: u64 = u64::MAX;

    type Log<'a> = Box<EmmcLog<&'a MockMmio<Emmc>>>;

    fn armed() -> wdog::Armed { wdog::arm(&plain()).unwrap() }

    /// A refusal, after which nothing is written and no command sent, even when the log is used.
    #[track_caller]
    fn refused(io: &MockMmio<Emmc>, require_wr_rel_usr: bool) -> LogFault {
        let before = io.dev.borrow().disk.clone();
        let mut log: Log = Box::default();
        let fault = log.open(io, armed(), require_wr_rel_usr).expect_err("refused");
        assert!(io.now_us() < 6_000_000, "{} us", io.now_us());
        let commands = io.dev.borrow().commands.len();
        log.append(b"text");
        for reason in [Reason::Early, Reason::Progress, Reason::Fatal] { assert_eq!(log.flush(reason, 0, &Latch::new(), NEVER), Ok(())); }
        let card = io.dev.borrow();
        assert_eq!((card.count(24), card.commands.len()), (0, commands), "no write, and no command after the refusal");
        assert!(card.disk == before);
        fault
    }

    #[track_caller]
    fn refusal(card: Emmc) -> LogFault { refused(&emmc(card), false) }

    #[test]
    fn the_boot_log_needs_the_whole_partition_table() {
        let with = |change: &dyn Fn(&mut Vec<GptEntry>, &mut Vec<&str>)| {
            let mut card = duck_disk(&Files::new(1024));
            let (mut entries, mut names) = (partitions(), NAMES.to_vec());
            change(&mut entries, &mut names);
            table(&mut card, &entries, &names);
            refusal(card)
        };
        type Change = fn(&mut Vec<GptEntry>, &mut Vec<&str>);
        let changes: [(&str, Change); 10] = [
            ("another GUID", |e, _| e[4].unique_guid[15] ^= 1),
            ("no p5", |e, n| { e.remove(4); n.remove(4); }),
            ("slots exchanged", |e, _| { let a = e[4].unique_guid; e[4].unique_guid = e[5].unique_guid; e[5].unique_guid = a; }),
            ("slot A twice", |e, _| e[6].unique_guid = e[4].unique_guid),
            ("two names", |_, n| n[6] = "rootfs_a"),
            ("a longer name", |_, n| n[4] = "rootfs_a2"),
            ("no slot B", |_, n| n[5] = "rootfs_c"),
            ("p5 shorter", |e, _| e[4].last_lba -= 1),
            ("p5 into p6", |e, _| { e[4].first_lba += 8; e[4].last_lba += 8; }),
            ("one GUID twice", |e, _| e[1].unique_guid = e[0].unique_guid),
        ];
        for (what, change) in changes { assert_eq!(with(&change), LogFault::Slots, "{what}"); }
        assert_eq!(with(&|e, n| for i in 0..10 { e.push(GptEntry { unique_guid: [0x40 + i; 16], first_lba: 41000 + u64::from(i), last_lba: 41000 + u64::from(i), ..e[0] }); n.push("x"); }),
            LogFault::Slots, "too many partitions to compare");

        for (lba, at, fault) in [(1, 0, GptRefusal::PrimaryHeader), (1, 60, GptRefusal::PrimaryHeader), (DISK - 1, 60, GptRefusal::BackupHeader),
            (3, 40, GptRefusal::EntriesCrc), (DISK - 32, 40, GptRefusal::EntriesCrc), (0, 510, GptRefusal::NoProtectiveMbr)] {
            let mut card = duck_disk(&Files::new(1024));
            card.sector(lba)[at] ^= 1;
            assert_eq!(refusal(card), LogFault::Table(fault), "sector {lba}");
        }
        // Eight entries, every CRC right, but on one side less than the 32 sectors an array must have.
        for (first_usable, last_usable, sound) in [(34, DISK - 34, true), (4, DISK - 34, false), (33, DISK - 34, false), (34, DISK - 4, false), (34, DISK - 33, false)] {
            let mut card = duck_disk(&Files::new(1024));
            let used: Vec<u8> = [2, 3].iter().flat_map(|&lba| *card.sector(lba)).collect();
            let header = gpt::GptHeader { my_lba: 1, alternate_lba: DISK - 1, first_usable, last_usable, disk_guid: [0xd1; 16], entries_lba: 2,
                num_entries: 8, entry_size: 128, entries_crc: crc32_ieee(&used) };
            LbaWrite::write(&mut card, last_usable + 1, &used).unwrap();
            header.encode(card.sector(1));
            gpt::GptHeader { my_lba: DISK - 1, alternate_lba: 1, entries_lba: last_usable + 1, ..header }.encode(card.sector(DISK - 1));
            if sound { assert!(Box::<EmmcLog<_>>::default().open(&emmc(card), armed(), false).is_ok()); } else { assert_eq!(refusal(card), LogFault::Slots, "{first_usable} {last_usable}"); }
        }
        // A card that is larger than its table says, or in another partition, or byte addressed.
        for (at, value, fault) in [(212, DISK as u32 + 8, LogFault::Slots), (212, DISK as u32 - 8, LogFault::Table(GptRefusal::BeyondNamespace)),
            (179, 1, LogFault::Geometry), (212, 4 << 20, LogFault::Geometry)] {
            let mut card = duck_disk(&Files::new(1024));
            card.ext_csd[at..at + 4].copy_from_slice(&value.to_le_bytes());
            if at == 179 { card.ext_csd[180..183].fill(0); }
            assert_eq!(refusal(card), fault);
        }
    }

    #[test]
    fn the_boot_log_needs_a_plain_card() {
        let with = |bytes: &[(usize, u8)], require| {
            let mut card = duck_disk(&Files::new(1024));
            for &(at, value) in bytes { card.ext_csd[at] = value; }
            emmc_result(card, require)
        };
        fn emmc_result(card: Emmc, require: bool) -> Result<(bool, u8, u8), LogFault> {
            let io = emmc(card);
            match Box::<EmmcLog<_>>::default().open(&io, armed(), require) {
                Ok(log) => Ok((log.wr_data_rel_usr(), log.setup.wr_rel_set, log.setup.rel_wr_sec_c)),
                Err(e) => {
                    assert_eq!(e, refused(&io, require));
                    assert_eq!(io.dev.borrow().count(17), 0, "refused before any sector is read");
                    Err(e)
                }
            }
        }
        for require in [false, true] {
            for (at, name) in [(61, "DATA_SECTOR_SIZE"), (15, "CMDQ_MODE_EN"), (33, "CACHE_CTRL")] {
                assert_eq!(with(&[(at, 1), (167, 0x1f)], require), Err(LogFault::Mode(name, 1)));
            }
            assert_eq!(with(&[(167, 0x1f), (222, 16)], require), Ok((true, 0x1f, 16)));
        }
        // The card may wish for time to clean up. Every other exception is a fault or a lack of room.
        assert_eq!(with(&[(54, 1)], false), Ok((false, 0, 0)));
        for (at, value) in (1..8).map(|bit| (54, 1 << bit)).chain([(54, 3), (55, 1), (55, 0x80)]) {
            assert_eq!(with(&[(at, value)], false), Err(LogFault::Mode("EXCEPTION_EVENTS_STATUS", value)));
        }
        // Bit 0 is the user area's. The others are of partitions this card does not have.
        for value in [0, 0x1e] {
            assert_eq!(with(&[(167, value), (222, 1)], false), Ok((false, value, 1)));
            assert_eq!(with(&[(167, value), (222, 1)], true), Err(LogFault::Reliability(value)));
        }
    }

    #[test]
    fn a_stopped_controller_is_never_touched() {
        // The four registers, each with the bits that would stop the controller or its bus.
        for (reg, bits) in [(0x320, 7..11), (0x324, 5..10), (0x418, 0..2), (0x41c, 5..10)] {
            for bit in 0..16 {
                let io = emmc(duck_disk(&Files::new(1024)));
                io.set(CRU + reg, 1 << bit);
                assert_eq!(Cru::new(&io).is_emmc_running(), !bits.contains(&bit), "{reg:#x} bit {bit}");
                if bits.contains(&bit) {
                    assert_eq!(refused(&io, false), LogFault::Gated);
                    assert!(!io.dev.borrow().touched, "{reg:#x} bit {bit}");
                }
                assert_eq!(io.writes(), []);
            }
        }
        // As the board does it: only a watchdog that runs gives what `open` asks for.
        for no_watchdog in [true, false] {
            let io = emmc(Emmc { no_watchdog, ..duck_disk(&Files::new(1024)) });
            let mut log: Log = Box::default();
            if let Ok(armed) = wdog::arm(&io) { log.open(&io, armed, false).unwrap(); }
            log.append(b"text");
            log.flush(Reason::Early, 0, &Latch::new(), NEVER).unwrap();
            log.flush(Reason::Fatal, 0, &Latch::new(), NEVER).unwrap();
            assert_eq!((io.dev.borrow().touched, io.dev.borrow().count(24)), if no_watchdog { (false, 0) } else { (true, 2) });
        }
    }

    #[test]
    fn the_boot_log_file_is_found_in_one_piece() {
        for block in [1024, 2048, 4096] {
            for deep in [false, true] {
                let files = Files { deep, ..Files::new(block) };
                let io = emmc(duck_disk(&files));
                let mut log: Log = Box::default();
                let found = log.open(&io, armed(), false).unwrap();
                assert_eq!((found.region.start(), found.region.count(), found.boot), (files.start(), LOG_SECTORS as u32, 1), "{block} {deep}");
                assert_eq!(io.dev.borrow().count(24), 0, "opening only reads");
            }
        }
        let blocks = 64;
        for (what, deep, extents, fault) in [
            ("two pieces", false, vec![(0, LOG_BLOCK, blocks / 2), (blocks / 2, LOG_BLOCK + 40, blocks / 2)], "file in pieces"),
            ("two pieces, deep", true, vec![(0, LOG_BLOCK, blocks / 2), (blocks / 2, LOG_BLOCK + 40, blocks / 2)], "file in pieces"),
            ("a hole first", false, vec![(1, LOG_BLOCK, blocks)], "file in pieces"),
            ("a hole last", false, vec![(0, LOG_BLOCK, blocks - 1)], "file in pieces"),
            ("nothing", false, vec![], "empty file"),
            ("an empty leaf", true, vec![], "extent tree"),
            ("never written", false, vec![(0, LOG_BLOCK, 0x8000 + blocks)], "unwritten extent"),
            ("past the file system", false, vec![(0, (1 << 20) - 1, blocks)], "block number"),
            ("past everything", true, vec![(0, (1 << 48) - 1, blocks)], "block number"),
        ] {
            let files = Files { extents, deep, ..Files::new(1024) };
            assert_eq!(refusal(duck_disk(&files)), LogFault::Ext4(fault), "{what}");
        }
        for (size, blocks, fault) in [(1024, 1, "log file size"), (129 << 10, 129, "log file size"), ((64 << 10) - 1, 64, "file size")] {
            let files = Files { size, extents: vec![(0, LOG_BLOCK, blocks)], ..Files::new(1024) };
            assert_eq!(refusal(duck_disk(&files)), LogFault::Ext4(fault), "{size}");
        }
    }

    // ---- The image and the loader's counter ----

    const IMAGE_BYTES: u64 = 4 << 20;

    /// A disk with a file for the image instead of the log.
    fn image_disk(files: &Files) -> Emmc {
        let mut card = duck_disk(files);
        card.put(21 * files.block, &entries(&[(11, "."), (2, ".."), (15, "Image"), (12, "Image-makepados")], files.block as usize));
        files.seal(&mut card);
        card
    }
    fn image_files(block: u64) -> Files { Files { extents: vec![(0, LOG_BLOCK, IMAGE_BYTES / block)], size: IMAGE_BYTES, ..Files::new(block) } }

    /// A kernel for this board, as far as its header goes, and its digest.
    fn kernel(len: usize) -> (Vec<u8>, [u8; 32]) {
        let mut image: Vec<u8> = (0..len as u32).map(|i| (i.wrapping_mul(0x9e37_79b1) >> 24) as u8).collect();
        let size = len as u64 + 0x8000;
        image[..64].copy_from_slice(&le(&[(0, 0x1400_0010, 4), (8, 0x28_0000, 8), (16, size, 8), (24, 0xa, 8), (0x38, 0x644d_5241, 4)], 64));
        let sha256 = Sha256::digest(&image);
        (image, sha256)
    }

    /// Runs `work` as the kernel does between two uses of the log. Returns also how often it fed the watchdog.
    fn with_card<T>(io: &MockMmio<Emmc>, latch: &Latch, work: impl FnOnce(&mut dyn CardUse) -> T) -> T {
        let log = std::cell::RefCell::new(Box::<EmmcLog<&MockMmio<Emmc>>>::default());
        work(&mut Access { io, latch, claim: (|| Some(())) as fn() -> Option<()>, log: || std::cell::RefMut::map(log.borrow_mut(), |log| &mut **log), until_us: || NEVER })
    }

    /// `Access` without its parameters.
    trait CardUse {
        fn set(&mut self, left: u8) -> Result<(), LogFault>;
        fn get(&mut self) -> Result<u8, LogFault>;
        fn find(&mut self) -> Result<ImageFile, LogFault>;
        fn flash(&mut self, image: &[u8], sha256: &[u8; 32], feeds: &mut u32) -> Result<(), LogFault>;
    }
    impl<M: MmioSpace + Copy, L: std::ops::DerefMut<Target = EmmcLog<M>>, F: FnMut() -> L, U: Fn() -> u64> CardUse for Access<'_, M, F, U> {
        fn set(&mut self, left: u8) -> Result<(), LogFault> { self.set_boot_a_left(armed(), &mut Box::new([0; ENV_BYTES]), left) }
        fn get(&mut self) -> Result<u8, LogFault> { self.boot_a_left(armed(), &mut Box::new([0; ENV_BYTES])) }
        fn find(&mut self) -> Result<ImageFile, LogFault> { self.find_slot_a_image(armed()) }
        fn flash(&mut self, image: &[u8], sha256: &[u8; 32], feeds: &mut u32) -> Result<(), LogFault> {
            self.flash_slot_a_image(armed(), &mut Box::new([0; ENV_BYTES]), image, sha256, || *feeds += 1)
        }
    }

    /// A card that takes its time for data, and a binding that sleeps until its interrupt.
    struct Sleeper {
        io: MockMmio<Emmc>,
        can_park: bool,
        /// The data is there, or the sector stored.
        has_come: std::cell::Cell<bool>,
        sleeps: std::cell::Cell<u32>,
    }
    impl MmioSpace for Sleeper {
        fn read32(&self, addr: u64) -> u32 {
            let value = self.io.read32(addr);
            if addr == EMMC + 0x30 && !self.has_come.get() { value & !0x22 } else { value }
        }
        fn write32(&self, addr: u64, value: u32) {
            if addr == EMMC + 0x30 { self.has_come.set(false); }
            self.io.write32(addr, value)
        }
        fn delay_us(&self, us: u64) {
            // For the one that polls.
            if !self.can_park { self.has_come.set(true); }
            self.io.delay_us(us)
        }
        fn now_us(&self) -> u64 { self.io.now_us() }
        fn wait_irq(&self, timeout_us: u64, arm: &dyn Fn(bool), ready: &dyn Fn() -> bool) -> bool {
            if !self.can_park { return false; }
            assert!((1..=1_000_000).contains(&timeout_us) && self.io.get(EMMC + 0x38) == 0);
            arm(true);
            let signal = self.io.get(EMMC + 0x38);
            // One of the two events and every error, all of them enabled in the status.
            assert!(matches!(signal, 0x0fff_0002 | 0x0fff_0020) && signal & !self.io.get(EMMC + 0x34) == 0, "{signal:#x}");
            assert!(!ready());
            // Every other time it wakes for nothing.
            self.has_come.set(self.sleeps.replace(self.sleeps.get() + 1) % 2 == 1);
            arm(false);
            true
        }
    }

    #[test]
    fn the_cards_interrupt_goes_out_only_while_a_thread_sleeps_on_it() {
        for can_park in [true, false] {
            let io = Sleeper { io: emmc(stock_disk(4096, Stock::default())), can_park, has_come: false.into(), sleeps: 0.into() };
            let mut to = vec![0; policy_check::ROOM];
            let len = emmc_log::stock_read_file(&io, armed(), policy_check::PATH, &mut to).unwrap();
            assert!(to[..len] == policy_bytes());
            let (read, signals) = (io.io.dev.borrow().count(17), io.io.writes_to(EMMC + 0x38));
            assert_eq!(signals.last(), Some(&0));
            if can_park { assert!(io.sleeps.get() as usize > read); } else { assert!(io.sleeps.get() == 0 && signals.iter().all(|&on| on == 0)); }

            let io = Sleeper { io: emmc(duck_disk(&Files::new(1024))), can_park, has_come: false.into(), sleeps: 0.into() };
            let mut log = Box::<EmmcLog<&Sleeper>>::default();
            log.open(&io, armed(), false).unwrap();
            log.append(b"text");
            io.sleeps.set(0);
            assert_eq!(log.flush(Reason::Progress, 0, &Latch::new(), NEVER), Ok(()));
            assert_eq!((io.io.dev.borrow().text(Files::new(1024).start(), 1), io.sleeps.get()), (b"text".to_vec(), if can_park { 2 } else { 0 }));
            assert_eq!(io.io.get(EMMC + 0x38), 0);
        }
    }

    #[test]
    fn the_loaders_counter_moves_with_one_write() {
        let io = emmc(duck_disk(&Files::new(1024)));
        let latch = Latch::new();
        let before = io.dev.borrow().disk.clone();
        with_card(&io, &latch, |card| {
            assert_eq!((card.get(), card.set(0)), (Ok(0), Ok(())));
            assert_eq!(io.dev.borrow().count(24), 0, "it is 0 already");
            assert_eq!((card.set(1), card.get(), card.set(1)), (Ok(()), Ok(1), Ok(())));
            assert_eq!((io.dev.borrow().written(), left_a(&io.dev.borrow())), (vec![P2], 1));
            let differs: Vec<u64> = before.iter().filter(|(lba, sector)| io.dev.borrow().disk[lba] != **sector).map(|(&lba, _)| lba).collect();
            assert_eq!(differs, [P2]);
            assert_eq!(card.set(0), Ok(()));
            assert!(io.dev.borrow().disk == before, "every byte as it was");
            assert_eq!(card.set(2), Err(LogFault::EnvEdit(EnvError::TooManyAttempts)));
        });
        assert_eq!((io.dev.borrow().count(24), latch.is_programming()), (2, false));

        // What the card keeps is read back, all of it.
        let io = emmc(Emmc { worn: Some(P2), ..duck_disk(&Files::new(1024)) });
        assert_eq!(with_card(&io, &latch, |card| card.set(1)), Err(LogFault::ReadBack(0)));
        // A kernel that stops writes nothing but its log.
        let io = emmc(duck_disk(&Files::new(1024)));
        let stopped = Latch::new();
        stopped.set(Reason::Fatal);
        assert_eq!(with_card(&io, &stopped, |card| card.set(1)), Err(LogFault::Stopped));
        assert_eq!(io.dev.borrow().count(24), 0);
    }

    #[test]
    fn a_doubtful_environment_is_never_written() {
        let (image, sha256) = kernel(5000);
        let files = image_files(4096);
        let good = image_disk(&files);
        let disk = || Emmc { disk: good.disk.clone(), ..Emmc::new() };
        // Both ways to the environment refuse, and neither writes a sector.
        let check = |card: Emmc, what: &str| -> LogFault {
            let io = emmc(card);
            let before = io.dev.borrow().disk.clone();
            let [set, flash] = with_card(&io, &Latch::new(), |card| [card.set(1), card.flash(&image, &sha256, &mut 0)]);
            assert!(io.dev.borrow().count(24) == 0 && io.dev.borrow().disk == before, "{what}");
            assert_eq!(set, flash, "{what}");
            set.expect_err(what)
        };
        const PLACE: LogFault = LogFault::Env("no uboot_env at its place in p2");
        let other_table = |change: fn(&mut Vec<GptEntry>, &mut Vec<&'static str>)| {
            let (mut card, mut entries, mut names) = (disk(), partitions(), NAMES.to_vec());
            change(&mut entries, &mut names);
            table(&mut card, &entries, &names);
            card
        };
        for (what, change, fault) in [
            ("one sector further", (|p, _| (p[1].first_lba, p[1].last_lba) = (8129, 8192)) as fn(&mut Vec<GptEntry>, &mut Vec<&'static str>), PLACE),
            ("one sector more", |p, _| p[1].last_lba = 8192, PLACE),
            ("one sector less", |p, _| p[1].last_lba = 8190, PLACE),
            ("another name", |_, n| n[1] = "uboot_env2", PLACE),
            ("the name twice", |_, n| n[2] = "uboot_env", PLACE),
            ("as the first partition", |p, n| (p.swap(0, 1), n.swap(0, 1)).0, PLACE),
            ("another partition over it", |p, _| p[0].last_lba = 8128, LogFault::Slots),
        ] { assert_eq!(check(other_table(change), what), fault, "{what}"); }

        let far = format!("x={}", "y".repeat(600));
        for (vars, fault) in [
            (vec!["BOOT_A_LEFT=0x0", "BOOT_B_LEFT=0x3", "BOOT_ORDER=A"], LogFault::EnvEdit(EnvError::OrderLacksSlot)),
            (vec!["BOOT_A_LEFT=0x0", "BOOT_B_LEFT=0x0", "BOOT_ORDER=A B"], LogFault::EnvEdit(EnvError::NoFallbackAttempts)),
            (vec!["BOOT_A_LEFT=0x0", "BOOT_ORDER=A B"], LogFault::EnvEdit(EnvError::NoFallbackAttempts)),
            (vec!["BOOT_A_LEFT=0x3", "BOOT_B_LEFT=0x3", "BOOT_ORDER=A B"], LogFault::Env("BOOT_A_LEFT is neither 0 nor 1")),
            (vec!["BOOT_B_LEFT=0x3", "BOOT_ORDER=A B"], LogFault::Env("BOOT_A_LEFT is neither 0 nor 1")),
            (vec![&far, "BOOT_A_LEFT=0x0", "BOOT_B_LEFT=0x3", "BOOT_ORDER=A B"], LogFault::Env("BOOT_A_LEFT is not in the first sector")),
        ] {
            let mut card = disk();
            put_env(&mut card, &vars);
            assert_eq!(check(card, vars[0]), fault, "{vars:?}");
        }
        let mut damaged = disk();
        damaged.sector(P2 + 63)[0] ^= 1;
        assert_eq!(check(damaged, "the CRC"), LogFault::EnvEdit(EnvError::BadCrc));
        // The log does not need the environment.
        let mut card = duck_disk(&Files::new(1024));
        let mut names = NAMES.to_vec();
        names[1] = "other";
        table(&mut card, &partitions(), &names);
        assert!(Log::default().open(&emmc(card), armed(), false).is_ok());
    }

    #[test]
    fn a_new_image_replaces_the_old_one_between_two_changes_of_the_counter() {
        let (image, sha256) = kernel(300_001);
        for (block, left) in [(1024, "BOOT_A_LEFT=0x1"), (4096, "BOOT_A_LEFT=0x0")] {
            let files = image_files(block);
            let mut card = image_disk(&files);
            put_env(&mut card, &[&[left], &SLOT_VARS[1..]].concat());
            // Something old, up to the end.
            for lba in files.start()..files.start() + 8192 { card.sector(lba).fill(0xee); }
            let before = card.disk.clone();
            let (io, mut feeds) = (emmc(card), 0);
            with_card(&io, &Latch::new(), |card| {
                assert_eq!(card.find().map(|file| file.start()), Ok(files.start()));
                assert_eq!(card.flash(&image, &sha256, &mut feeds), Ok(()));
            });
            let card = io.dev.borrow();
            let body = files.start()..files.start() + 8192;
            let expected: Vec<u64> = (left.ends_with('1').then_some(P2)).into_iter().chain(body.clone()).chain([P2]).collect();
            assert!(card.written() == expected, "the counter, every sector once and in order, the counter");
            assert_eq!(left_a(&card), 1);
            let stored: Vec<u8> = body.clone().flat_map(|lba| card.disk[&lba]).collect();
            assert!(stored[..image.len()] == image && stored[image.len()..].iter().all(|&b| b == 0) && stored.len() as u64 == IMAGE_BYTES);
            assert!(before.iter().all(|(lba, sector)| *lba == P2 || body.contains(lba) || card.disk[lba] == *sector), "nothing else");
            assert!(feeds >= 2 * 128, "{feeds}");
        }
    }

    #[test]
    fn a_failed_flash_leaves_the_stock_system_next() {
        let (image, sha256) = kernel(100_000);
        let files = image_files(4096);
        let good = image_disk(&files);
        let start = files.start();
        // The counter was 1, so its own write comes first.
        let disk = || {
            let mut card = Emmc { disk: good.disk.clone(), ..Emmc::new() };
            put_env(&mut card, &[&["BOOT_A_LEFT=0x1"], &SLOT_VARS[1..]].concat());
            card
        };
        let latch = std::rc::Rc::new(Latch::new());
        for (what, card, fault, writes) in [
            ("the first sector fails", Emmc { fail: Some((24, 2, 0x11_8000)), ..disk() }, LogFault::Command(24, 0x11_8000), 2),
            ("a sector keeps something else", Emmc { worn: Some(start + 7), ..disk() }, LogFault::ReadBack(7), 1 + 8192),
            ("so does one of the zeros behind it", Emmc { worn: Some(start + 8191), ..disk() }, LogFault::ReadBack(8191), 1 + 8192),
            ("the kernel fails meanwhile", Emmc { failure: Some((100, latch.clone())), ..disk() }, LogFault::Stopped, 100),
        ] {
            let io = emmc(card);
            assert_eq!(with_card(&io, &latch, |card| card.flash(&image, &sha256, &mut 0)), Err(fault), "{what}");
            let card = io.dev.borrow();
            assert_eq!((left_a(&card), card.count(24), card.written()[0], card.written()[1]), (0, writes, P2, start), "{what}");
        }

        // A bad image, or a file that has no room for every image, is refused ahead of any write.
        let refused = |card: Emmc, image: &[u8], sha256: &[u8; 32]| {
            let io = emmc(card);
            let fault = with_card(&io, &Latch::new(), |card| card.flash(image, sha256, &mut 0)).unwrap_err();
            assert_eq!((io.dev.borrow().count(24), left_a(&io.dev.borrow())), (0, 1));
            fault
        };
        assert_eq!(refused(disk(), &image, &[0; 32]), LogFault::Image(ImageError::BadDigest));
        let mut other = image.clone();
        other[0x38] = 0;
        assert_eq!(refused(disk(), &other, &Sha256::digest(&other)), LogFault::Image(ImageError::BadMagic));
        let with_file = |files: Files| {
            let mut card = image_disk(&files);
            put_env(&mut card, &[&["BOOT_A_LEFT=0x1"], &SLOT_VARS[1..]].concat());
            card
        };
        for (what, files, fault) in [
            ("2 MiB", Files { extents: vec![(0, LOG_BLOCK, 512)], size: 2 << 20, ..Files::new(4096) }, "image file is not 4 MiB"),
            ("two pieces", Files { extents: vec![(0, LOG_BLOCK, 512), (512, LOG_BLOCK + 512, 512)], ..image_files(4096) }, "file in pieces"),
            ("never written", Files { extents: vec![(0, LOG_BLOCK, 0x8000 + 1024)], ..image_files(4096) }, "unwritten extent"),
        ] { assert_eq!(refused(with_file(files), &image, &sha256), LogFault::Ext4(fault), "{what}"); }
        let mut free = disk();
        files.mark(&mut free, LOG_BLOCK + 1023, false);
        files.seal(&mut free);
        assert_eq!(refused(free, &image, &sha256), LogFault::Ext4("file in free blocks"));
        let mut missing = duck_disk(&Files::new(4096));
        put_env(&mut missing, &[&["BOOT_A_LEFT=0x1"], &SLOT_VARS[1..]].concat());
        assert_eq!(refused(missing, &image, &sha256), LogFault::Ext4("no such file in /boot"));
    }

    #[test]
    fn the_newest_console_text_stays_readable() {
        let (mut recent, mut out) = (Box::new(ramoops::Recent::new()), [0; 1024]);
        assert_eq!(recent.copy(0, &mut out), (0, 0));
        recent.append(b"hello");
        assert_eq!((recent.copy(1, &mut out), &out[..4]), ((5, 4), &b"ello"[..]));
        assert_eq!((recent.copy(5, &mut out), recent.copy(u64::MAX, &mut out)), ((5, 0), (5, 0)));
        let text: Vec<u8> = (0..100_000u32).map(|n| (n / 7) as u8).collect();
        for part in text.chunks(999) { recent.append(part); }
        // From the oldest that is left, which follows from the total.
        let (mut read, mut at) = (vec![], 100_005 - 32_768);
        assert_eq!(recent.copy(0, &mut out), (100_005, 1024));
        assert_eq!(out[..], text[at - 5..at - 5 + 1024]);
        while let (100_005, len @ 1..) = recent.copy(at as u64, &mut out) { (read.extend_from_slice(&out[..len]), at += len); }
        assert!(read == text[text.len() - 32_768..]);
        recent.append(&text);
        assert_eq!(recent.copy(200_005 - 3, &mut out), (200_005, 3));
    }

    #[test]
    fn only_the_mode_files_word_makes_a_boot_permanent() {
        for mode in [&b"permanent"[..], b"permanent\n", b" permanent \r\n"] { assert!(microduck::is_permanent(mode)); }
        for mode in [&b""[..], b"trial", b"permanent2", b"Permanent", b"perma nent", b"permanent\0"] { assert!(!microduck::is_permanent(mode)); }
    }

    const P6: u64 = 8_486_912;

    /// How the stock system's slot differs from the usual one.
    #[derive(Clone, Copy, Default)]
    struct Stock {
        /// `/lib` is a directory and no link to `/usr/lib`.
        split: bool,
        /// `/lib/firmware` has an index over its names.
        indexed: bool,
        link: Option<&'static str>,
        /// This file has another size, or with `None` is not there.
        odd: Option<(usize, Option<u64>)>,
        /// The first file lacks a block in the middle, or its last one.
        hole: Option<u64>,
        /// A byte of the partition, changed after all checksums were made.
        damage: Option<(u64, u8)>,
        /// Where `policies/current` and `releases/latest` lead, if not to `releases/seed-v12`.
        current: Option<&'static str>,
        latest: Option<&'static str>,
        /// The policy lacks a block in the middle.
        policy_hole: bool,
        /// `policies/current` is the inode of a deleted link.
        deleted: bool,
    }

    const POLICY_LEN: u64 = 793_705;
    /// The policy's blocks on the card, in two pieces.
    const POLICY: [u64; 2] = [12_000, 13_000];
    const POLICY_FIRST: u64 = 7;

    fn policy_bytes() -> Vec<u8> { (0..POLICY_LEN as u32).map(|i| (i.wrapping_mul(0x9e37_79b1) >> 24) as u8).collect() }

    /// A symbolic link. A target of 60 bytes or more would be in a block of its own.
    fn link_inode(target: &str) -> Vec<u8> {
        let mut map = target.as_bytes().to_vec();
        map.resize(60, 0);
        let mut raw = inode(0xa1ff, target.len() as u64, map);
        raw[32..36].fill(0);
        raw
    }

    /// A card whose slot A is empty and whose slot B is the stock system.
    fn stock_disk(block: u64, stock: Stock) -> Emmc {
        let (files, mut card) = (Files::new(block), Emmc::new());
        files.write(&mut card);
        card.put((BITMAP + 1) * block, &[0xff; 4]);
        let directory = |blocks: &[(u64, u64, u64)]| inode(0x41ed, blocks.len() as u64 * block, node(blocks, 4, 60));
        let names = |list: &[(u64, &str)]| entries(list, block as usize);
        card.put(files.inode(19), &link_inode(stock.link.unwrap_or("usr/lib")));
        card.put(22 * block, &names(&[(if stock.split { 17 } else { 19 }, "lib"), (11, "boot"), (16, "usr"), (26, "opt")]));
        // /opt/robot/policies with the links `current` and `releases/latest`.
        for (number, parent, at, inside) in [(26, 2, 50, &[(27, "robot")][..]), (27, 26, 51, &[(28, "policies")]), (28, 27, 52, &[(13, "current"), (29, "releases")]),
            (29, 28, 53, &[(3, "latest"), (30, "seed-v12")]), (30, 29, 54, &[(31, "velstand.onnx")])] {
            card.put(files.inode(number), &directory(&[(0, at, 1)]));
            card.put(at * block, &names(&[&[(number, "."), (parent, "..")], inside].concat()));
        }
        let mut current = link_inode(stock.current.unwrap_or("releases/seed-v12"));
        if stock.deleted { current[26] = 0; }
        card.put(files.inode(13), &current);
        card.put(files.inode(3), &link_inode(stock.latest.unwrap_or("seed-v12")));
        let (policy, split) = (policy_bytes(), (POLICY_FIRST * block) as usize);
        card.put(POLICY[0] * block, &policy[..split]);
        card.put(POLICY[1] * block, &policy[split..]);
        let gap = u64::from(stock.policy_hole);
        let second = (POLICY_FIRST + gap, POLICY[1] + gap, POLICY_LEN.div_ceil(block) - POLICY_FIRST - gap);
        card.put(files.inode(31), &inode(0x81a4, POLICY_LEN, node(&[(0, POLICY[0], POLICY_FIRST), second], 4, 60)));
        card.put(files.inode(16), &directory(&[(0, 40, 1)]));
        card.put(40 * block, &names(&[(16, "."), (2, ".."), (17, if stock.split { "share" } else { "lib" })]));
        card.put(files.inode(17), &directory(&[(0, 41, 1)]));
        card.put(41 * block, &names(&[(17, "."), (16, ".."), (18, "firmware")]));
        let mut list: Vec<(u64, &str)> = (20..).zip(wifi_firmware::FILES.map(|(name, _)| name)).collect();
        for (n, (_, size)) in wifi_firmware::FILES.into_iter().enumerate() {
            let size = stock.odd.filter(|odd| odd.0 == n).map_or(size, |odd| odd.1.unwrap_or(size));
            let (at, blocks) = (5000 + 1000 * n as u64, size.div_ceil(block));
            let map = match stock.hole.filter(|_| n == 0) {
                Some(hole) => vec![(0, at, hole), (hole + 1, at + hole + 1, blocks - hole - 1)].into_iter().filter(|e| e.2 != 0).collect(),
                // In two pieces, as a file may be.
                None if blocks > 2 => vec![(0, at, 2), (2, at + 500, blocks - 2)],
                None => vec![(0, at, blocks)],
            };
            card.put(files.inode(20 + n as u64), &inode(0x81a4, size, node(&map, 4, 60)));
        }
        if let Some((n, None)) = stock.odd { list[n].1 = "another.bin"; }
        let (some, rest) = list.split_at(3);
        let mut firmware = directory(&[(0, 42, 4)]);
        firmware[4..8].copy_from_slice(&(4 * block as u32).to_le_bytes());
        card.put(42 * block, &names(&[(18, "."), (17, ".."), (14, "wq9201s")]));
        card.put(43 * block, &names(some));
        card.put(44 * block, &names(rest));
        card.put(45 * block, &names(&[(0, "unused")]));
        if stock.indexed {
            firmware[33] |= 0x10;
            // The index: its root, and a node of it that looks like one unused entry. Where the checksum of
            // names would be, both have something else.
            card.put(42 * block, &le(&[(0, 18, 4), (4, 12, 2), (6, 1, 1), (8, 0x2e, 1), (12, 17, 4), (16, block - 12, 2), (18, 2, 1), (20, 0x2e2e, 2), (block as usize - 4, 0x5555, 4)], block as usize));
            card.put(45 * block, &le(&[(4, block, 2), (8, 123, 2), (block as usize - 4, 0x5555, 4)], block as usize));
        }
        card.put(files.inode(18), &firmware);
        files.seal(&mut card);
        let all: Vec<(u32, &[u64])> = [(16, &[40][..]), (17, &[41]), (18, if stock.indexed { &[43, 44] } else { &[42, 43, 44, 45] }), (19, &[]),
            (26, &[50]), (27, &[51]), (28, &[52]), (29, &[53]), (30, &[54]), (13, &[]), (3, &[]), (31, &[])].into_iter()
            .chain((20..26).map(|n| (n, &[][..]))).collect();
        files.seal_inodes(&mut card, &all);
        if let Some((at, bits)) = stock.damage { card.put(at, &[card.get(at, 1)[0] ^ bits]); }
        card.disk = std::mem::take(&mut card.disk).into_iter().map(|(lba, sector)| (lba + P6 - P5, sector)).collect();
        table(&mut card, &partitions(), &NAMES);
        card
    }

    /// The boot's line about the files. The mock panics on every command that is none of the log's, and
    /// here there is no write among them.
    #[track_caller]
    fn firmware(io: &MockMmio<Emmc>) -> wifi_firmware::Found {
        let before = io.dev.borrow().disk.clone();
        let found = wifi_firmware::Found(emmc_log::stock_files(io, armed(), wifi_firmware::FILES));
        assert!(io.now_us() < 1_600_000, "{} us", io.now_us());
        assert_eq!(io.dev.borrow().count(24), 0);
        assert!(io.dev.borrow().disk == before);
        found
    }

    #[test]
    fn the_stock_firmware_is_found_by_reads_alone() {
        for block in [1024, 2048, 4096] {
            for (split, indexed) in [(false, false), (true, false), (false, true), (true, true)] {
                let found = firmware(&emmc(stock_disk(block, Stock { split, indexed, ..Stock::default() })));
                assert_eq!(found.to_string(), "found=6/6 sizes=[330396, 106612, 51324, 12288, 256, 231] match=true", "{block} {split} {indexed}");
            }
        }
        let with = |stock| firmware(&emmc(stock_disk(4096, stock)));
        assert!(with(Stock { link: Some("/usr/lib"), ..Stock::default() }).is_match());
        for (n, (_, size)) in wifi_firmware::FILES.into_iter().enumerate() {
            for odd in [Some(size + 1), Some(size - 1), None] {
                let found = with(Stock { odd: Some((n, odd)), ..Stock::default() });
                assert_eq!((found.0.unwrap()[n], found.is_match()), (odd, false), "{n}");
            }
        }
        assert_eq!(with(Stock { odd: Some((4, None)), ..Stock::default() }).to_string(), "found=5/6 sizes=[330396, 106612, 51324, 12288, missing, 231] match=false");
    }

    #[test]
    fn the_saved_networks_are_read_from_slot_a() {
        for block in [1024, 2048, 4096] {
            let (files, file) = (Files::new(block), (0..4096).map(|n| (n * 7 >> 3) as u8).collect::<Vec<u8>>());
            let mut card = duck_disk(&files);
            let mut names = BOOT_FILES.to_vec();
            names.insert(3, (13, "wifi.pmk"));
            card.put(21 * block, &entries(&names, block as usize));
            card.put(files.inode(13), &inode(0x8180, 4096, node(&[(0, 60, 4096 / block)], 4, 60)));
            card.put(60 * block, &file);
            files.seal_inodes(&mut card, &[(11, &[21]), (13, &[])]);
            let (io, mut to) = (emmc(card), [0; 4096]);
            assert_eq!(emmc_log::slot_a_read_file(&io, armed(), "/boot/wifi.pmk", &mut to), Ok(4096), "{block}");
            assert!(to[..] == file && io.dev.borrow().count(24) == 0);
            assert!(emmc_log::slot_a_read_file(&io, armed(), "/boot/wifi.pm", &mut to).is_err());
            assert!(emmc_log::slot_a_read_file(&emmc(duck_disk(&files)), armed(), "/boot/wifi.pmk", &mut to).is_err());
        }
    }

    #[test]
    fn the_radios_images_are_read_whole_from_either_folder() {
        use wifi_firmware::{read_images, LoadFault, FILES, ROOM};
        // The files on the card are in pieces, and each piece holds what its blocks do.
        for (split, link) in [(false, None), (true, None), (false, Some("/usr/lib"))] {
            let io = emmc(stock_disk(4096, Stock { split, link, ..Stock::default() }));
            let mut room = vec![0xa5; ROOM];
            let images = read_images(&mut room, |path, to| emmc_log::stock_read_file(&io, armed(), path, to)).unwrap();
            assert_eq!([images.wifi, images.dtop, images.bt, images.phy, images.oem].map(|image| image.len() as u64), [0, 1, 2, 3, 4].map(|n: usize| FILES[n].1), "{split} {link:?}");
            assert_eq!(io.dev.borrow().count(24), 0);
        }
        let fill = |path: &str, to: &mut [u8]| { to.fill(path.len() as u8); Ok(to.len()) };
        let mut room = vec![0; ROOM];
        assert!(read_images(&mut room, fill).is_ok_and(|images| images.oem[0] == "/lib/firmware/wq9201_oem_1_1_0366.bin".len() as u8));
        let short = read_images(&mut room, |_, to| Ok(to.len() - 1)).err();
        assert_eq!(short, Some(LoadFault::Size(FILES[0].0, 330_395)));
        let missing = LogFault::Ext4("no such file");
        let gone = read_images(&mut room, |path, to| if path.contains("phy") { Err(missing) } else { Ok(to.len()) }).err();
        assert_eq!(gone, Some(LoadFault::File(FILES[3].0, missing)));
        assert_eq!(read_images(&mut room[1..], fill).err(), Some(LoadFault::NoMemory));
    }

    #[test]
    fn a_doubtful_stock_slot_ends_the_look_at_it() {
        let ext4 = |why| wifi_firmware::Found(Err(LogFault::Ext4(why)));
        let (k, files) = (4096, Files::new(4096));
        for (what, stock, why) in [
            ("a hole", Stock { hole: Some(40), ..Stock::default() }, "file with a hole"),
            ("cut short", Stock { hole: Some(80), ..Stock::default() }, "file size"),
            ("another link", Stock { link: Some("usr/lib64"), ..Stock::default() }, "link at /lib"),
            ("a long link", Stock { link: Some("usr/a/path/of/more/than/sixty/characters/that/is/not/in/the/inode"), ..Stock::default() }, "link at /lib"),
            ("names", Stock { damage: Some((43 * k + 8, 1)), ..Stock::default() }, "directory checksum"),
            ("names under an index", Stock { indexed: true, damage: Some((43 * k + 8, 1)), ..Stock::default() }, "directory checksum"),
            ("an inode", Stock { damage: Some((files.inode(20) + 4, 1)), ..Stock::default() }, "inode checksum"),
        ] { assert_eq!(firmware(&emmc(stock_disk(k, stock))), ext4(why), "{what}"); }

        // A journal that would have to be replayed is left alone: incompatible feature 4.
        let mut card = stock_disk(k, Stock::default());
        let sector = card.sector(P6 + 2);
        sector[96] |= 4;
        let bytes: Vec<u8> = [2, 3].iter().flat_map(|n| *card.sector(P6 + n)).collect();
        card.sector(P6 + 3)[508..].copy_from_slice(&crc32c(!0, &bytes[..1020]).to_le_bytes());
        assert_eq!(firmware(&emmc(card)), ext4("feature or unfinished journal"));

        // Without the stock slot's name and GUID nothing in it is read.
        let (mut entries, card) = (partitions(), stock_disk(k, Stock::default()));
        entries[5].unique_guid[15] ^= 1;
        let mut card = card;
        table(&mut card, &entries, &NAMES);
        let io = emmc(card);
        assert_eq!(firmware(&io).to_string(), "not checked, match=false: Slots");
        assert!(io.dev.borrow().commands.iter().all(|c| c.0 != 17 || !(P6..P6 + (4 << 21)).contains(&u64::from(c.1))));

        let io = emmc(stock_disk(k, Stock::default()));
        io.set(CRU + 0x324, 1 << 5);
        assert_eq!(firmware(&io), wifi_firmware::Found(Err(LogFault::Gated)));
        assert!(!io.dev.borrow().touched);
        // A card that stops to answer.
        for status in [SILENCE, 0] {
            let io = emmc(Emmc { fail: Some((17, 90, status)), ..stock_disk(k, Stock::default()) });
            assert!(matches!(firmware(&io).0, Err(LogFault::Command(17, _))));
            assert_eq!(io.dev.borrow().commands.last().map(|c| c.0), Some(13), "it is left ready");
        }
    }

    /// Reads `path` into `room` bytes of 0xa5. There is no write among the commands, and what is behind the
    /// file stays.
    #[track_caller]
    fn stock_file(io: &MockMmio<Emmc>, path: &str, room: usize) -> Result<Vec<u8>, LogFault> {
        let before = io.dev.borrow().disk.clone();
        let mut buf = vec![0xa5; room];
        let read = emmc_log::stock_read_file(io, armed(), path, &mut buf);
        assert!(io.now_us() < 2_200_000, "{} us", io.now_us());
        assert_eq!(io.dev.borrow().count(24), 0);
        assert!(io.dev.borrow().disk == before);
        let len = read?;
        assert!(buf[len..].iter().all(|&b| b == 0xa5));
        buf.truncate(len);
        Ok(buf)
    }

    #[test]
    fn the_stock_policy_is_read_whole_over_its_links() {
        for block in [1024, 2048, 4096] {
            assert!(stock_file(&emmc(stock_disk(block, Stock::default())), policy_check::PATH, policy_check::ROOM).unwrap() == policy_bytes(), "{block}");
        }
        let io = |stock| emmc(stock_disk(4096, stock));
        let usual = io(Stock::default());
        for (path, room) in [("opt/robot/policies/releases/seed-v12/velstand.onnx", POLICY_LEN as usize), ("/opt/robot/policies/releases/latest/velstand.onnx", policy_check::ROOM)] {
            assert!(stock_file(&usual, path, room).unwrap() == policy_bytes(), "{path}");
        }
        let two = io(Stock { current: Some("releases/latest"), ..Stock::default() });
        assert!(stock_file(&two, policy_check::PATH, policy_check::ROOM).unwrap() == policy_bytes(), "two links");
        assert_eq!(stock_file(&usual, policy_check::PATH, POLICY_LEN as usize - 1), Err(LogFault::Ext4("file larger than its buffer")));
    }

    #[test]
    fn a_doubtful_way_to_the_stock_policy_is_not_followed() {
        let read = |stock, path: &str| stock_file(&emmc(stock_disk(4096, stock)), path, policy_check::ROOM).expect_err(path);
        for target in ["../policies/releases/seed-v12", "releases/../releases/seed-v12", "releases/..", "/opt/robot/policies/releases/seed-v12", "./releases/seed-v12",
            "releases//seed-v12", "releases/seed-v12/", "", "releases/a-name-so-long-that-the-target-does-not-fit-in-the-inode"] {
            assert_eq!(read(Stock { current: Some(target), ..Stock::default() }, policy_check::PATH), LogFault::Ext4("path or link target"), "{target:?}");
        }
        for (current, latest) in [("current", None), ("releases/latest", Some("latest"))] {
            assert_eq!(read(Stock { current: Some(current), latest, ..Stock::default() }, policy_check::PATH), LogFault::Ext4("too many links"), "{current}");
        }
        assert_eq!(read(Stock { current: Some("releases/seed-v11"), ..Stock::default() }, policy_check::PATH), LogFault::Ext4("no such file"));
        for path in ["", "/", "//opt", "/opt/", "/opt/../opt/robot"] { assert_eq!(read(Stock::default(), path), LogFault::Ext4("path or link target"), "{path:?}"); }
        assert!(matches!(read(Stock::default(), "/opt/robot"), LogFault::Ext4(_)), "a directory");
        assert!(matches!(read(Stock::default(), "/opt/robot/policies/current/velstand.onnx/x"), LogFault::Ext4(_)), "a file is no directory");
        assert_eq!(read(Stock { policy_hole: true, ..Stock::default() }, policy_check::PATH), LogFault::Ext4("file with a hole"));
        assert_eq!(read(Stock { deleted: true, ..Stock::default() }, policy_check::PATH), LogFault::Ext4("deleted link"));
        let inode = Files::new(4096).inode(13);
        assert_eq!(read(Stock { damage: Some((inode + 41, 1)), ..Stock::default() }, policy_check::PATH), LogFault::Ext4("inode checksum"));
    }

    #[test]
    fn the_stock_policy_has_2_seconds() {
        // Every command waits 2 ms for the lines: over 3 s for the file.
        let io = emmc(Emmc { drag: 1_000, ..stock_disk(4096, Stock::default()) });
        assert!(matches!(stock_file(&io, policy_check::PATH, policy_check::ROOM), Err(LogFault::Deadline(17))));
        assert!(io.now_us() > 1_500_000, "{}", io.now_us());
        for (n, status) in [(90, SILENCE), (600, 0)] {
            let io = emmc(Emmc { fail: Some((17, n, status)), ..stock_disk(4096, Stock::default()) });
            assert!(matches!(stock_file(&io, policy_check::PATH, policy_check::ROOM), Err(LogFault::Command(17, _))));
            assert_eq!(io.dev.borrow().commands.last().map(|c| c.0), Some(13), "it is left ready");
        }
    }

    /// A policy of one layer, `act = weight * obs + 0.25`, from `inputs` values.
    fn small_policy(inputs: usize, weight: f32) -> Vec<u8> {
        fn field(number: u8, content: &[u8]) -> Vec<u8> {
            let n = content.len();
            [&[number << 3 | 2, n as u8 | 0x80, (n >> 7) as u8 | 0x80, (n >> 14) as u8], content].concat()
        }
        let tensor = |name: &[u8], dims: &[usize], value: f32| {
            let dims: Vec<u8> = dims.iter().flat_map(|&d| [8, d as u8]).collect();
            let count = dims.chunks(2).map(|d| usize::from(d[1])).product();
            field(5, &[dims, vec![16, 1], field(9, &value.to_le_bytes().repeat(count)), field(8, name)].concat())
        };
        let node = [field(1, b"obs"), field(1, b"w"), field(1, b"b"), field(2, b"act"), field(4, b"Gemm")].concat();
        let graph = [field(1, &node), tensor(b"w", &[inputs, 14], weight), tensor(b"b", &[14], 0.25), field(11, &field(1, b"obs")), field(12, &field(1, b"act"))].concat();
        [vec![8, 8], field(7, &graph)].concat()
    }

    #[test]
    fn a_policy_is_tried_on_a_duck_that_stands() {
        let clock = std::cell::Cell::new((0, 0));
        // Each look at it takes 7 us longer than the one before.
        let now_us = || { let (n, at) = clock.get(); clock.set((n + 1, at + 7 * n)); at + 7 * n };
        let mut scratch = Default::default();
        let file = small_policy(61, 0.5);
        let checked = policy_check::Checked(policy_check::run(&file, 9, &mut scratch, now_us));
        // Gravity is the one value that is not 0.
        assert_eq!(checked.to_string(), format!("velstand.onnx bytes={} check=ok read_us=9 parse_us=7 eval_us=35 eval_mean_us=63 eval_first_us=21 finite=true \
            act0=[-0.2500, -0.2500, -0.2500, -0.2500]", file.len()));
        let refused = |file: &[u8]| policy_check::Checked(policy_check::run(file, 9, &mut Default::default(), || 0)).to_string();
        assert_eq!(refused(&small_policy(60, 0.5)), "velstand.onnx check=failed: Policy(Shape { expected: 61, got: 60 })");
        assert!(refused(&file[..file.len() - 1]).starts_with("velstand.onnx check=failed: Policy("));
        assert!(refused(&small_policy(61, f32::NAN)).starts_with("velstand.onnx check=failed: "));
        assert_eq!(policy_check::Checked(Err(policy_check::Fault::File(LogFault::Slots))).to_string(), "velstand.onnx check=failed: File(Slots)");
    }

    #[test]
    fn the_log_goes_on_after_a_look_at_the_stock_slot() {
        for fail in [None, Some((17, 400, SILENCE))] {
            let (files, mut card) = (Files::new(1024), stock_disk(4096, Stock::default()));
            files.write(&mut card);
            let io = emmc(card);
            let mut log: Log = Box::default();
            log.open(&io, armed(), false).unwrap();
            log.append(b"before ");
            log.flush(Reason::Early, 0, &Latch::new(), NEVER).unwrap();
            let reads = io.dev.borrow().count(17);
            io.dev.borrow_mut().fail = fail.map(|(index, n, status)| (index, n + reads, status));
            let found = emmc_log::stock_files(&io, armed(), wifi_firmware::FILES);
            io.dev.borrow_mut().fail = None;
            assert_eq!(wifi_firmware::Found(found).is_match(), fail.is_none() || io.dev.borrow().count(17) < reads + 400);
            log.append(b"after");
            log.flush(Reason::Progress, 0, &Latch::new(), NEVER).unwrap();
            assert_eq!(io.dev.borrow().text(files.start(), 1), b"before after");
            assert!(io.dev.borrow().written().iter().all(|lba| (P5..P6).contains(lba)));
        }
    }

    #[test]
    fn a_doubtful_file_system_is_refused() {
        const CLEAN: &str = "not cleanly unmounted";
        const FEATURE: &str = "feature or unfinished journal";
        const LINKED: &str = "file linked or protected";
        const OVER: &str = "file over metadata";
        const FREE: &str = "file in free blocks";
        const FREE_INODE: &str = "free inode";
        const ATTRIBUTE: &str = "inode of an attribute";
        let (sb, k) = (1024, 1024);
        let shallow = Files::new(1024);
        let deep = Files { deep: true, ..Files::new(1024) };
        let [root, boot, log] = [2, 11, 12].map(|n| shallow.inode(n));
        let doubled = entries(&[(11, "."), (2, ".."), (12, "makepados.log"), (12, "makepados.log")], 1024);
        let doubled_free = entries(&[(11, "."), (2, ".."), (0, "makepados.log"), (12, "makepados.log")], 1024);
        // The superblock starts at 1 KiB, the root's second block and `/boot`'s only one at 22 and
        // 21 KiB. The first fault is what is wrong, with every checksum made right again. The
        // second is the checksum that catches the same change.
        let cases: Vec<(&Files, u64, Vec<u8>, &str, &str)> = vec![
            (&shallow, sb + 56, vec![0], "no superblock", "no superblock"),
            (&shallow, sb + 58, vec![0], CLEAN, "superblock checksum"),
            (&shallow, sb + 58, vec![3], CLEAN, "superblock checksum"),
            (&shallow, sb + 58, vec![5], CLEAN, "superblock checksum"),
            (&shallow, sb + 58, vec![0x21], CLEAN, "superblock checksum"),
            (&shallow, sb + 232, vec![12], CLEAN, "superblock checksum"),
            (&shallow, sb + 96, vec![0xc6], FEATURE, "superblock checksum"),
            (&shallow, sb + 101, vec![0x14], FEATURE, "superblock checksum"),
            (&shallow, sb + 101, vec![0x44], FEATURE, "superblock checksum"),
            (&shallow, sb + 101, vec![0x84], FEATURE, "superblock checksum"),
            (&shallow, sb + 102, vec![1], FEATURE, "superblock checksum"),
            (&shallow, sb + 103, vec![1], FEATURE, "superblock checksum"),
            (&shallow, sb + 20, vec![0], "superblock", "superblock checksum"),
            (&shallow, sb + 24, vec![3], "block size", "superblock checksum"),
            (&shallow, sb + 7, vec![1], "superblock", "superblock checksum"),
            (&shallow, sb + 40, vec![0], "superblock", "superblock checksum"),
            (&shallow, sb + 373, vec![2], "superblock checksum", "superblock checksum"),
            (&shallow, 2 * k + 11, vec![1], "block number", "group checksum"),
            (&shallow, log, vec![0xed, 0x41], "inode kind", "inode checksum"),
            (&shallow, log + 26, vec![0], "inode kind", "inode checksum"),
            (&shallow, log + 26, vec![2], LINKED, "inode checksum"),
            (&shallow, log + 32, vec![0x10], LINKED, "inode checksum"),
            (&shallow, log + 34, vec![0x18], LINKED, "inode checksum"),
            (&shallow, log + 32, vec![0x20], LINKED, "inode checksum"),
            (&shallow, boot + 33, vec![0x10], "indexed directory", "inode checksum"),
            (&shallow, root + 33, vec![0x10], "indexed directory", "inode checksum"),
            // Inodes that hold an extended attribute.
            (&shallow, log + 34, vec![0x28], ATTRIBUTE, "inode checksum"),
            (&shallow, boot + 34, vec![0x28], ATTRIBUTE, "inode checksum"),
            (&shallow, root + 34, vec![0x28], ATTRIBUTE, "inode checksum"),
            (&shallow, shallow.inode(7) + 34, vec![0x20], ATTRIBUTE, "inode checksum"),
            (&shallow, shallow.inode(8) + 34, vec![0x28], ATTRIBUTE, "inode checksum"),
            // The group has no inodes yet. Then the root, `/boot`, the log and the journal are free.
            (&shallow, 2 * k + 18, vec![1], FREE_INODE, "group checksum"),
            (&shallow, (BITMAP + 1) * k, vec![0xfd], FREE_INODE, "inode bitmap checksum"),
            (&shallow, (BITMAP + 1) * k + 1, vec![0x7b], FREE_INODE, "inode bitmap checksum"),
            (&shallow, (BITMAP + 1) * k + 1, vec![0x77], FREE_INODE, "inode bitmap checksum"),
            (&shallow, (BITMAP + 1) * k, vec![0x7f], FREE_INODE, "inode bitmap checksum"),
            (&shallow, sb + 40, vec![36], "superblock", "superblock checksum"),
            // Descriptor checksums of the older kind alone.
            (&shallow, sb + 100, vec![0x7b, 0], FEATURE, FEATURE),
            (&shallow, sb + 32, vec![0, 0x10], "superblock", "superblock checksum"),
            (&shallow, sb + 32, vec![0, 0x40], "superblock", "superblock checksum"),
            (&shallow, sb, vec![0x40], "superblock", "superblock checksum"),
            (&shallow, sb + 224, vec![0], "journal elsewhere", "superblock checksum"),
            // The log is in blocks 2048 to 2111. Its first journal write would go over the block
            // bitmap. With the inode bitmap there, that is not one. Then what group 5 has in group 0.
            (&shallow, 2 * k, vec![1, 8], OVER, "group checksum"),
            (&shallow, 2 * k + 4, vec![1, 8], "inode bitmap checksum", "group checksum"),
            (&shallow, 2 * k + 5 * 64, vec![0x3f, 8], OVER, "group checksum"),
            (&shallow, 2 * k + 5 * 64 + 4, vec![0, 8], OVER, "group checksum"),
            (&shallow, 2 * k + 5 * 64 + 8, vec![0xf9, 7], OVER, "group checksum"),
            (&shallow, 2 * k + 127 * 64 + 8, vec![0x3f, 8], OVER, "group checksum"),
            (&shallow, 2 * k + 127 * 64 + 36, vec![1], "block number", "group checksum"),
            (&shallow, 2 * k + 18, vec![2], "no block bitmap", "group checksum"),
            // One block of the log is free: the first, one between, the last.
            (&shallow, BITMAP * k + 255, vec![0x7f], FREE, "block bitmap checksum"),
            (&shallow, BITMAP * k + 260, vec![0xef], FREE, "block bitmap checksum"),
            (&shallow, BITMAP * k + 263, vec![0x3f], FREE, "block bitmap checksum"),
            // The journal's last block, the resize inode's list, and extended attributes.
            (&shallow, shallow.inode(8) + 60, vec![0x9d, 7], OVER, "inode checksum"),
            (&shallow, shallow.inode(7) + 92, vec![0, 8], OVER, "inode checksum"),
            (&shallow, log + 104, vec![0x3f, 8], OVER, "inode checksum"),
            (&shallow, boot + 104, vec![0, 8], OVER, "inode checksum"),
            (&shallow, log + 34, vec![0], "inode without plain extents", "inode checksum"),
            (&shallow, log + 40, vec![0], "extent tree", "inode checksum"),
            (&shallow, log + 46, vec![2], "extent tree", "inode checksum"),
            (&shallow, boot + 4, vec![24, 0], "directory size", "inode checksum"),
            (&shallow, boot + 4, vec![0, 8], "directory size", "inode checksum"),
            (&shallow, root + 4, vec![0, 4], "directory size", "inode checksum"),
            (&shallow, 22 * k + 4, vec![6], "directory entry", "directory checksum"),
            (&shallow, 21 * k + 4, vec![0], "directory entry", "directory checksum"),
            (&shallow, 21 * k + 48, vec![b'X'], "no such file in /boot", "directory checksum"),
            (&shallow, 21 * k, doubled, "directory entry", "directory checksum"),
            (&shallow, 22 * k - 5, vec![0], "directory checksum", "directory checksum"),
            // The index of a tree with a leaf: its first key past the extent, then a second one
            // that does not grow, and one inside the extent.
            (&deep, log + 52, vec![5], "extent tree", "inode checksum"),
            (&deep, log + 42, vec![2], "extent tree", "inode checksum"),
            (&deep, log + 42, [vec![2], vec![0; 21], vec![32, 0, 0, 0, LEAF as u8]].concat(), "extent tree", "inode checksum"),
            (&deep, LEAF * k + 2, vec![0], "extent tree", "extent tree"),
            (&deep, LEAF * k + 12, vec![1], "file in pieces", "extent checksum"),
        ];
        for (files, at, bytes, fault, checksum) in cases {
            let mut card = duck_disk(files);
            card.put(at, &bytes);
            let mut sealed = Emmc { disk: card.disk.clone(), ..Emmc::new() };
            assert_eq!(refusal(card), LogFault::Ext4(checksum), "{at} {bytes:?}");
            files.seal(&mut sealed);
            assert_eq!(refusal(sealed), LogFault::Ext4(fault), "{at} {bytes:?}, sealed");
        }
        // A deleted entry of that name is none. A file system without checksums is judged by the rest.
        // Metadata right before and after the log is not over it. Both kinds of descriptor checksums
        // together are the newer kind.
        for (at, bytes, sealed) in [(21 * k, doubled_free, true), (sb + 101, vec![0], false), (sb + 100, vec![0x7b], true), (2 * k + 5 * 64 + 8, vec![0xf8, 7], true),
            (2 * k + 5 * 64, vec![0x40, 8], true), (shallow.inode(8) + 60, vec![0x9c, 7], true)] {
            let mut card = duck_disk(&shallow);
            card.put(at, &bytes);
            if sealed { shallow.seal(&mut card); }
            assert!(Box::<EmmcLog<_>>::default().open(&emmc(card), armed(), false).is_ok(), "{at}");
        }
    }

    #[test]
    fn an_inode_that_is_no_file_or_free_is_refused() {
        let files = Files::new(1024);
        let log = files.inode(12);
        let feature: (u64, &[u8]) = (1024 + 96, &[0xc2, 6]);
        // A file system may have attributes in inodes. The log is not one of them.
        assert!(Box::<EmmcLog<_>>::default().open(&emmc(changed(&files, &[feature])), armed(), false).is_ok());
        assert_eq!(refusal(changed(&files, &[feature, (log + 32, &0x28_0000u32.to_le_bytes())])), LogFault::Ext4("inode of an attribute"));
        // Without checksums, the flag and the bitmap alone decide.
        let plain: (u64, &[u8]) = (1024 + 101, &[0]);
        let bitmap = (BITMAP + 1) * 1024;
        for (at, bytes) in [(2048 + 18, &[1][..]), (bitmap + 1, &[0x77]), (bitmap, &[0xfd])] {
            assert_eq!(refusal(changed(&files, &[plain, (at, bytes)])), LogFault::Ext4("free inode"), "{at}");
        }
        // Any bit of the bitmap, also of an inode nobody asks for, and either half of its checksum.
        for at in [bitmap + 3, 2048 + 26, 2048 + 58] {
            let mut card = duck_disk(&files);
            let old = card.get(at, 1)[0];
            card.put(at, &[old ^ 0x10]);
            // The descriptor's own checksum is right.
            card.put(2048 + 30, &[0; 2]);
            let seed = crc32c(crc32c(!0, &card.get(1024 + 104, 16)), &[0; 4]);
            let sum = crc32c(seed, &card.get(2048, 64)).to_le_bytes();
            card.put(2048 + 30, &sum[..2]);
            assert_eq!(refusal(card), LogFault::Ext4("inode bitmap checksum"), "{at}");
        }
    }

    /// `changes` to a sound disk, with every checksum made right again.
    fn changed(files: &Files, changes: &[(u64, &[u8])]) -> Emmc {
        let mut card = duck_disk(files);
        for &(at, bytes) in changes { card.put(at, bytes); }
        files.seal(&mut card);
        card
    }

    #[test]
    fn a_log_over_the_file_systems_own_blocks_is_refused() {
        const OVER: LogFault = LogFault::Ext4("file over metadata");
        let opens = |card| Box::<EmmcLog<_>>::default().open(&emmc(card), armed(), false).is_ok();
        let sb = 1024;
        // A log across the start of a group. 0, 1 and the powers of 3, 5 and 7 have a superblock there.
        for (group, copy) in [(1, true), (2, false), (3, true), (4, false), (5, true), (6, false), (7, true), (9, true), (15, false), (21, false), (25, true), (27, true),
            (49, true), (50, false), (81, true), (125, true), (127, false)] {
            let files = Files::at(1024, Files::new(1024).group(group) - 32);
            // Over the start, and over the last block of descriptors.
            for files in [&files, &Files::at(1024, files.group(group) + 8)] {
                if copy { assert_eq!(refusal(duck_disk(files)), OVER, "group {group}"); } else { assert!(opens(duck_disk(files)), "group {group}"); }
            }
            // A log that ends where the group starts, or starts after its descriptors.
            for log in [files.group(group) - 64, files.group(group) + 9] { assert!(opens(duck_disk(&Files::at(1024, log))), "group {group}"); }
        }
        for block in [2048, 4096] {
            let group = Files::new(block).group(3);
            assert_eq!(refusal(duck_disk(&Files::at(block, group))), OVER);
            assert!(opens(duck_disk(&Files::at(block, group - 64))));
        }
        // Without sparse superblocks, or with two chosen ones, any group may have one. Room for more
        // descriptors belongs to them.
        let files = Files::at(1024, Files::new(1024).group(2) - 32);
        for change in [(sb + 100, &[0x6a][..]), (sb + 93, &[2])] { assert_eq!(refusal(changed(&files, &[change])), OVER); }
        let files = Files::at(1024, Files::new(1024).group(3) + 200);
        assert!(opens(changed(&files, &[(sb + 206, &[191])])));
        assert_eq!(refusal(changed(&files, &[(sb + 206, &[192])])), OVER);
        // The second group's bitmap counts too.
        let files = Files::at(1024, Files::new(1024).group(2) - 32);
        let mut card = duck_disk(&files);
        files.mark(&mut card, files.log + 32, false);
        files.seal(&mut card);
        assert_eq!(refusal(card), LogFault::Ext4("file in free blocks"));
        // The quotas' files and the list of orphans. Inode 8, no longer the journal's, stands for each.
        let files = Files::new(1024);
        for (features, field) in [([(sb + 92, &[0x38, 0][..]), (sb + 100, &[0x6b, 5])], 576), ([(sb + 92, &[0x38, 0]), (sb + 100, &[0x6b, 5])], 580),
            ([(sb + 92, &[0x38, 0]), (sb + 100, &[0x6b, 5])], 620), ([(sb + 92, &[0x38, 0x10]), (sb + 100, &[0x6b, 4])], 640)] {
            let with = |start: &[u8]| changed(&files, &[features[0], features[1], (sb + 224, &[0]), (sb + field, &[8]), (files.inode(8) + 60, start)]);
            assert!(opens(with(&[0x9c, 7])), "{field}");
            assert_eq!(refusal(with(&[0x9d, 7])), OVER, "{field}");
        }
    }

    #[test]
    fn a_directory_with_an_index_is_refused() {
        // `/boot` as an index and one block of names. The root block's names are `.` and `..`, whose
        // length hides the index: one entry, to block 1, and the checksum behind room for 123.
        let files = Files::new(1024);
        let k = 1024;
        let boot = files.inode(11);
        let mut index = le(&[(0, 11, 4), (4, 12, 2), (6, 1, 1), (7, 2, 1), (8, 0x2e, 1), (12, 2, 4), (16, 1012, 2), (18, 2, 1), (19, 2, 1), (20, 0x2e2e, 2),
            (28, 1, 1), (29, 8, 1), (32, 123, 2), (34, 1, 2), (36, 1, 4)], 1024);
        let mut card = changed(&files, &[(boot + 4, &2048u32.to_le_bytes()), (boot + 33, &[0x10]), (boot + 40, &node(&[(0, 23, 1), (1, 21, 1)], 4, 60))]);
        let seed = crc32c(crc32c(crc32c(!0, &card.get(1024 + 104, 16)), &11u32.to_le_bytes()), &card.get(boot + 100, 4));
        let sum = crc32c(crc32c(seed, &index[..40]), &[0; 8]);
        index[1020..].copy_from_slice(&sum.to_le_bytes());
        for flip in [0, 1] {
            index[1020] ^= flip;
            card.put(23 * k, &index);
            assert_eq!(refusal(Emmc { disk: card.disk.clone(), ..Emmc::new() }), LogFault::Ext4("indexed directory"));
        }
        // Without the flag, the index is no list of names.
        let card = changed(&files, &[(boot + 4, &2048u32.to_le_bytes()), (boot + 40, &node(&[(0, 23, 1), (1, 21, 1)], 4, 60)), (23 * k, &index)]);
        assert_eq!(refusal(card), LogFault::Ext4("directory checksum"));
    }

    #[test]
    fn the_boot_log_file_must_be_marked_at_both_ends() {
        let files = Files::new(1024);
        let (first, last) = (files.start(), files.start() + LOG_SECTORS as u64 - 1);
        for (lba, range, fault) in [(first, 0..24, "head"), (last, 480..490, "tail"), (last, 496..504, "tail")] {
            for at in range {
                let mut card = duck_disk(&files);
                card.sector(lba)[at] ^= 0x10;
                assert_eq!(refusal(card), LogFault::Mark(fault), "{lba} {at}");
            }
        }
        // Sound marks of a file that has moved since, or of another length.
        for (start, count) in [(first + 2, 128), (first, 126)] {
            let mut card = duck_disk(&files);
            card.sector(first)[..24].copy_from_slice(&marks(start, count).0);
            assert_eq!(refusal(card), LogFault::Mark("head"));
        }
        // Anything between the marks that is not the log's own.
        for lba in [first + 1, first + 64, last - 1] {
            let mut card = duck_disk(&files);
            card.sector(lba)[511] = 1;
            assert_eq!(refusal(card), LogFault::Mark("record"));
        }
        // A whole record that this log never writes: its generation belongs elsewhere or is none, or
        // no such boot, length or reason exists. With a wrong CRC the same is a write cut short.
        let sound = (5u32, 1u32, 480u64, 2u64);
        for (at, (generation, boot, len, reason), possible) in [(5, sound, true), (5, (5 + 126, 9, 0, 4), true), (5, (5, 5, 0, 3), true), (5, (5, 1, 1, 1), true),
            // A boot that has written nothing, up to the last number there is, and records without text.
            (5, (5, 6, 1, 2), false), (1, (1, u32::MAX, 1, 2), false), (5, (5, 1, 0, 1), false), (5, (5, 1, 0, 2), false), (6, sound, false), (0, (0, 1, 1, 1), false), (5, (5, 0, 1, 1), false),
            (5, (5, 1, 481, 2), false), (5, (5, 1, 0xffff, 2), false), (5, (5, 1, 1, 0), false), (5, (5, 1, 1, 5), false)] {
            for whole in [true, false] {
                let mut card = duck_disk(&files);
                let mut record = le(&[(0, u64::from(u32::from_le_bytes(*b"MKPR")), 4), (4, generation.into(), 4), (8, boot.into(), 4), (16, len, 2), (18, reason, 2)], 512);
                let crc = crc32_ieee(&record) ^ u32::from(!whole);
                record[28..32].copy_from_slice(&crc.to_le_bytes());
                card.sector(first + 1 + at).copy_from_slice(&record);
                if whole && !possible {
                    assert_eq!(refusal(card), LogFault::Mark("impossible record"), "{generation} {boot} {len} {reason}");
                } else {
                    let found = Box::<EmmcLog<_>>::default().open(&emmc(card), armed(), false).unwrap();
                    assert_eq!(found.boot, if whole { boot + 1 } else { 1 });
                }
            }
        }
    }

    #[test]
    fn boots_log_to_new_records_of_one_file_and_to_nothing_else() {
        let files = Files::new(1024);
        let card = duck_disk(&files);
        let (before, io) = (card.disk.clone(), emmc(card));
        let (start, latch) = (files.start(), Latch::new());
        for boot in 1..=3 {
            let mut log: Log = Box::default();
            log.append(b"before the file is known");
            assert_eq!(log.open(&io, armed(), false).unwrap().boot, boot);
            let next = io.dev.borrow().records(start).last().map_or(1, |r| r.0 + 1);
            let place = |n: u32| start + 1 + u64::from(next + n) % RECORDS;
            io.dev.borrow_mut().commands.clear();
            log.flush(Reason::Progress, 0, &latch, NEVER).unwrap();
            assert_eq!(io.dev.borrow().commands, [], "nothing new");
            let mut text: Vec<u8> = format!("boot {boot}\n").into_bytes();
            log.append(&text);
            log.flush(Reason::Early, 7, &latch, NEVER).unwrap();
            text.resize(1000, b'x');
            log.append(&text[7..]);
            log.flush(Reason::Progress, 8, &latch, NEVER).unwrap();
            assert_eq!(io.dev.borrow().written(), [0, 1, 2, 3].map(place), "each to a new sector");
            assert_eq!(io.dev.borrow().text(start, boot), text);
            let found: Vec<_> = io.dev.borrow().records(start).iter().rev().take(4).map(|r| (r.0 - next, r.2, r.3, r.4, r.5.len())).collect();
            assert_eq!(found, [(3, 967, 2, 8, 33), (2, 487, 2, 8, 480), (1, 7, 2, 8, 480), (0, 0, 1, 7, 7)]);
            // More than the file holds.
            let long: Vec<u8> = (0..RECORDS as usize * TEXT + 500).map(|n| b'a' + (n % 23) as u8).collect();
            log.append(&long);
            log.flush(if boot == 1 { Reason::Fatal } else { Reason::TrialEnd }, 9, &latch, NEVER).unwrap();
            assert_eq!(io.dev.borrow().text(start, boot), long[500..], "the oldest text is gone");
            assert!(io.dev.borrow().records(start).iter().all(|r| (r.1, r.3) == (boot, if boot == 1 { 3 } else { 4 })));
            let writes = io.dev.borrow().count(24);
            log.append(b"after the end");
            log.flush(Reason::Fatal, 9, &latch, NEVER).unwrap();
            assert_eq!(io.dev.borrow().count(24), writes, "the last flush ends the log");
        }
        // Only the records have changed: no other sector of the disk, and neither mark.
        let card = io.dev.borrow();
        assert!(card.disk.iter().all(|(lba, sector)| (start + 1..=start + RECORDS).contains(lba) || before.get(lba) == Some(sector)));
        assert!(before.keys().all(|lba| card.disk.contains_key(lba)));
    }

    #[test]
    fn a_flush_cut_short_loses_only_what_it_was_writing() {
        let files = Files::new(1024);
        let start = files.start();
        // A full ring, then a flush over its oldest records that fails at every possible write.
        for cut in 1..=4 {
            let io = emmc(duck_disk(&files));
            let mut log: Log = Box::default();
            log.open(&io, armed(), false).unwrap();
            let long = vec![b'o'; RECORDS as usize * TEXT];
            log.append(&long);
            log.flush(Reason::Progress, 0, &Latch::new(), NEVER).unwrap();
            let old = io.dev.borrow().records(start);
            assert_eq!(old.len() as u64, RECORDS);
            let failing = Some((24, io.dev.borrow().count(24) + cut, 0x10_8000));
            io.dev.borrow_mut().fail = failing;
            log.append(&vec![b'n'; 3 * TEXT + 1]);
            assert_eq!(log.flush(Reason::Progress, 0, &Latch::new(), NEVER), Err(LogFault::Command(24, 0x10_8000)));
            // The power went in the middle of that sector: half new, half old.
            let hurt = start + 1 + u64::from(old[RECORDS as usize - 1].0 + cut as u32) % RECORDS;
            io.dev.borrow_mut().fail = None;
            io.dev.borrow_mut().sector(hurt)[4..200].fill(0xee);
            let kept = io.dev.borrow().records(start);
            assert_eq!(kept[..RECORDS as usize - cut], old[cut..], "what was there and not yet replaced is whole");
            assert_eq!(kept.len(), RECORDS as usize - 1);
            assert!(kept[RECORDS as usize - cut..].iter().all(|r| r.5.iter().all(|&b| b == b'n')));
            // The next boot goes on from the newest whole record, first over the hurt one.
            let mut log: Log = Box::default();
            assert_eq!(log.open(&io, armed(), false).unwrap().boot, 2);
            log.append(b"back");
            log.flush(Reason::Early, 0, &Latch::new(), NEVER).unwrap();
            assert_eq!(*io.dev.borrow().written().last().unwrap(), hurt);
            assert_eq!(io.dev.borrow().text(start, 2), b"back");
        }
        // No room for new generations, or for another boot.
        for (generation, boot) in [(u32::MAX / 2 + 1, 1), (u32::MAX, 1), (u32::MAX, u32::MAX)] {
            let mut card = duck_disk(&files);
            let mut record = le(&[(0, u64::from(u32::from_le_bytes(*b"MKPR")), 4), (4, u64::from(generation), 4), (8, u64::from(boot), 4), (16, 1, 2), (18, 2, 2)], 512);
            let crc = crc32_ieee(&record);
            record[28..32].copy_from_slice(&crc.to_le_bytes());
            card.sector(start + 1 + u64::from(generation) % RECORDS).copy_from_slice(&record);
            assert_eq!(refusal(card), LogFault::Mark("generation"));
        }
    }

    #[test]
    fn nothing_is_logged_after_the_last_flush() {
        let latch = Latch::new();
        assert_eq!(latch.get(), None);
        assert!(latch.set(Reason::Fatal));
        assert!(!latch.set(Reason::TrialEnd), "the first reason stays");
        assert_eq!(latch.get(), Some(Reason::Fatal));

        // Another core fails while the second of four sectors is written.
        let files = Files::new(1024);
        let latch = std::rc::Rc::new(Latch::new());
        let io = emmc(Emmc { failure: Some((2, latch.clone())), ..duck_disk(&files) });
        let mut log: Log = Box::default();
        log.open(&io, armed(), false).unwrap();
        let mut text = vec![b'p'; 4 * TEXT];
        log.append(&text);
        log.flush(Reason::Progress, 0, &latch, NEVER).unwrap();
        assert_eq!(io.dev.borrow().count(24), 2, "it stops after the sector under way");
        let end = io.dev.borrow().commands.len();
        assert_eq!(io.dev.borrow().commands[end - 3..].iter().map(|c| c.0).collect::<Vec<_>>(), [13; 3], "which the card has stored");
        for reason in [Reason::Progress, Reason::Early] { log.flush(reason, 0, &latch, NEVER).unwrap(); }
        assert_eq!(io.dev.borrow().count(24), 2);
        log.append(b"panic");
        text.extend(b"panic");
        log.flush(latch.get().unwrap(), 0, &latch, NEVER).unwrap();
        for reason in [Reason::Progress, Reason::TrialEnd] {
            log.append(b"late");
            log.flush(reason, 0, &latch, NEVER).unwrap();
        }
        let card = io.dev.borrow();
        assert_eq!(card.text(files.start(), 1), text);
        assert_eq!(card.records(files.start()).iter().map(|r| r.3).collect::<Vec<_>>(), [2, 2, 3, 3, 3]);
        assert_eq!(card.written()[2..], [5, 4, 3].map(|n| files.start() + 1 + n), "the newest text first");
    }

    #[test]
    fn a_slow_card_cannot_outlast_the_watchdog() {
        let files = Files::new(1024);
        // Every command waits 30 ms for the lines.
        let io = emmc(Emmc { drag: 15_000, ..duck_disk(&files) });
        assert!(matches!(refused(&io, false), LogFault::Deadline(17)));
        // About 200 ms for each sector, so 25 s for the file.
        for last in [false, true] {
            let io = emmc(Emmc { busy: 18_000, ..duck_disk(&files) });
            let mut log: Log = Box::default();
            log.open(&io, armed(), false).unwrap();
            log.append(&vec![b'x'; RECORDS as usize * TEXT]);
            let then = io.now_us();
            assert_eq!(log.flush(if last { Reason::Fatal } else { Reason::Progress }, 0, &Latch::new(), NEVER), Err(LogFault::Deadline(24)));
            assert!((4_800_000..6_000_000).contains(&(io.now_us() - then)), "{}", io.now_us() - then);
            let card = io.dev.borrow();
            assert!((10..60).contains(&card.count(24)), "{}", card.count(24));
            assert_eq!(card.programming, 0, "no write is left half done");
            let newest = card.records(files.start()).last().unwrap().0;
            assert_eq!(newest == RECORDS as u32, last, "a last flush has the newest text");
        }
    }

    #[test]
    fn a_faulty_card_or_controller_is_refused() {
        let files = Files::new(1024);
        // Every error of the controller, at every command, and a controller that says nothing.
        for (index, from) in [(13, 1), (13, 2), (8, 1), (17, 1), (17, 75)] {
            for status in (17..32).map(|bit| 1 << bit | 0x8000).chain([0, 0x3_8000]) {
                assert_eq!(refusal(Emmc { fail: Some((index, from, status)), ..duck_disk(&files) }), LogFault::Command(index, status), "CMD{index}");
            }
        }
        // Nobody answers. Only this goes on to the next address, and only until one answers.
        let io = emmc(Emmc { address: 3, ..duck_disk(&files) });
        assert_eq!(refused(&io, false), LogFault::Command(13, SILENCE));
        assert_eq!(io.dev.borrow().commands, [(13, 1 << 16), (13, 2 << 16)]);
        assert_eq!(refusal(Emmc { fail: Some((13, 2, SILENCE)), ..duck_disk(&files) }), LogFault::Command(13, SILENCE));
        let io = emmc(Emmc { address: 2, ..duck_disk(&files) });
        assert!(Box::<EmmcLog<_>>::default().open(&io, armed(), false).is_ok());
        assert_eq!(io.get(EMMC + 0x34), 0x0fff_0033, "every error is enabled");
        // The card reports an error, also one left from the loader. A refused transfer frees the lines.
        for bit in [7, 13, 15, 16, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31] {
            for index in [13, 8, 17] {
                let io = emmc(Emmc { verdict: (index, 1 << bit), ..duck_disk(&files) });
                assert_eq!(refused(&io, false), LogFault::Card(1 << bit | 0x900));
                assert_eq!(io.writes_to(EMMC + 0x2c).len(), usize::from(index != 13), "CMD{index}");
            }
        }
        // The controller holds an old error, is not running, or a line is busy or stuck in its reset.
        for bit in 15..32 {
            let io = emmc(duck_disk(&files));
            io.set(EMMC + 0x30, 1 << bit);
            assert_eq!(refused(&io, false), LogFault::Host(1 << bit));
            assert_eq!((io.dev.borrow().commands.len(), io.get(EMMC + 0x30)), (0, 1 << bit), "it is not cleared");
        }
        let io = emmc(duck_disk(&files));
        io.set(EMMC + 0x30, 0x43);
        assert!(Box::<EmmcLog<_>>::default().open(&io, armed(), false).is_ok(), "old events are no errors");
        let io = emmc(duck_disk(&files));
        io.set(EMMC + 0x2c, 0x000e_0003);
        assert_eq!(refused(&io, false), LogFault::Clock(0x000e_0003));
        assert_eq!(io.writes(), []);
        // A busy data line does not keep the card from being asked.
        for (lines, index) in [(1, 13), (3, 13), (2, 8)] {
            let io = emmc(duck_disk(&files));
            io.set(EMMC + 0x24, lines);
            assert_eq!(refused(&io, false), LogFault::Busy(index));
        }
        for clock in [0x010e_000f, 0x020e_000f, 0x040e_000f] {
            let io = emmc(duck_disk(&files));
            io.set(EMMC + 0x2c, clock);
            assert_eq!(refused(&io, false), LogFault::Clock(clock), "a reset that has not ended");
            assert_eq!(io.writes(), []);
        }
        // The width and power of the bus, its mode, and whether both fit: one line, 8 lines at HS200
        // and HS400, 4 at double data rate. Then both widths, a mode without lines for it, none that
        // exists, tuning, and power at no voltage.
        for (control, mode, timing, fits) in [(0, 0, 0, true), (0x0f04, 1, 1, true), (0x0f20, 0xb, 2, true), (0x0b20, 7, 3, true), (0x0b02, 4, 1, true), (0x20, 3, 0x12, true),
            (0x22, 0, 0, false), (0, 3, 2, false), (0, 4, 1, false), (2, 7, 3, false), (0x20, 5, 0, false), (0x20, 6, 0, false), (0x20, 0x43, 2, false),
            (0x0120, 0, 0, false), (0x0920, 0, 0, false)] {
            let mut card = duck_disk(&files);
            card.ext_csd[185] = timing;
            let io = emmc(card);
            (io.set(EMMC + 0x28, control), io.set(EMMC + 0x3c, mode << 16));
            if fits {
                assert_eq!(Box::<EmmcLog<_>>::default().open(&io, armed(), false).unwrap().setup.control, [control, mode << 16]);
            } else {
                assert_eq!(refused(&io, false), LogFault::Control(control, mode << 16));
                assert_eq!(io.writes(), []);
            }
        }
        // The card's mode against the host's. HS400 needs 8 lines and a host in it, HS200 more than one
        // line, and only high speed has a double rate. The upper half is the driver strength.
        for (control, mode, timing, fits) in [(0, 0, 3, false), (2, 0, 3, false), (0x20, 0, 3, false), (0x20, 3, 3, false), (0x20, 7, 0x13, true), (0x20, 7, 2, false), (0x20, 7, 1, false),
            (0, 0, 2, false), (2, 0, 2, true), (0x20, 1, 2, true), (2, 4, 2, false), (2, 4, 0, false), (0x20, 4, 0x41, true), (0x20, 3, 1, false), (0x20, 3, 0, false), (0, 1, 1, true),
            (0, 0, 4, false), (0x20, 7, 7, false), (0x20, 3, 0x0f, false), (0x20, 0, 0xf4, false)] {
            let mut card = duck_disk(&files);
            card.ext_csd[185] = timing;
            let io = emmc(card);
            (io.set(EMMC + 0x28, control), io.set(EMMC + 0x3c, mode << 16));
            if fits {
                assert_eq!(Box::<EmmcLog<_>>::default().open(&io, armed(), false).unwrap().setup.hs_timing, timing);
            } else {
                assert_eq!(refused(&io, false), LogFault::Timing(timing, control, mode << 16));
                assert_eq!(io.dev.borrow().count(17), 0, "refused before any sector is read");
            }
        }
        for (address, index, status) in [(3, 13, SILENCE), (1, 17, 0x20_8001)] {
            let fail = Some((17, 1, 0x20_8001));
            assert_eq!(refusal(Emmc { address, fail, stuck: true, ..duck_disk(&files) }), LogFault::Stuck(index, status), "not the next address");
        }
    }

    #[test]
    fn a_failed_write_ends_the_log() {
        let files = Files::new(1024);
        let command = |status| Some((24, 1, status));
        // A write is refused, never asks for its data, or fails while the card programs.
        for (fail, verdict, busy, fault, resets) in [(command(0x1_8000), (0, 0), 2, LogFault::Command(24, 0x1_8000), 1),
            (command(1), (0, 0), 2, LogFault::Command(24, 0), 1), (None, (24, 1 << 26), 2, LogFault::Card(0x0400_0900), 1),
            (None, (13, 1 << 26), 0, LogFault::Card(0x0400_0900), 0), (None, (0, 0), u32::MAX, LogFault::Deadline(13), 0)] {
            let io = emmc(duck_disk(&files));
            let mut log: Log = Box::default();
            log.open(&io, armed(), false).unwrap();
            log.append(b"text");
            {
                let mut card = io.dev.borrow_mut();
                (card.fail, card.verdict, card.busy) = (fail, verdict, busy);
            }
            let then = io.now_us();
            let latch = Latch::new();
            assert_eq!(log.flush(Reason::Progress, 0, &latch, NEVER), Err(fault));
            assert!(io.now_us() - then < 1_200_000, "a failing kernel waits longer than this for the write");
            assert_eq!(io.writes_to(EMMC + 0x2c).len(), resets);
            let commands = io.dev.borrow().commands.len();
            log.append(b"more");
            assert_eq!(log.flush(Reason::Progress, 0, &latch, NEVER), Ok(()), "told once");
            assert_eq!(log.flush(Reason::Fatal, 0, &latch, NEVER), Err(fault), "and in the last report");
            assert_eq!(io.dev.borrow().commands.len(), commands, "the card is left alone");
        }
    }

    #[test]
    fn a_failure_after_the_kernels_own_is_still_told() {
        // Another core fails while this write is under way, and then the write does too. Nothing is
        // printed any more, so the last flush has to say it.
        let latch = std::rc::Rc::new(Latch::new());
        let io = emmc(Emmc { failure: Some((1, latch.clone())), fail: Some((24, 1, 0x20_8000)), ..duck_disk(&Files::new(1024)) });
        let mut log: Log = Box::default();
        log.open(&io, armed(), false).unwrap();
        log.append(b"text");
        assert_eq!(log.flush(Reason::Progress, 0, &latch, NEVER), Err(LogFault::Command(24, 0x20_8000)));
        log.append(b"panic");
        assert_eq!(log.flush(latch.get().unwrap(), 0, &latch, NEVER), Err(LogFault::Command(24, 0x20_8000)));
        assert_eq!(io.dev.borrow().count(24), 1);
    }

    #[test]
    fn a_closed_log_writes_nothing() {
        let (io, latch) = (emmc(duck_disk(&Files::new(1024))), Latch::new());
        let mut log: Log = Box::default();
        log.open(&io, armed(), false).unwrap();
        log.append(b"text");
        log.close();
        for reason in [Reason::Progress, Reason::Fatal] { assert_eq!(log.flush(reason, 0, &latch, NEVER), Ok(())); }
        assert_eq!((io.dev.borrow().count(24), latch.is_programming()), (0, false));
    }

    #[test]
    fn a_reset_waits_for_the_card() {
        const FED_NS: u64 = 3_000_000_000;
        assert_eq!(wdog::last_reset_ns(FED_NS), 21_000_000_000, "2 s before the armed period ends at the earliest");
        let files = Files::new(1024);
        // How often the card says after the failure that it is still busy, by the flush that failed.
        for (reason, busy) in [(Reason::Progress, 0), (Reason::Progress, 100_000), (Reason::Fatal, 100_000), (Reason::Progress, u32::MAX), (Reason::TrialEnd, u32::MAX)] {
            let (io, latch) = (emmc(Emmc { busy: u32::MAX, ..duck_disk(&files) }), Latch::new());
            let mut log: Log = Box::default();
            log.open(&io, armed(), false).unwrap();
            log.append(b"text");
            assert!(!latch.is_programming());
            assert_eq!(log.flush(reason, 0, &latch, NEVER), Err(LogFault::Deadline(13)));
            assert!(latch.is_programming(), "nobody has seen the end of the write");
            if reason == Reason::Progress { assert_eq!(log.flush(Reason::Fatal, 0, &latch, NEVER), Err(LogFault::Deadline(13))); }
            assert!(latch.is_programming(), "and the last flush does not hide it");
            io.dev.borrow_mut().programming = busy;
            let commands = io.dev.borrow().commands.len();
            let until = io.now_us() + 5_000_000;
            // Another core still has the log at first.
            let (mut tries, mut held) = (0, Some(&mut *log));
            let done = before_reset(&io, &latch, until, || { tries += 1; held.take_if(|_| tries > 3) });
            if busy == u32::MAX {
                assert_eq!(done, Err(LogFault::Deadline(13)));
                assert!((until..until + 20).contains(&io.now_us()), "it gives up in time");
            } else {
                assert_eq!(done, Ok(()));
                assert!(io.now_us() < until);
                assert_eq!(io.dev.borrow().programming, 0);
            }
            assert_eq!(latch.is_programming(), done.is_err());
            assert!(io.dev.borrow().commands[commands..].iter().all(|c| c.0 == 13), "the card is only asked");
            // A core that died with the log in its hands never gives it back.
            let (then, none) = (io.now_us(), || None::<&mut EmmcLog<&MockMmio<Emmc>>>);
            assert_eq!(before_reset(&io, &latch, then + 1_000_000, none), if done.is_ok() { Ok(()) } else { Err(LogFault::Held) });
            assert_eq!(io.now_us() - then >= 1_000_000, done.is_err());
        }
        // A write that never reached the card, or that it refused, and lines that never leave their reset.
        for (fail, verdict, stuck) in [(Some((24, 1, SILENCE)), (0, 0), false), (None, (24, 1 << 26), false), (Some((24, 1, SILENCE)), (0, 0), true)] {
            let (io, latch) = (emmc(duck_disk(&files)), Latch::new());
            let mut log: Log = Box::default();
            log.open(&io, armed(), false).unwrap();
            log.append(b"text");
            { let mut card = io.dev.borrow_mut(); (card.fail, card.verdict, card.stuck) = (fail, verdict, stuck); }
            log.flush(Reason::Fatal, 0, &latch, NEVER).unwrap_err();
            let (then, mut held) = (io.now_us(), Some(&mut *log));
            let done = before_reset(&io, &latch, then + 1_000_000, || held.take());
            if stuck { assert!(matches!(done, Err(LogFault::Stuck(13, _))), "{done:?}"); } else { assert_eq!(done, Ok(())); }
            assert!(io.now_us() - then < if stuck { 1_000_020 } else { 10_000 });
        }
    }

    #[test]
    fn no_write_starts_too_late_for_the_reset() {
        const MARGIN: u64 = 2_500_000;
        let files = Files::new(1024);
        for reason in [Reason::Progress, Reason::Fatal] {
            for (left, writes) in [(0, 0), (100_000, 0), (MARGIN - 1, 0), (MARGIN, 0), (MARGIN + 100, 1), (MARGIN + 150_000, 2)] {
                // About 0.1 s for each sector, of which there are three.
                let (io, latch) = (emmc(Emmc { busy: 18_000, ..duck_disk(&files) }), Latch::new());
                let mut log: Log = Box::default();
                log.open(&io, armed(), false).unwrap();
                log.append(&[b'x'; 3 * TEXT]);
                let until = io.now_us() + left;
                assert_eq!(log.flush(reason, 0, &latch, until), Err(LogFault::Deadline(24)));
                assert_eq!((io.dev.borrow().count(24), latch.is_programming()), (writes, false), "{left}");
                assert!(io.now_us() <= until);
            }
            // The last write that may start never ends, and the lines never leave their reset.
            for (fail, stuck) in [(None, false), (Some((24, 1, 0)), true)] {
                let (io, latch) = (emmc(Emmc { busy: u32::MAX, fail, stuck, ..duck_disk(&files) }), Latch::new());
                let mut log: Log = Box::default();
                log.open(&io, armed(), false).unwrap();
                log.append(b"text");
                let until = io.now_us() + MARGIN + 100;
                log.flush(reason, 0, &latch, until).unwrap_err();
                let mut held = Some(&mut *log);
                before_reset(&io, &latch, until, || held.take()).unwrap_err();
                assert!((until..until + 20).contains(&io.now_us()), "{stuck}");
                assert_eq!(io.dev.borrow().count(24), 1);
            }
        }
    }

    #[test]
    fn the_margin_counts_when_the_write_command_is_sent() {
        const MARGIN: u64 = 2_500_000;
        thread_local!(static SENT_US: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) });
        let files = Files::new(1024);
        // When the one CMD24 went out, if it did, with `left` before the reset and lines that read
        // as in use `drag` times.
        let sent = |reason, left: u64, drag| {
            let io = std::rc::Rc::new(emmc(duck_disk(&files)));
            board::IO.set(Some(io.clone()));
            let latch = Latch::new();
            let mut log: Log = Box::default();
            log.open(&*io, armed(), false).unwrap();
            log.append(b"text");
            io.dev.borrow_mut().drag = drag;
            io.dev.borrow_mut().meanwhile = Some(|| SENT_US.set(Some(board::PhysMmio(()).now_us())));
            let (commands, until) = (io.dev.borrow().commands.len(), io.now_us() + left);
            let written = log.flush(reason, 0, &latch, until);
            let sent = SENT_US.take();
            assert_eq!(io.dev.borrow().count(24), usize::from(sent.is_some()), "{left} {drag}");
            assert!(!latch.is_programming());
            if sent.is_some() { assert_eq!(written, Ok(())); } else {
                assert_eq!(written, Err(LogFault::Deadline(24)));
                // The reset has nothing to wait for, and the log is over.
                let mut held = Some(&mut *log);
                assert_eq!(before_reset(&*io, &latch, until, || held.take()), Ok(()));
                assert_eq!(log.flush(Reason::Progress, 0, &latch, NEVER), Ok(()));
                assert_eq!(io.dev.borrow().commands.len(), commands, "nothing reaches the card");
            }
            sent.map(|at| until - at)
        };
        for reason in [Reason::Progress, Reason::Fatal] {
            // To the microsecond: the first write that may start has just the margin left.
            let first = (MARGIN..MARGIN + 100).find_map(|left| sent(reason, left, 0));
            assert_eq!(first, Some(MARGIN));
            // The lines are free again after about 0.2 s: inside the margin, or ahead of it.
            assert_eq!(sent(reason, MARGIN + 100_000, 100_000), None);
            assert!(sent(reason, MARGIN + 300_000, 100_000).is_some_and(|left| left >= MARGIN));
        }
    }

    /// The board's own ways to a reset, with its one log.
    #[test]
    fn the_board_resets_ahead_of_its_watchdog() {
        let _turn = board::EMMC_TURN.lock();
        headless::start_over();
        thread_local!(static DONE_US: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
        let raw = || board::RAW.take();
        let start = |busy| {
            let io = std::rc::Rc::new(emmc(Emmc { busy, ..duck_disk(&Files::new(1024)) }));
            board::IO.set(Some(io.clone()));
            headless::open_boot_log(armed()).unwrap();
            headless::append(b"text", false);
            io
        };
        // Lets the last feed be so long ago. Returns when the reset must come.
        let fed = |io: &MockMmio<Emmc>, ago_us: u64| {
            io.delay_us(ago_us);
            let fed_us = io.now_us() - ago_us;
            board::FED_NS.set(fed_us * 1000);
            fed_us + 18_000_000
        };
        let gave_up = |fault: &str| vec![format!("[emmc] resetting, perhaps during a write, the card never got ready: {fault}")];

        // A flush while another core is stuck with the console's text. It gives up twice, in time.
        use board::arch::arm64::uart8250::{self, CONSOLE};
        use makepad_os_core::console_ring::SETTLE_NS;
        let start_of = Files::new(1024).start();
        let io = start(2);
        let logged = || String::from_utf8(io.dev.borrow().text(start_of, 1)).unwrap();
        fed(&io, 0);
        CONSOLE.push_chunk(b"<held>");
        CONSOLE.try_drain(6, |held| {
            CONSOLE.push_chunk(b"<mine>");
            let then = io.now_us();
            assert!(!uart8250::settle());
            assert!((SETTLE_NS / 1000..SETTLE_NS / 1000 + 10).contains(&(io.now_us() - then)));
            headless::flush_boot_log(Reason::Progress);
            assert_eq!(logged(), "text", "what the log has is written all the same");
            headless::append(held, false);
            held.len()
        });
        headless::flush_boot_log(Reason::Progress);
        const LACKS: &str = "[emmc] boot log flushed without the console's last lines\n";
        assert_eq!(logged(), format!("text{LACKS}<held><mine>"), "the next flush has the rest");
        // Another core writes to the card: nobody waits for it, and the text is there for the next flush.
        headless::append(b"<more>", false);
        io.dev.borrow_mut().meanwhile = Some(|| {
            CONSOLE.push_chunk(b"<late>");
            assert!(uart8250::settle() && CONSOLE.is_empty());
        });
        headless::flush_boot_log(Reason::Progress);
        assert!(logged().ends_with("<more>"));
        headless::flush_boot_log(Reason::Progress);
        assert!(logged().ends_with("<more><late>"));
        // Any core may flush, so only the boot core's early ones feed the watchdog.
        assert_eq!(board::FEEDS.get(), 0);
        headless::flush_early_boot_log(Reason::Progress);
        assert_eq!(board::FEEDS.take(), 1);

        // The loader's counter goes through the same lock, and the log goes on. The newest text stays in memory.
        let io = start(2);
        fed(&io, 0);
        let env = &mut *Box::new([0; ENV_BYTES]);
        assert_eq!(headless::boot_a_left(), None);
        assert_eq!((headless::confirm_boot_a(armed(), 1, env), headless::boot_a_left(), left_a(&io.dev.borrow())), (Ok(()), Some(1), 1));
        assert_eq!((headless::check_slot_a_image(armed(), env), headless::boot_a_left()), (Err(LogFault::Ext4("no such file in /boot")), Some(1)));
        let (image, sha256) = kernel(5000);
        assert_eq!(headless::flash_slot_a_image(armed(), env, &image, &sha256, || {}), Err(LogFault::Ext4("no such file in /boot")));
        assert_eq!((headless::confirm_boot_a(armed(), 0, env), headless::boot_a_left(), io.dev.borrow().written()), (Ok(()), Some(0), vec![P2, P2]));
        headless::append(b"<after>", false);
        headless::flush_boot_log(Reason::Progress);
        assert_eq!((io.dev.borrow().text(start_of, 1), headless::boot_number()), (b"text<after>".to_vec(), 1));
        let mut newest = [0; 11];
        let (total, _) = headless::copy_console_log(0, &mut []);
        assert_eq!((headless::copy_console_log(total - 11, &mut newest), &newest), ((total, 11), b"text<after>"));

        // A reboot while another core is stuck in CMD24 with the log in its hands. No line that is
        // logged after it waits for that core either: the lock would panic here.
        let io = start(2);
        let until = fed(&io, 1_000_000);
        io.dev.borrow_mut().meanwhile = Some(|| {
            headless::close_boot_log();
            kprintln!("still running");
            headless::flush_boot_log(Reason::Progress);
            DONE_US.set(board::PhysMmio(()).now_us());
        });
        headless::flush_boot_log(Reason::Progress);
        assert!((until..until + 20).contains(&DONE_US.get()), "{} {until}", DONE_US.get());
        assert_eq!((raw(), io.dev.borrow().count(24)), (gave_up("Held"), 1));
        // The log is free again, but its card may still be storing that write, or for ever.
        io.dev.borrow_mut().programming = u32::MAX;
        let until = fed(&io, 0);
        headless::close_boot_log();
        assert!((until..until + 20).contains(&io.now_us()));
        assert_eq!(raw(), gave_up("Deadline(13)"));
        io.dev.borrow_mut().programming = 1000;
        let until = fed(&io, 0);
        headless::close_boot_log();
        assert!(io.now_us() < until);
        assert_eq!((raw(), io.dev.borrow().programming, io.dev.borrow().count(24)), (vec![], 0, 1));

        // The kernel fails on the core of a thread that sleeps until the card has stored its sector. The report
        // gets the card, ends that write first, and the thread stays away from it for good.
        use board::arch::arm64::{irq::UNMASKED, sched_arm64::{MEANWHILE, SLEEPS}};
        irq_line::register(&DtbView::parse(&empty_tree()).unwrap());
        let io = start(2);
        fed(&io, 0);
        io.dev.borrow_mut().silent = Some(24);
        let signal = {
            let io = io.clone();
            move || io.get(EMMC + 0x38)
        };
        MEANWHILE.set(Some(Box::new(move || {
            assert_eq!((signal(), UNMASKED.with_borrow(|lines| lines.clone())), (0x0fff_0002, vec![irq_line::EMMC.intid()]), "its own event and the errors");
            assert!(headless::begin_fatal(1));
            headless::append_fatal_bytes(b"panic");
            headless::finish_fatal();
            assert_eq!(signal(), 0);
        })));
        let sleeper = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| headless::confirm_boot_a(armed(), 1, env))).expect_err("it goes on");
        assert_eq!(sleeper.downcast_ref::<&str>(), Some(&"sleeps for good"));
        assert_eq!((SLEEPS.take().len(), board::FATAL.take(), raw()), (2, Vec::<String>::new(), vec![]));
        let card = io.dev.borrow();
        assert_eq!((card.text(start_of, 1), card.written(), left_a(&card), card.programming), (b"panic".to_vec(), vec![P2, start_of + 1 + 1], 1, 0));
        drop(card);

        // It fails 17.9 s after the last feed, too late for any write.
        board::TRIAL.begin(0, 1);
        headless::start_over();
        let io = start(2);
        let until = fed(&io, 17_900_000);
        assert!(headless::begin_fatal(1) && !headless::begin_fatal(1), "the first reason stays");
        headless::append_fatal_bytes(b"panic");
        headless::finish_fatal();
        assert_eq!(io.dev.borrow().count(24), 0);
        let resets = board::RESETS.take();
        assert!(resets.len() == 1 && resets[0] <= until, "{resets:?} {until}");
        assert_eq!((raw(), board::FATAL.take()), (vec![], vec!["[emmc] the boot log lacks this report: Deadline(24)".to_string()]));

        // Then while another core holds the log in a write. The wait for it ends in time as well.
        headless::start_over();
        let io = start(2);
        let until = fed(&io, 0);
        assert!(headless::begin_fatal(1));
        io.dev.borrow_mut().meanwhile = Some(|| {
            board::PhysMmio(()).delay_us(17_900_000);
            headless::finish_fatal();
        });
        headless::finish_fatal();
        // One more millisecond is for the UART.
        assert!((until..until + 1_100).contains(&board::RESETS.take()[0]));
        assert_eq!((raw()[..1].to_vec(), io.dev.borrow().count(24)), (gave_up("Held"), 1));
        assert_eq!(board::FATAL.take()[0], "[emmc] the boot log lacks this report: its lock is held");
    }

    #[test]
    fn an_abandoned_transfer_is_stopped_once() {
        // The card still sends or wants data, or has ended that by itself just before CMD12.
        for (state, questions) in [(5, u32::MAX), (6, u32::MAX), (5, 1), (6, 1)] {
            let (io, latch) = (emmc(duck_disk(&Files::new(1024))), Latch::new());
            let mut log: Log = Box::default();
            log.open(&io, armed(), false).unwrap();
            log.append(b"text");
            io.dev.borrow_mut().fail = Some((24, 1, 1));
            assert_eq!(log.flush(Reason::Fatal, 0, &latch, NEVER), Err(LogFault::Command(24, 0)));
            io.dev.borrow_mut().left = Some((state, questions));
            let (then, mut held) = (io.now_us(), Some(&mut *log));
            assert_eq!(before_reset(&io, &latch, then + 1_000_000, || held.take()), Ok(()));
            assert!(io.now_us() - then < 10_000, "{} us", io.now_us() - then);
            assert_eq!((io.dev.borrow().count(12), io.dev.borrow().left, latch.is_programming()), (1, None, false));
        }
    }

    /// Every other user of the card when the kernel fails: one that sleeps loses it, one that runs gives it
    /// back soon, and nobody gets it afterwards.
    #[test]
    fn the_last_words_get_the_card_from_any_user() {
        use board::arch::arm64::{irq::UNMASKED, sched_arm64::MEANWHILE};
        let _turn = board::EMMC_TURN.lock();
        irq_line::register(&DtbView::parse(&empty_tree()).unwrap());
        let start_of = Files::new(1024).start();
        let on = |card: Emmc| {
            headless::start_over();
            let io = std::rc::Rc::new(emmc(card));
            board::IO.set(Some(io.clone()));
            board::FED_NS.set(0);
            io
        };
        let logging = || {
            let io = on(duck_disk(&Files::new(1024)));
            headless::open_boot_log(armed()).unwrap();
            headless::append(b"text", false);
            io
        };
        let read = || headless::stock_read_file(armed(), policy_check::PATH, &mut vec![0; policy_check::ROOM]);
        let fail = || {
            assert!(headless::begin_fatal(1));
            headless::append_fatal_bytes(b"panic");
        };
        // The kernel fails and ends while `work` sleeps, which never goes on.
        let taken = |io: &std::rc::Rc<MockMmio<Emmc>>, work: &dyn Fn()| {
            let io = io.clone();
            MEANWHILE.set(Some(Box::new(move || {
                assert!(io.get(EMMC + 0x38) != 0 && UNMASKED.with_borrow(|lines| *lines == [irq_line::EMMC.intid()]));
                fail();
                headless::finish_fatal();
                assert!(io.get(EMMC + 0x38) == 0 && UNMASKED.with_borrow(|lines| lines.is_empty()), "nothing can raise the line");
            })));
            let sleeper = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).expect_err("it goes on");
            assert_eq!(sleeper.downcast_ref::<&str>(), Some(&"sleeps for good"));
            assert_eq!((board::FATAL.take(), board::RAW.take()), (Vec::<String>::new(), Vec::<String>::new()));
        };

        // From a flush: its record goes out again, now with the report.
        let io = logging();
        io.dev.borrow_mut().silent = Some(24);
        taken(&io, &|| headless::flush_boot_log(Reason::Progress));
        let records: Vec<_> = io.dev.borrow().records(start_of).into_iter().map(|r| (r.0, r.2, r.3, r.5)).collect();
        assert_eq!(records, [(1, 0, Reason::Fatal as u16, b"textpanic".to_vec())]);
        assert_eq!(io.dev.borrow().written(), [start_of + 2; 2]);

        // From a read, of the card's description or a sector. The card is in the middle of the block.
        for command in [8, 17] {
            let io = logging();
            (io.dev.borrow_mut().silent, io.dev.borrow_mut().keeps) = (Some(command), true);
            taken(&io, &|| _ = read());
            assert_eq!((io.dev.borrow().text(start_of, 1), io.dev.borrow().count(12)), (b"textpanic".to_vec(), 1), "CMD{command}");
            // That flush has ended the log, so here there is none that knows the card.
            let io = on(Emmc { silent: Some(command), keeps: true, ..stock_disk(4096, Stock::default()) });
            taken(&io, &|| _ = read());
            assert_eq!(io.dev.borrow().count(24), 0);
        }

        // The sleeper wakes ahead of the report: it stops, and leaves the card ready for that.
        for command in [8, 17] {
            let io = logging();
            (io.dev.borrow_mut().silent, io.dev.borrow_mut().keeps) = (Some(command), true);
            MEANWHILE.set(Some(Box::new(fail)));
            let then = io.now_us();
            assert_eq!(read(), Err(LogFault::Stopped), "CMD{command}");
            assert!(io.now_us() - then < 10_000, "{} us", io.now_us() - then);
            assert_eq!((io.dev.borrow().count(12), io.dev.borrow().left), (1, None));
            // Nobody else gets the card, before the report or after it.
            let refused = || {
                let commands = io.dev.borrow().commands.len();
                assert_eq!(headless::open_boot_log(armed()).err(), Some(LogFault::Stopped));
                assert_eq!((read(), headless::slot_a_read_file(armed(), "x", &mut [])), (Err(LogFault::Stopped), Err(LogFault::Stopped)));
                assert_eq!(headless::stock_files(armed(), [("x", 1)]), Err(LogFault::Stopped));
                headless::flush_boot_log(Reason::Progress);
                assert_eq!(io.dev.borrow().commands.len(), commands);
            };
            refused();
            headless::finish_fatal();
            assert_eq!(io.dev.borrow().text(start_of, 1), b"textpanic");
            refused();
        }

        // A reader that runs ends with the sector it has.
        let io = on(stock_disk(4096, Stock::default()));
        io.dev.borrow_mut().at = 17;
        io.dev.borrow_mut().meanwhile = Some(|| assert!(headless::begin_fatal(1)));
        assert_eq!((read(), io.dev.borrow().count(17)), (Err(LogFault::Stopped), 1));

        // So does a flush, and the report's text does not wait for its card.
        let io = logging();
        io.dev.borrow_mut().meanwhile = Some(|| {
            let then = board::PhysMmio(()).now_us();
            assert!(headless::begin_fatal(1));
            headless::append_fatal_bytes(b"panic");
            assert!(board::PhysMmio(()).now_us() - then < 10);
        });
        headless::flush_boot_log(Reason::Progress);
        headless::finish_fatal();
        assert_eq!((io.dev.borrow().text(start_of, 1), io.dev.borrow().count(24)), (b"textpanic".to_vec(), 2));

        // A core that waits with its reset for the card goes on with that when another one fails.
        let io = logging();
        io.dev.borrow_mut().busy = u32::MAX;
        headless::flush_boot_log(Reason::Progress);
        {
            let mut card = io.dev.borrow_mut();
            (card.programming, card.at) = (1000, 13);
            card.meanwhile = Some(|| assert!(headless::begin_fatal(1)));
        }
        headless::close_boot_log();
        assert_eq!((headless::faulted(), io.dev.borrow().programming, board::RAW.take()), (true, 0, vec![]));
        board::RESETS.take();
        headless::start_over();
    }
}

/// A device tree with an empty root.
#[cfg(test)]
fn empty_tree() -> Vec<u8> {
    [0xd00d_feedu32, 72, 56, 72, 40, 17, 16, 0, 0, 16, 0, 0, 0, 0, 1, 0, 2, 9].iter().flat_map(|word| word.to_be_bytes()).collect()
}

/// The one thread that sleeps on a device's interrupt.
#[cfg(test)]
mod irq_line_tests {
    use super::{empty_tree, board::EMMC_TURN, board::arch::arm64::{irq::UNMASKED, sched_arm64::{MEANWHILE, SLEEPS, THREAD}}, lines::{headless::FAULTED, irq_line::{handle_irq, register, DeviceLine, EMMC, I2S1, PDM, SDMMC1, USB_OTG}, live_mic, live_speaker, AUDIO_BARRED}};
    use makepad_os_core::dtb::DtbView;
    use microduck_runtime::AudioStream;
    use std::{cell::Cell, rc::Rc};

    const INTID: u32 = 131;
    const MS: u64 = 1_000_000;

    fn meanwhile(what: impl FnOnce() + 'static) { MEANWHILE.set(Some(Box::new(what))); }
    fn unmasked() -> Vec<u32> { UNMASKED.with_borrow(|lines| lines.clone()) }

    #[test]
    fn a_line_wakes_its_thread_and_is_masked_but_for_the_wait() {
        static EARLY: DeviceLine = DeviceLine::new("test", "0", 2);
        assert!(!EARLY.can_park(), "the interrupt controller does not run yet");
        // The SoC's own number counts.
        register(&DtbView::parse(&empty_tree()).unwrap());
        assert!(SDMMC1.can_park() && SDMMC1.intid() == INTID);
        THREAD.set(0);
        assert!(!SDMMC1.can_park(), "no threads yet");
        THREAD.set(1);
        FAULTED.set(true);
        assert!(!SDMMC1.can_park(), "the others no longer run");
        FAULTED.set(false);
        assert!(!handle_irq(INTID + 1) && unmasked().is_empty());

        // The speaker's is SPI 53 at 0xfe410000, level-high, and the microphones' SPI 76 at 0xfe440000.
        let interrupts = |spi: u32, flags: u32| [0, spi, flags].iter().flat_map(|cell| cell.to_be_bytes()).collect::<Vec<u8>>();
        for (node, spi, flags, expected) in [("i2s@fe410000", 53, 4, true), ("i2s@fe410000", 52, 4, false), ("i2s@fe410000", 53, 1, false), ("i2s@fe400000", 53, 4, false)] {
            let tree = crate::tests::fdt(&[], &[(node, &[("interrupts", interrupts(spi, flags))])]);
            assert_eq!(I2S1.is_named_in(&DtbView::parse(&tree).unwrap()), expected, "{node} {spi} {flags}");
        }
        for (node, spi, flags, expected) in [("pdm@fe440000", 76, 4, true), ("pdm@fe440000", 75, 4, false), ("pdm@fe440000", 76, 1, false)] {
            let tree = crate::tests::fdt(&[], &[(node, &[("interrupts", interrupts(spi, flags))])]);
            assert_eq!(PDM.is_named_in(&DtbView::parse(&tree).unwrap()), expected, "{node} {spi} {flags}");
        }

        // The speaker's line is served at once. With the speaker off it is masked, and nobody is woken.
        assert_eq!((I2S1.intid(), I2S1.can_park()), (85, true));
        UNMASKED.set(vec![85]);
        assert!(handle_irq(85) && unmasked().is_empty() && I2S1.counts() == (0, 0));
        // Without a thread there is no speaker, and a stop has nothing to wait for.
        assert!(!live_speaker::start(None).has_speaker());
        live_speaker::stop_for("a test");
        // So it is with the microphones, and a barred sound leaves their registers alone: this thread has none.
        assert_eq!((PDM.intid(), PDM.can_park()), (108, true));
        UNMASKED.set(vec![108]);
        assert!(handle_irq(108) && unmasked().is_empty() && PDM.counts() == (0, 0));
        for is_barred in [false, true] {
            AUDIO_BARRED.store(is_barred, std::sync::atomic::Ordering::Relaxed);
            let mut ears = live_mic::start(None);
            ears.set_listening(true);
            assert!(!ears.has_mic() && !ears.read(&mut [0; 320]));
            live_mic::stop_for("a test");
        }
        let nothing = live_mic::LiveAudio::absent();
        assert!(!nothing.has_mic() && !nothing.has_speaker());
        assert_eq!(SLEEPS.take(), []);

        // The interrupt comes during the sleep.
        let device = Rc::new(Cell::new(false));
        let ready = || device.get();
        meanwhile({ let device = device.clone(); move || {
            assert_eq!(unmasked(), [INTID]);
            device.set(true);
            assert!(handle_irq(INTID) && unmasked().is_empty(), "the source is still there, and may not fire again");
        } });
        let enabled = Cell::new(false);
        SDMMC1.park(15 * MS, || enabled.set(true), ready);
        assert!(enabled.get() && unmasked().is_empty());
        assert_eq!((SLEEPS.take(), SDMMC1.counts()), (vec![15_000_000], (1, 0)));

        // The device is ready by the time it may raise the line: nobody sleeps.
        SDMMC1.park(15 * MS, || {}, ready);
        device.set(false);
        // It fired between the last wait and this one: nobody sleeps either, and only once.
        assert!(handle_irq(INTID));
        SDMMC1.park(15 * MS, || panic!("there is something to look at"), ready);
        assert_eq!((SLEEPS.take(), unmasked()), (vec![], vec![]));

        // Nothing comes. Then the device is done and its interrupt was not seen.
        SDMMC1.park(15 * MS, || {}, ready);
        meanwhile({ let device = device.clone(); move || device.set(true) });
        SDMMC1.park(7 * MS, || {}, ready);
        assert_eq!((SLEEPS.take(), SDMMC1.counts(), unmasked()), (vec![15_000_000, 7_000_000], (2, 1), vec![]));
    }

    /// A tree with one node, an interrupt parent's cells aside: its name, its SPI and its flags.
    fn tree(name: &str, spi: u32, flags: u32) -> Vec<u8> {
        let padded = |text: &str| {
            let mut bytes = text.as_bytes().to_vec();
            bytes.resize((text.len() + 1).next_multiple_of(4), 0);
            bytes
        };
        let words = |words: &[u32]| words.iter().flat_map(|word| word.to_be_bytes()).collect::<Vec<u8>>();
        let nodes = [words(&[1, 0, 1]), padded(name), words(&[3, 12, 0, 0, spi, flags, 2, 2, 9])].concat();
        let strings = 56 + nodes.len() as u32;
        [words(&[0xd00d_feed, strings + 11, 56, strings, 40, 17, 16, 0, 11, nodes.len() as u32, 0, 0, 0, 0]), nodes, b"interrupts\0".to_vec()].concat()
    }

    #[test]
    fn the_usb_port_and_the_emmc_have_their_own_lines() {
        let _turn = EMMC_TURN.lock();
        for (line, other, name, spi, intid) in [(&USB_OTG, &EMMC, "usb@fcc00000", 169, 201), (&EMMC, &USB_OTG, "mmc@fe310000", 19, 51)] {
            assert_eq!(line.intid(), intid);
            // The tree confirms it, or does not know it: the line is in use all the same.
            for (bytes, is_named) in [(tree(name, spi, 4), true), (tree(name, spi + 1, 4), false), (tree(name, spi, 1), false), (empty_tree(), false)] {
                let dtb = DtbView::parse(&bytes).unwrap();
                assert_eq!((line.is_named_in(&dtb), other.is_named_in(&dtb)), (is_named, false), "{name}");
                register(&dtb);
                assert!(line.can_park());
            }
            let before = (line.counts().0, other.counts().0);
            meanwhile(move || assert!(unmasked() == [intid] && handle_irq(intid) && unmasked().is_empty()));
            line.park(MS, || {}, || false);
            assert_eq!((SLEEPS.take(), line.counts().0, other.counts().0), (vec![1_000_000], before.0 + 1, before.1));
        }
    }

    #[test]
    fn the_usb_port_is_ready_once_its_controller_counts_an_event() {
        use makepad_os_core::drv::Mmio;
        use std::cell::RefCell;
        use usb_dwc3_gadget::dwc3::{events_pending, mask_events, GEVNTCOUNT, GEVNTSIZ};
        #[derive(Default)]
        struct Otg { bytes: Cell<u32>, sizes: RefCell<Vec<u32>> }
        impl Mmio for Otg {
            fn r8(&self, _: u32) -> u8 { panic!("whole words alone") }
            fn r16(&self, _: u32) -> u16 { panic!("whole words alone") }
            fn r32(&self, off: u32) -> u32 { if off == GEVNTCOUNT { self.bytes.get() } else { 0 } }
            fn w8(&self, _: u32, _: u8) { panic!("whole words alone") }
            fn w16(&self, _: u32, _: u16) { panic!("whole words alone") }
            fn w32(&self, off: u32, v: u32) {
                assert_eq!(off, GEVNTSIZ);
                self.sizes.borrow_mut().push(v);
            }
        }
        static LINE: DeviceLine = DeviceLine::new("test", "0", 3);
        let port = Rc::new(Otg::default());
        let wait = || LINE.park(15 * MS, || mask_events(&*port, false), || events_pending(&*port));
        assert!(!events_pending(&*port));
        meanwhile({ let port = port.clone(); move || port.bytes.set(4) });
        wait();
        assert!(events_pending(&*port));
        wait();
        // Only the first one slept. The size is there each time, without the mask in bit 31.
        assert_eq!((SLEEPS.take(), port.sizes.take()), (vec![15_000_000], vec![4096; 2]));
    }

    #[test]
    fn a_wake_from_elsewhere_ends_any_wait_and_is_never_lost() {
        static LINE: DeviceLine = DeviceLine::new("test", "0", 1);
        meanwhile(|| LINE.wake());
        LINE.park(u64::MAX, || {}, || false);
        meanwhile(|| LINE.wake());
        LINE.sleep(u64::MAX);
        assert_eq!(SLEEPS.take(), [i64::MAX; 2]);
        LINE.wake();
        LINE.sleep(u64::MAX);
        assert_eq!((SLEEPS.take(), unmasked(), LINE.counts()), (vec![], vec![], (0, 0)));
        // That one is used up.
        LINE.sleep(MS);
        assert_eq!(SLEEPS.take(), [1_000_000]);
    }
}

/// The pictures: from a pattern through the encoder's thread and the slots to the link.
#[cfg(test)]
mod vepu_stream_tests {
    use super::{empty_tree, board::arch::arm64::{irq::UNMASKED, sched_arm64::{MEANWHILE, SLEEPS}}, lines::{irq_line::{handle_irq, register, DeviceLine, VEPU540}, vepu_stream::{self, *}}};
    use makepad_os_core::dtb::DtbView;
    use microduck_runtime::H264Stream;
    use rk3566_vepu540::{PicSize, Source, State, VepuError, VepuIrq};
    use std::{cell::{Cell, RefCell}, rc::Rc, sync::atomic::{AtomicU32, Ordering}};

    const SIZE: PicSize = match PicSize::new(320, 240) { Ok(size) => size, Err(_) => panic!() };
    const PERIOD_MS: u64 = 1_000 / FPS;

    fn live() -> &'static Live { Box::leak(Box::new(Live::new())) }

    /// The encoder's thread is not there, but its pictures are wanted.
    fn open() -> (&'static Live, LiveVepuStream) {
        let live = live();
        Filming::new(live, Mock::default(), Blank, Desk::default()).unwrap();
        (live, LiveVepuStream::new(live, || ()))
    }

    fn held(stream: &LiveVepuStream, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        for (n, part) in out.chunks_mut(7).enumerate() { stream.read(n * 7, part); }
        out
    }

    #[test]
    fn the_reader_keeps_its_picture_and_then_gets_the_newest() {
        let (live, mut stream) = open();
        assert!(stream.is_there() && stream.hold().is_none());
        assert!(live.publish(&[1; 100], SIZE, 10) && live.publish(&[2; 50], SIZE, 20));
        let meta = stream.hold().unwrap();
        assert_eq!((meta.width, meta.height, meta.len, meta.pts_ms, meta.keyframe), (320, 240, 50, 20, true), "the newest");
        // The thread goes on in the other slot, over what nobody has read.
        for n in 3..=9 { assert!(live.publish(&[n; 80], SIZE, n.into())); }
        assert_eq!(held(&stream, 50), [2; 50], "still the same picture");
        stream.release();
        assert_eq!((stream.hold().unwrap().pts_ms, held(&stream, 80)), (9, vec![9; 80]));
        stream.release();
        assert!(stream.hold().is_none(), "each picture once");
        let mut untouched = [7; 4];
        stream.read(0, &mut untouched);
        assert_eq!(untouched, [7; 4], "nothing is held");

        assert!(live.publish(&[4; SLOT_BYTES], SIZE, 1) && !live.publish(&[5; SLOT_BYTES + 1], SIZE, 2));
        assert_eq!(stream.hold().unwrap().len, SLOT_BYTES, "one that is too long takes nobody's place");
        stream.read(SLOT_BYTES - 2, &mut untouched);
        assert_eq!(untouched, [4, 4, 7, 7]);
        stream.read(SLOT_BYTES + 1, &mut untouched);
        assert!(!LiveVepuStream::absent().is_there() && LiveVepuStream::absent().hold().is_none());
    }

    #[test]
    fn a_picture_that_is_too_long_leaves_the_unread_one() {
        let (live, mut stream) = open();
        assert!(live.publish(&[1; 100], SIZE, 10) && stream.hold().is_some());
        assert!(live.publish(&[2; 50], SIZE, 20) && !live.publish(&[3; SLOT_BYTES + 1], SIZE, 30));
        assert_eq!(held(&stream, 100), [1; 100]);
        assert_eq!((stream.hold().unwrap().pts_ms, held(&stream, 50)), (20, vec![2; 50]));
    }

    #[test]
    fn a_reader_that_goes_gives_its_picture_back() {
        let (live, mut stream) = open();
        // There are two slots, so the third picture finds one only if they came back.
        for n in 1..=3 {
            assert!(live.publish(&[n; 10], SIZE, n.into()) && stream.hold().is_some(), "{n}");
            stream = LiveVepuStream::new(live, || ());
        }
    }

    #[test]
    fn no_picture_is_torn_between_two_threads() {
        let (live, mut stream) = open();
        std::thread::scope(|threads| {
            let writer = threads.spawn(|| for n in 1..=4_000u32 { assert!(live.publish(&[n as u8; 300][..100 + n as usize % 200], SIZE, n), "there is always a slot"); });
            let mut last = 0;
            loop {
                let is_last = writer.is_finished();
                if let Some(meta) = stream.hold() {
                    assert!(meta.pts_ms > last && meta.len == 100 + meta.pts_ms as usize % 200);
                    assert!(held(&stream, meta.len).iter().all(|&byte| byte == meta.pts_ms as u8));
                    last = meta.pts_ms;
                    stream.release();
                } else if is_last { break; }
            }
            assert_eq!(last, 4_000);
        });
    }

    thread_local! { static NOW_NS: Cell<u64> = const { Cell::new(0) }; }

    #[test]
    fn a_picture_is_done_only_once_its_interrupt_has_come() {
        const MS: u64 = 1_000_000;
        let meanwhile = |what: Box<dyn FnOnce()>| MEANWHILE.set(Some(what));
        let pass = |ms: u64| NOW_NS.set(NOW_NS.get() + ms * MS);
        let unmasked = || UNMASKED.with_borrow(|lines| lines.clone());
        static EARLY: DeviceLine = DeviceLine::new("test", "0", 4);
        assert!(!LineIrq { line: &EARLY, now_ns: || NOW_NS.get() }.wait_frame_done(100 * MS, || true), "without an interrupt controller nobody sleeps");
        let mut irq = LineIrq { line: &VEPU540, now_ns: || NOW_NS.get() };
        register(&DtbView::parse(&empty_tree()).unwrap());
        assert_eq!((VEPU540.intid(), rk3566_vepu540::ENCODER_INTID), (172, 172));

        // It comes, and the line is masked from then on.
        meanwhile(Box::new(move || { assert_eq!(unmasked(), [172]); pass(8); assert!(handle_irq(172)); }));
        assert!(irq.wait_frame_done(100 * MS, || true));
        assert_eq!((SLEEPS.take(), unmasked()), (vec![100_000_000], vec![]));

        // The encoder is done and the line says nothing: that is no end, but a missing interrupt.
        meanwhile(Box::new(move || pass(100)));
        assert!(!irq.wait_frame_done(100 * MS, || true));
        assert_eq!((SLEEPS.take(), unmasked()), (vec![100_000_000], vec![]));

        // Somebody ends the wait, which is no interrupt either.
        let over = Rc::new(Cell::new(false));
        let is_over = over.clone();
        meanwhile(Box::new(move || { pass(3); over.set(true); VEPU540.wake(); }));
        assert!(!irq.wait_unless(100 * MS, || true, || is_over.get()));
        assert_eq!((SLEEPS.take(), unmasked()), (vec![100_000_000], vec![]));

        // A request wakes the thread, then an interrupt without a picture. It sleeps on, for what is left.
        let done = Rc::new(Cell::new(false));
        let seen = done.clone();
        meanwhile(Box::new(move || {
            pass(10);
            VEPU540.wake();
            MEANWHILE.set(Some(Box::new(move || {
                pass(20);
                handle_irq(172);
                MEANWHILE.set(Some(Box::new(move || { pass(5); done.set(true); handle_irq(172); })));
            })));
        }));
        assert!(irq.wait_frame_done(100 * MS, || seen.get()));
        assert_eq!((SLEEPS.take(), unmasked()), (vec![100_000_000, 90_000_000, 70_000_000], vec![]));
    }

    /// An encoder that does what the next of `plan` says, or works.
    #[derive(Default)]
    struct Mock { state: Option<State>, is_calibrated: bool, desk: Desk, source: Vec<u8> }

    #[derive(Clone, Default)]
    struct Desk(Rc<DeskState>);

    #[derive(Default)]
    struct DeskState {
        ms: Cell<u64>,
        plan: RefCell<std::collections::VecDeque<(VepuError, State)>>,
        /// What the encoder was told, with the QP of each picture.
        told: RefCell<Vec<(&'static str, u8)>>,
        coded: Cell<usize>,
        others: RefCell<Option<Box<dyn FnMut(u64) -> bool>>>,
        stopper_woken: Cell<u32>,
        pictures: Cell<u32>,
    }

    impl Mock {
        fn next(&mut self, what: &'static str, qp: u8) -> Result<(), VepuError> {
            assert!(self.state != Some(State::Dead), "a dead encoder is left alone: {what}");
            self.desk.0.told.borrow_mut().push((what, qp));
            let Some((error, state)) = self.desk.0.plan.borrow_mut().pop_front() else { return Ok(()) };
            self.state = Some(state);
            Err(error)
        }
    }

    impl Encoder for Mock {
        fn state(&self) -> State { self.state.unwrap_or(State::Off) }
        fn is_calibrated(&self) -> bool { self.is_calibrated }
        fn bring_up(&mut self, _: &mut [u8]) -> Result<(), VepuError> {
            self.next("on", 0)?;
            (self.state, self.is_calibrated) = (Some(State::Ready), true);
            Ok(())
        }
        fn source(&mut self) -> &mut [u8] { &mut self.source }
        fn encode(&mut self, _: &Source, qp: u8, out: &mut [u8]) -> Result<usize, VepuError> {
            assert_eq!(self.state(), State::Ready);
            self.next("picture", qp)?;
            self.desk.0.ms.set(self.desk.0.ms.get() + 8);
            out[..self.desk.0.coded.get()].fill(qp);
            Ok(self.desk.0.coded.get())
        }
        fn power_down(&mut self) -> Result<(), VepuError> {
            match self.state() {
                State::Dead => return Err(VepuError::Dead),
                State::Off => return Ok(()),
                State::Ready => {}
            }
            self.next("off", 0)?;
            self.state = Some(State::Off);
            Ok(())
        }
    }

    struct Blank;
    impl Nv12FrameSource for Blank {
        fn layout(&self) -> Source { Source::nv12(SIZE, rk3566_vepu540::ColourRange::Full) }
        fn next_picture(&mut self, _: &mut [u8], _: &dyn Fn() -> bool) -> bool { true }
    }

    impl Host for Desk {
        fn now_ns(&self) -> u64 { self.0.ms.get() * 1_000_000 }
        fn sleep(&self, ns: u64) {
            let end = self.0.ms.get().saturating_add(ns.div_ceil(1_000_000));
            while self.0.ms.get() < end {
                self.0.ms.set(self.0.ms.get() + 1);
                assert!(self.0.ms.get() < 1_000_000, "sleeps for good");
                if self.0.others.borrow_mut().as_mut().is_some_and(|others| others(self.0.ms.get())) { return; }
            }
        }
        fn wake_stopper(&self, busy: &AtomicU32) {
            assert_eq!(busy.load(Ordering::Relaxed), 0);
            self.0.stopper_woken.set(self.0.stopper_woken.get() + 1);
        }
        fn wake_reader(&self) { self.0.pictures.set(self.0.pictures.get() + 1); }
        fn store_log(&self) {}
    }

    /// A camera that takes 2 s to start, and tells the desk what it is asked.
    struct Slow(Desk);
    impl Nv12FrameSource for Slow {
        fn layout(&self) -> Source { Blank.layout() }
        fn start(&mut self, is_stopped: &dyn Fn() -> bool) {
            self.0.0.told.borrow_mut().push(("source on", 0));
            let end = self.0.0.ms.get() + 2_000;
            while self.0.0.ms.get() < end && !is_stopped() { self.0.sleep(1_000_000); }
        }
        fn next_picture(&mut self, _: &mut [u8], _: &dyn Fn() -> bool) -> bool { true }
        fn stop(&mut self) { self.0.0.told.borrow_mut().push(("source off", 0)); }
    }

    #[test]
    fn the_source_is_on_around_the_encoder_and_its_start_ends_with_a_stop() {
        let (desk, live) = (Desk::default(), live());
        desk.0.coded.set(12_000);
        let mut thread = Filming::new(live, Mock { desk: desk.clone(), ..Mock::default() }, Slow(desk.clone()), desk.clone()).unwrap();
        let mut stream = LiveVepuStream::new(live, || ());
        *desk.0.others.borrow_mut() = Some(Box::new(move |ms| {
            match ms {
                10 | 1_000 => { stream.hold(); }
                500 => assert!(!live.stop()),
                _ => return false,
            }
            true
        }));
        let whats = || std::mem::take(&mut *desk.0.told.borrow_mut()).into_iter().map(|(what, _)| what).filter(|what| *what != "picture").collect::<Vec<_>>();
        let session = thread.serve().unwrap();
        assert!(session.ended.is_ok() && session.off.is_ok() && desk.0.ms.get() <= 501 && live.stop(), "{session}");
        assert_eq!(whats(), ["source on", "source off"], "the encoder stays off");
        let session = thread.serve().unwrap();
        assert!(session.pictures > 0 && live.is_there(), "{session}");
        assert_eq!(whats(), ["source on", "on", "off", "source off"]);
    }

    /// Somebody watches from `from` to `to`, in ms, and looks every 5 ms.
    fn watch(desk: &Desk, mut stream: LiveVepuStream, from: u64, to: u64) {
        *desk.0.others.borrow_mut() = Some(Box::new(move |ms| (from..to).contains(&ms) && ms % 5 == 0 && { stream.hold(); true }));
    }

    fn filming(desk: &Desk, live: &'static Live) -> Filming<Mock, Blank, Desk> {
        desk.0.coded.set(12_000);
        Filming::new(live, Mock { desk: desk.clone(), ..Mock::default() }, Blank, desk.clone()).unwrap()
    }

    fn count(desk: &Desk, what: &str) -> usize { desk.0.told.borrow().iter().filter(|(told, _)| *told == what).count() }

    #[test]
    fn the_encoder_is_on_only_while_somebody_watches() {
        let (desk, live) = (Desk::default(), live());
        assert!(!live.is_there());
        let mut thread = filming(&desk, live);
        assert!(live.is_there() && desk.0.told.borrow().is_empty(), "nobody has asked yet");
        watch(&desk, LiveVepuStream::new(live, || ()), 1_000, 3_000);
        let session = thread.serve().unwrap();
        assert!(session.ended.is_ok() && session.off.is_ok(), "{session}");
        // 2 s of watching and the 5 s after it.
        assert!((6_990..7_100).contains(&(desk.0.ms.get() - 1_000)), "{}", desk.0.ms.get());
        assert!((7 * FPS as u32 - 2..=7 * FPS as u32 + 2).contains(&session.pictures), "{session}");
        assert_eq!((count(&desk, "on"), count(&desk, "off"), desk.0.pictures.get()), (1, 1, session.pictures));
        assert!(LiveVepuStream::new(live, || ()).hold().is_none(), "the next viewer gets no old picture");
    }

    #[test]
    fn a_stop_turns_it_off_within_a_picture_and_the_next_request_on_again() {
        let (desk, live) = (Desk::default(), live());
        let mut thread = filming(&desk, live);
        assert!(live.stop() && live.stop(), "it is off already, and may be told so twice");
        let mut stream = LiveVepuStream::new(live, || ());
        *desk.0.others.borrow_mut() = Some(Box::new(move |ms| {
            match ms {
                100..500 => { stream.hold(); }
                500 => assert!(!live.stop() && !live.stop()),
                600 => assert!(live.stop() && live.stop()),
                700 => { stream.hold(); }
                _ => return false,
            }
            true
        }));
        let session = thread.serve().unwrap();
        assert!(session.ended.is_ok() && desk.0.ms.get() <= 500 + PERIOD_MS && desk.0.stopper_woken.get() == 1, "{session} at {}", desk.0.ms.get());
        assert!(live.stop() && live.is_there());
        *desk.0.told.borrow_mut() = vec![];
        let session = thread.serve().unwrap();
        assert!(session.pictures > 0 && count(&desk, "on") == 1 && count(&desk, "off") == 1, "{session}");
    }

    #[test]
    fn a_failure_is_outlasted_but_not_three_in_a_row_and_never_a_dead_encoder() {
        let run = |plan: &[(VepuError, State)]| {
            let (desk, live) = (Desk::default(), live());
            let mut thread = filming(&desk, live);
            desk.0.plan.borrow_mut().extend(plan.iter().copied());
            watch(&desk, LiveVepuStream::new(live, || ()), 1, 3_000);
            let session = thread.serve().unwrap();
            (session.ended, session.failed, live.is_there(), desk, thread)
        };
        let lost = VepuError::InterruptMissing { status: 1 };
        // The recovery worked: the next picture follows, in the same session. The first entry is the start's.
        let (ended, failed, is_there, desk, mut thread) = run(&[(VepuError::Deadline, State::Off)]);
        assert_eq!((ended, failed, is_there), (Err(VepuError::Deadline), 0, true));
        assert_eq!(desk.0.ms.get(), 1_000 + 5, "a second of rest after the request at 5 ms");
        desk.0.plan.borrow_mut().clear();
        let session = thread.serve().unwrap();
        assert!(session.ended.is_ok() && session.pictures > 0);

        // Three starts in a row fail.
        let (_, _, is_there, desk, mut thread) = run(&[(VepuError::WrongVersion(1), State::Off); 3]);
        assert!(is_there && thread.serve().is_some() && thread.serve().is_some() && thread.serve().is_none());
        assert_eq!((count(&desk, "on"), count(&desk, "picture")), (3, 0));

        // Nothing touches a dead one again, and the driver hears that there is none.
        let (desk, live) = (Desk::default(), super::vepu_stream_tests::live());
        let mut thread = filming(&desk, live);
        watch(&desk, LiveVepuStream::new(live, || ()), 1, 3_000);
        desk.0.plan.borrow_mut().push_back((VepuError::Dead, State::Dead));
        let session = thread.serve().unwrap();
        assert!(session.ended == Err(VepuError::Dead) && session.off == Err(VepuError::Dead));
        let told = desk.0.told.borrow().len();
        let mut stream = LiveVepuStream::new(live, || panic!("nobody is there to be woken"));
        assert!(!stream.is_there() && stream.hold().is_none() && live.stop() && thread.serve().is_none());
        assert_eq!(desk.0.told.borrow().len(), told);

        // In the middle of a stream: two are outlasted, a third is not.
        for (failures, goes_on) in [(2, true), (3, false)] {
            let (desk, live) = (Desk::default(), super::vepu_stream_tests::live());
            let mut thread = filming(&desk, live);
            let (plan, mut stream) = (desk.clone(), LiveVepuStream::new(live, || ()));
            *desk.0.others.borrow_mut() = Some(Box::new(move |ms| {
                if ms == 300 { plan.0.plan.borrow_mut().extend([(lost, State::Ready)].repeat(failures)); }
                if ms < 1_000 { stream.hold(); }
                ms < 1_000
            }));
            let session = thread.serve().unwrap();
            assert_eq!((session.ended.is_ok(), session.failed, live.is_there()), (goes_on, failures as u32, goes_on), "{session}");
            assert_eq!(count(&desk, "off"), 1, "it could be stopped, so its power goes");
        }
    }

    #[test]
    fn an_encoder_that_does_not_go_off_ends_the_pictures() {
        let (desk, live) = (Desk::default(), live());
        let mut thread = filming(&desk, live);
        let (plan, mut stream) = (desk.clone(), LiveVepuStream::new(live, || ()));
        let stuck = VepuError::Power { address: 0, found: 0 };
        *desk.0.others.borrow_mut() = Some(Box::new(move |ms| {
            match ms {
                1..100 => { stream.hold(); }
                100 => {
                    live.stop();
                    // The error alone must do, whatever the state says.
                    plan.0.plan.borrow_mut().push_back((stuck, State::Off));
                }
                _ => return false,
            }
            true
        }));
        let session = thread.serve().unwrap();
        assert!(session.ended.is_ok() && session.off == Err(stuck) && count(&desk, "off") == 1, "{session}");
        assert!(!live.is_there() && live.stop() && desk.0.stopper_woken.get() == 1, "and a stop has nothing to wait for");
        assert!(thread.serve().is_none());
    }

    #[test]
    fn long_pictures_get_coarser_and_short_ones_finer() {
        for (len, last_qp) in [(40_000, 48), (17_000, 48), (12_000, 30), (1_000, 20)] {
            let (desk, live) = (Desk::default(), live());
            let mut thread = filming(&desk, live);
            desk.0.coded.set(len);
            watch(&desk, LiveVepuStream::new(live, || ()), 1, 100);
            let session = thread.serve().unwrap();
            assert!(session.ended.is_ok());
            assert_eq!(desk.0.told.borrow().iter().rfind(|told| told.0 == "picture").unwrap().1, last_qp, "{len}");
        }
        // One that fits nowhere is no failure.
        let (desk, live) = (Desk::default(), live());
        let (mut thread, plan) = (filming(&desk, live), desk.clone());
        let mut stream = LiveVepuStream::new(live, || ());
        *desk.0.others.borrow_mut() = Some(Box::new(move |ms| {
            if ms == 100 { plan.0.plan.borrow_mut().push_back((VepuError::OutputTooSmall { needed: 90_000 }, State::Ready)); }
            ms < 200 && { stream.hold(); true }
        }));
        let session = thread.serve().unwrap();
        assert!(session.ended.is_ok() && (session.failed, session.too_long) == (0, 1), "{session}");
        assert!(desk.0.told.borrow().contains(&("picture", 36)));
    }

    #[test]
    fn the_pattern_moves_and_counts() {
        let mut pattern = TestPattern::new().unwrap();
        let layout = pattern.layout();
        assert_eq!((layout.size, layout.stride, layout.chroma_offset), (SIZE, 320, 76_800));
        let mut pictures = vec![vec![1; 115_200]; 6];
        for picture in &mut pictures { assert!(pattern.next_picture(picture, &|| false)); }
        let (first, last) = (&pictures[0], &pictures[5]);
        assert_eq!([0, 40, 319].map(|x| first[x]), [255, 226, 0], "white, yellow, black");
        assert_eq!(first[76_800..][80..82], [171, 1], "cyan");
        assert_eq!((&first[20..320], &first[76_800 + 20..][..300]), (&last[..300], &last[76_800..][..300]), "4 pixels to the left each time");
        assert_eq!((&first[160 * 320..][..18], &last[223 * 320..][..16]), (&[0, 17, 34, 51, 68, 85, 102, 119, 136, 153, 170, 187, 204, 221, 238, 255, 0, 17][..], &first[160 * 320..][..16]));
        let digits: Vec<u8> = (0..16).map(|n| last[239 * 320 + n * 20 + 10] / 255).collect();
        assert_eq!(digits, [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1], "the sixth picture is number 5");
        assert!(last[76_800 + 80 * 320..].iter().all(|&byte| byte == 128));
    }

    #[test]
    fn without_a_thread_there_are_no_pictures_and_a_stop_waits_for_nothing() {
        assert!(!vepu_stream::start(None).is_there());
        vepu_stream::stop_for("a test");
        assert_eq!(SLEEPS.take(), []);
    }
}

/// The head camera's pictures, from the sensor's start to the encoder's buffer.
#[cfg(test)]
mod csi_camera_tests {
    use super::{empty_tree, lines::{csi_camera::{Bus, Counts, HeadCamera, Host}, irq_line::VICAP, vepu_memory::{ALLOCATED, WRITTEN}, vepu_stream::{Nv12FrameSource, TestPattern}}, pinmux::PMU_GRF, wiring::CAMERA_BUS};
    use makepad_os_core::dtb::DtbView;
    use makepad_os_rk3399_soc::{i2c, mmio::{MockDevice, MockMmio, MockRegs}};
    use rk3566_csi::{CameraI2c, CameraMmio, I2cError, VICAP_INTID};
    use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

    const PD_STATE: u32 = 0xfdd9_0098;
    const SENSOR_GATE: u32 = 0xfdd2_034c;
    const PHY_STATE: u32 = 0xfdfb_0014;
    const CTRL0: u32 = 0xfdfe_0080;
    const INTSTAT: u32 = 0xfdfe_0128;
    const MMU_STATUS: u32 = 0xfdfe_0804;
    const MMU_COMMAND: u32 = 0xfdfe_0808;
    const STREAM: u16 = 0x003e;
    const EXPOSURE: u16 = 0x0003;
    const FRAME: usize = 3840 * 1080;
    const PICTURE: usize = 320 * 240 * 3 / 2;
    const FRAME_US: u64 = 40_000;

    /// How this robot behaves. By default all is well, with PD_VI off.
    struct Soc {
        regs: BTreeMap<u32, u32>,
        writes: Vec<(u32, u32)>,
        us: u64,
        sensor: BTreeMap<u16, u8>,
        streams: Vec<u8>,
        /// Good transfers on the control bus from now on.
        answers: usize,
        rests: bool,
        /// Frames that still come.
        frames: usize,
        /// Of each frame.
        errors: u32,
        /// The levels of red, green and blue above black at full exposure.
        light: [u32; 3],
        faults: bool,
        interrupts: bool,
        /// The VICAP starts both slots again while a frame is copied.
        is_late: bool,
        stop_at_us: u64,
        slot: usize,
        longest_wait_us: u64,
    }

    #[derive(Clone)]
    struct Robot(Rc<RefCell<Soc>>);

    impl Soc {
        fn get(&self, address: u32) -> u32 { self.regs.get(&address).copied().unwrap_or(0) }
        fn is_sensor_on(&self) -> bool { self.get(0xfe77_0004) & 2 != 0 && self.get(0xfe76_0004) & 0x40 != 0 && self.get(SENSOR_GATE) & 0x100 == 0 }
        fn is_streaming(&self) -> bool { self.is_sensor_on() && self.sensor.get(&STREAM) == Some(&0x91) }
        fn exposure(&self) -> u32 { self.sensor.get(&EXPOSURE).map_or(0, |&high| u32::from(high) << 8 | u32::from(self.sensor[&(EXPOSURE + 1)])) }
        fn phy_state(&self) -> u32 {
            if self.get(0xfe87_0000) != 0x4d { 0 } else if self.is_streaming() { 0x100 } else if self.rests { 0x430 } else { 0 }
        }

        /// One frame ends, in the slot whose turn it is.
        fn end_frame(&mut self) {
            self.us += FRAME_US;
            self.frames -= 1;
            let [r, g, b] = self.light.map(|light| ((50 + light * self.exposure() / 1346).min(1023) as u16).to_le_bytes());
            let mut frame = Vec::with_capacity(FRAME);
            for _ in 0..540 { for pair in [[r, g], [g, b]] { for _ in 0..960 { frame.extend(pair.as_flattened()); } } }
            let buffer = ALLOCATED.with_borrow(|all| all[1 + self.slot]);
            WRITTEN.with_borrow_mut(|all| all.insert(buffer, frame));
            *self.regs.entry(INTSTAT).or_default() |= 0x101 << self.slot | self.errors;
            self.slot ^= 1;
            if self.faults { *self.regs.entry(MMU_STATUS).or_default() |= 2; }
        }
    }

    impl CameraMmio for Robot {
        fn read32(&mut self, address: u32) -> u32 {
            let soc = self.0.borrow();
            if matches!(address >> 16, 0xfdfb | 0xfdfe) { assert_eq!(soc.get(PD_STATE) & 0x40, 0, "{address:#x} without power"); }
            if address == PHY_STATE { soc.phy_state() } else { soc.get(address) }
        }
        fn write32(&mut self, address: u32, value: u32) {
            let mut soc = self.0.borrow_mut();
            soc.writes.push((address, value));
            let old = soc.get(address);
            let new = match address >> 16 {
                0xfdd2 | 0xfdd9 | 0xfdc6 | 0xfe76 | 0xfe77 => old & !(value >> 16) | value & value >> 16,
                _ if address == INTSTAT => old & !value,
                _ => value,
            };
            soc.regs.insert(address, new);
            match (address, value) {
                (0xfdd9_00a0, _) => { soc.regs.insert(PD_STATE, new); }
                (0xfdd9_0050, _) => soc.regs.extend([(0xfdd9_0060, new), (0xfdd9_0068, new)]),
                (MMU_COMMAND, 0..=3) => {
                    let status = soc.get(MMU_STATUS);
                    soc.regs.insert(MMU_STATUS, [status | 1, status & !1, status | 4, status & !4][value as usize]);
                }
                _ => {}
            }
            if !soc.is_sensor_on() { soc.sensor.clear(); }
        }
        fn delay_us(&mut self, us: u32) { self.0.borrow_mut().us += u64::from(us); }
        fn dma_barrier(&mut self) {}
    }

    impl CameraI2c for Robot {
        fn write(&mut self, address: u8, bytes: &[u8]) -> Result<(), I2cError> {
            let mut soc = self.0.borrow_mut();
            assert!(address == 0x37 && soc.is_sensor_on());
            if soc.answers == 0 { return Err(I2cError::Nack); }
            soc.answers -= 1;
            let register = u16::from_be_bytes([bytes[0], bytes[1]]);
            if register == STREAM { soc.streams.push(bytes[2]); }
            soc.sensor.insert(register, bytes[2]);
            Ok(())
        }
        fn write_read(&mut self, address: u8, out: &[u8], input: &mut [u8]) -> Result<(), I2cError> {
            let mut soc = self.0.borrow_mut();
            assert!(address == 0x37 && soc.is_sensor_on());
            if soc.answers == 0 { return Err(I2cError::Nack); }
            soc.answers -= 1;
            let register = u16::from_be_bytes([out[0], out[1]]);
            input[0] = match register { 0x03f0 => 0x20, 0x03f1 => 0x93, _ => soc.sensor.get(&register).copied().unwrap_or(0) };
            Ok(())
        }
    }

    impl Host for Robot {
        fn now_ns(&self) -> u64 {
            let mut soc = self.0.borrow_mut();
            if soc.is_late { *soc.regs.entry(INTSTAT).or_default() |= 0b11; }
            soc.us * 1000
        }
        /// A frame every 40 ms while the sensor sends and the VICAP takes it.
        fn wait(&self, timeout_ns: u64, is_over: &dyn Fn() -> bool, ready: &mut dyn FnMut() -> bool) -> bool {
            if is_over() { return false; }
            let interrupts = {
                let soc = &mut *self.0.borrow_mut();
                let before = soc.us;
                if soc.frames > 0 && soc.is_streaming() && soc.get(CTRL0) & 1 != 0 { soc.end_frame(); } else { soc.us += timeout_ns / 1000; }
                soc.longest_wait_us = soc.longest_wait_us.max(soc.us - before);
                soc.interrupts
            };
            ready() && interrupts
        }
        fn store_log(&self) {}
    }

    struct Rig { robot: Robot, camera: HeadCamera<Robot, Robot, Robot>, picture: Vec<u8> }

    impl Rig {
        /// As the loader leaves it: 1.8 V, a sensor clock without a meaning, and the domain off and idle.
        fn new(change: impl FnOnce(&mut Soc)) -> Self {
            (ALLOCATED.take(), WRITTEN.take());
            let regs = BTreeMap::from([(0xfdc2_0140, 0x54), (0xfdc2_0144, 0xab), (0xfdd2_0040, 0x2063), (0xfdd2_0044, 0x1441), (0xfdd2_018c, 0xc001),
                (0xfdd9_00a0, 0x40), (PD_STATE, 0x40), (0xfdd9_0050, 8), (0xfdd9_0060, 8), (0xfdd9_0068, 8)]);
            let mut soc = Soc { regs, writes: vec![], us: 0, sensor: BTreeMap::new(), streams: vec![], answers: usize::MAX, rests: true, frames: usize::MAX, errors: 0,
                light: [120, 150, 100], faults: false, interrupts: true, is_late: false, stop_at_us: u64::MAX, slot: 0, longest_wait_us: 0 };
            change(&mut soc);
            let robot = Robot(Rc::new(RefCell::new(soc)));
            Self { camera: HeadCamera::new(robot.clone(), robot.clone(), robot.clone()).unwrap(), robot, picture: vec![1; PICTURE] }
        }

        fn soc(&self) -> std::cell::RefMut<'_, Soc> { self.robot.0.borrow_mut() }

        fn start(&mut self) {
            let robot = self.robot.clone();
            self.camera.start(&|| { let soc = robot.0.borrow(); soc.us >= soc.stop_at_us });
        }

        fn next(&mut self) -> bool {
            let robot = self.robot.clone();
            self.camera.next_picture(&mut self.picture, &|| { let soc = robot.0.borrow(); soc.us >= soc.stop_at_us })
        }

        /// However it went: no stream, the sensor in reset and without its clock, and no capture.
        fn stop(&mut self) -> Counts {
            self.camera.stop();
            let soc = self.soc();
            assert!(!soc.is_streaming() && soc.get(CTRL0) & 1 == 0);
            if !soc.writes.is_empty() { assert_eq!((soc.get(0xfe77_0004) & 2, soc.get(0xfe76_0004) & 0x40, soc.get(SENSOR_GATE) & 0x100), (0, 0, 0x100)); }
            drop(soc);
            self.camera.counts()
        }

        /// Whether the picture is the test pattern, whose top is not black.
        fn is_pattern(&self) -> bool { self.picture[0] != 0 }
    }

    #[test]
    fn the_cameras_picture_lies_between_two_black_bars() {
        let mut rig = Rig::new(|_| ());
        rig.start();
        assert!(rig.camera.is_live());
        assert!(!rig.next(), "the first frame only sets the gains");
        assert!(rig.next());
        let (luma, chroma) = rig.picture.split_at(320 * 240);
        assert!(luma[..30 * 320].iter().chain(&luma[210 * 320..]).all(|&y| y == 0));
        // As bright as it is to be, and grey.
        assert!(luma[30 * 320..210 * 320].iter().all(|y| (113..=115).contains(y)), "{}", luma[30 * 320]);
        assert!(chroma[..15 * 320].iter().chain(&chroma[105 * 320..]).all(|&c| c == 128));
        assert!(chroma[15 * 320..105 * 320].iter().all(|c| (126..=130).contains(c)));
        assert_eq!(rig.camera.layout(), TestPattern::new().unwrap().layout());
        // The gates, the ID again at each start of the sensor, and nothing but one start of the stream.
        assert_eq!((rig.soc().streams.clone(), ALLOCATED.with_borrow(Vec::len)), (vec![0x91], 3));
        assert!(rig.soc().us < 500_000, "{} us", rig.soc().us);
        assert_eq!(rig.stop().pictures, 1);
    }

    #[test]
    fn the_next_viewer_gets_the_same_buffers_and_the_dma_is_confined_all_the_time() {
        let mut rig = Rig::new(|_| ());
        for viewer in 0..4 {
            rig.soc().writes.clear();
            rig.start();
            for _ in 0..3 { rig.next(); }
            let counts = rig.stop();
            assert_eq!((counts.pictures, counts.bad, counts.failures), (if viewer == 0 { 2 } else { 3 }, 0, 0));
            assert_eq!(ALLOCATED.with_borrow(Vec::len), 3, "two frames and a table");
            let soc = rig.soc();
            assert_eq!((soc.get(MMU_STATUS), soc.get(PD_STATE)), (1, 0), "paging stays on, in a domain with power");
            if viewer > 0 { assert!(soc.writes.iter().all(|&(address, value)| address != MMU_COMMAND && (address != 0xfdd2_043c || value >> 16 & 0x0f80 == 0))); }
        }
    }

    #[test]
    fn the_exposure_goes_down_in_bright_light_and_is_kept_for_the_next_viewer() {
        let mut rig = Rig::new(|soc| soc.light = [1_600, 2_000, 1_300]);
        rig.start();
        for _ in 0..40 { rig.next(); }
        let exposure = rig.soc().exposure();
        assert!((250..500).contains(&exposure) && (100..=130).contains(&rig.picture[120 * 320]), "{exposure} {}", rig.picture[120 * 320]);
        rig.stop();
        rig.start();
        assert_eq!(rig.soc().exposure(), exposure);
        // A bus that does not answer any more stops no picture.
        rig.soc().light = [120, 150, 100];
        rig.soc().answers = 0;
        for _ in 0..6 { assert!(rig.next() && !rig.is_pattern()); }
        rig.stop();
    }

    #[test]
    fn a_camera_that_does_not_start_leaves_the_pattern_and_everything_off() {
        type Change = fn(&mut Soc);
        let cases: [(&str, Change, u32); 4] = [
            ("pads at 3.3 V", |soc| { soc.regs.insert(0xfdc2_0144, 0xeb); }, 3),
            ("another GPLL", |soc| { soc.regs.insert(0xfdd2_0040, 0x2064); }, 3),
            ("no answer", |soc| soc.answers = 0, 3),
            ("no lanes at rest", |soc| soc.rests = false, 3),
        ];
        for (what, change, failures) in cases {
            let mut rig = Rig::new(change);
            rig.start();
            assert!(!rig.camera.is_live() && rig.next() && rig.is_pattern(), "{what}");
            assert_eq!(rig.stop().failures, failures, "{what}");
            let soc = rig.soc();
            assert_eq!((soc.get(PD_STATE), ALLOCATED.with_borrow(Vec::len)), (0x40, 0), "{what}");
            if what.starts_with("pads") || what.starts_with("another") { assert!(soc.writes.is_empty(), "{what}"); }
        }
        // The next viewer gets a camera that works again, and a domain that was on stays on.
        let mut rig = Rig::new(|soc| {
            soc.answers = 0;
            for address in [0xfdd9_00a0, PD_STATE, 0xfdd9_0050, 0xfdd9_0060, 0xfdd9_0068] { soc.regs.insert(address, 0); }
        });
        rig.start();
        rig.stop();
        assert!(rig.soc().get(PD_STATE) == 0 && rig.soc().writes.iter().all(|write| write.0 != 0xfdd9_00a0));
        rig.soc().answers = usize::MAX;
        rig.start();
        assert!(rig.camera.is_live() && !rig.next() && rig.next() && !rig.is_pattern());
        rig.stop();
    }

    #[test]
    fn a_camera_that_falls_silent_starts_again_or_gives_way_to_the_pattern() {
        let mut rig = Rig::new(|soc| soc.frames = 4);
        rig.start();
        assert!(!rig.next() && rig.next() && rig.next() && rig.next());
        // It says nothing once, and then goes on.
        rig.soc().longest_wait_us = 0;
        let robot = rig.robot.clone();
        let revived = move || { let mut soc = robot.0.borrow_mut(); if soc.streams.len() == 2 { soc.frames = 3; } false };
        assert!(!rig.camera.next_picture(&mut rig.picture, &revived) && rig.camera.is_live());
        assert!(rig.soc().longest_wait_us <= 50_000);
        assert!(rig.next() && !rig.is_pattern());
        // Then for good: after three failures in a row the viewer gets the pattern, within a second.
        rig.soc().frames = 0;
        let from = rig.soc().us;
        let pictures = (0..10).position(|_| rig.next() && rig.is_pattern()).unwrap();
        assert!(pictures <= 3 && !rig.camera.is_live() && rig.soc().us - from < 1_000_000, "{pictures}");
        let counts = rig.stop();
        assert_eq!((counts.pictures, counts.failures, ALLOCATED.with_borrow(Vec::len)), (4, 4, 3));
        rig.soc().frames = usize::MAX;
        rig.start();
        assert!(rig.next() && !rig.is_pattern(), "another viewer, another try");
        rig.stop();
    }

    #[test]
    fn bad_and_late_frames_are_not_shown() {
        for (what, change) in [("overflow", (|soc| soc.errors = 1 << 16) as fn(&mut Soc)), ("no interrupt", |soc| soc.interrupts = false)] {
            let mut rig = Rig::new(change);
            rig.start();
            let first = (0..20).position(|_| rig.next()).unwrap();
            assert!(first > 1 && rig.is_pattern(), "{what}");
            assert!(rig.stop().pictures == 0, "{what}");
        }
        // The VICAP comes back to the slot while it is copied.
        let mut rig = Rig::new(|_| ());
        rig.start();
        assert!(!rig.next() && rig.next());
        rig.picture.fill(1);
        rig.soc().is_late = true;
        assert!((0..3).all(|_| !rig.next()));
        assert!(rig.picture.iter().all(|&byte| byte == 1), "the encoder's buffer never sees it");
        assert!(rig.stop().late >= 3);
    }

    #[test]
    fn once_the_dma_may_have_left_its_buffers_there_is_no_camera_in_this_boot() {
        let mut rig = Rig::new(|_| ());
        rig.start();
        assert!(!rig.next() && rig.next());
        rig.soc().faults = true;
        assert!(rig.next() && rig.is_pattern());
        assert_eq!(rig.stop().failures, 1, "no second try");
        rig.soc().regs.insert(MMU_STATUS, 1);
        rig.soc().writes.clear();
        rig.start();
        assert!(!rig.camera.is_live() && rig.next() && rig.is_pattern() && rig.soc().writes.is_empty());
    }

    #[test]
    fn a_stop_ends_the_start_and_the_wait_and_is_no_failure() {
        for stop_at_us in [0, 30_000, 70_000] {
            let mut rig = Rig::new(|soc| soc.stop_at_us = stop_at_us);
            rig.start();
            assert!(!rig.camera.is_live() && rig.soc().us < stop_at_us + 100_000, "{} us", rig.soc().us);
            assert_eq!(rig.stop().failures, 0);
        }
        let mut rig = Rig::new(|_| ());
        rig.start();
        assert!(!rig.next() && rig.next());
        rig.soc().stop_at_us = 0;
        let from = rig.soc().us;
        assert!(!rig.next());
        assert_eq!(rig.soc().us, from, "no wait for a frame");
        assert_eq!(rig.stop().failures, 0);
        assert!(rig.soc().us - from <= 100_000);
    }

    /// The controller of I2C2, whose target takes everything.
    struct Controller { sent: Vec<u32> }
    impl MockDevice for Controller {
        fn write(&mut self, regs: &mut MockRegs, addr: u64, v: u32) -> bool {
            let Some(off) = addr.checked_sub(CAMERA_BUS).filter(|&off| off < 0x1000) else { return false };
            let ipd = CAMERA_BUS + i2c::IPD;
            let pending = regs.get(ipd);
            match off {
                i2c::IPD => { regs.set(ipd, pending & !v); return true; }
                i2c::CON if v & i2c::CON_START != 0 => regs.set(ipd, pending | i2c::IPD_START),
                i2c::CON if v & i2c::CON_STOP != 0 => regs.set(ipd, pending | i2c::IPD_STOP),
                i2c::MTXCNT => {
                    self.sent.extend([v, regs.get(CAMERA_BUS + i2c::TXDATA0)]);
                    regs.set(ipd, pending | i2c::IPD_MBTF);
                }
                i2c::MRXCNT => {
                    self.sent.push(regs.get(CAMERA_BUS + i2c::MRXRADDR));
                    regs.set(CAMERA_BUS + i2c::RXDATA0, 0x5a);
                    regs.set(ipd, pending | i2c::IPD_MBRF);
                }
                _ => {}
            }
            // The version is not the driver's to write.
            if off == i2c::CON { regs.set(addr, v & 0xffff | 4 << 16); return true; }
            false
        }
    }

    #[test]
    fn the_robots_bus_and_line_are_the_cameras() {
        let io = MockMmio::with_device(Controller { sent: vec![] });
        io.set(CAMERA_BUS + i2c::CON, 4 << 16);
        let mut value = [0];
        assert_eq!(Bus::new(&io).write_read(0x37, &[3, 0xf0], &mut value), Err(I2cError::Bus), "the pads are not at 1.8 V");
        assert!(io.writes().is_empty());
        (io.set(PMU_GRF + 0x140, 0x54), io.set(PMU_GRF + 0x144, 0xab));
        let mut bus = Bus::new(&io);
        bus.write_read(0x37, &[3, 0xf0], &mut value).unwrap();
        bus.write(0x37, &[0, 0x3e, 0x91]).unwrap();
        assert_eq!((value, io.dev.borrow().sent.as_slice()), ([0x5a], &[0x0300_f003, 4, 0x913e_006e][..]));

        assert_eq!(VICAP.intid(), VICAP_INTID);
        let interrupt: Vec<u8> = [0u32, 146, 4].iter().flat_map(|cell| cell.to_be_bytes()).collect();
        let tree = crate::tests::fdt(&[], &[("rkcif@fdfe0000", &[("interrupts", interrupt)])]);
        assert!(VICAP.is_named_in(&DtbView::parse(&tree).unwrap()) && !VICAP.is_named_in(&DtbView::parse(&empty_tree()).unwrap()));
    }
}

/// The saved networks, and the whole way from a chip without firmware to a robot that answers over Wi-Fi.
#[cfg(test)]
mod wifi_tests {
    use super::{motion_tests::{motion, robot, Motion}, ota_tests::{self, Rig}, wifi_net::{dhcp_reply, put_dhcp, FrameQueue, Service, Setup, TimedHost, Wifi, BURST, ENTRIES}, wifi_ota::{Live, ANSWER_BYTES}, wifi_pmk::*};
    use duck_ctl::wire::{Message, WireMode};
    use makepad_os_core::{crc32::crc32_ieee, net_proto::{build_arp, build_icmp, build_udp, parse_frame, Endpoint, Packet, ARP_OP_REPLY, ARP_OP_REQUEST, MAC_BROADCAST}, rk3566_ota::{OtaReject, OtaReply}};
    use makepad_os_net::{crypto::Aes128, dhcp::{DhcpClient, DhcpState, DHCP_MAGIC_COOKIE}, wifi_ccmp::{derive_ptk_sha1, hmac_sha1}};
    use microduck_runtime::{Bridge, IoCore, NoAudio, NoH264};
    use std::{cell::RefCell, collections::VecDeque, rc::Rc};
    use wireless::sdio::{cmd::R4, sim::{beacon_at, connected, ethernet, event, image, Heard, SimAp, SimSdioCard, WqChip, WqFault},
        wq9201s::{boot::WqScratch, firmware::FirmwareSet, gate3::{Band, ScanEntry}, gate4::RSN_WPA2_PSK_CCMP, Cmd11Outcome, Gate0Expectation, PowerStart, Wq9201s}, HostError, SdioHost};

    const STA: [u8; 6] = [2, 0, 0, 0, 0, 1];
    const AP: [u8; 6] = [2, 0, 0, 0, 0, 2];
    const NAME: &[u8] = b"example";
    const PMK: [u8; 32] = [0x33; 32];

    // ---- The list ----

    fn profile(priority: u8, flags: u8, name: &[u8], key: u8) -> WifiProfile { WifiProfile::new(priority, flags, name, [key; 32]).unwrap() }

    fn list(profiles: &[WifiProfile]) -> WifiProfileList {
        let mut list = WifiProfileList::new();
        for profile in profiles { list.upsert(*profile).unwrap(); }
        list
    }

    /// A file written out by hand: two networks, the second a hidden hotspot.
    fn file() -> Vec<u8> {
        let mut file = vec![0; FILE_BYTES];
        file[..8].copy_from_slice(b"MKPW\x02\0\x02\0");
        file[16..27].copy_from_slice(b"\x64\0\x07\0example");
        file[52..84].fill(0x33);
        file[88..98].copy_from_slice(b"\x32\x03\x06\0second");
        file[124..156].fill(0x44);
        signed(file)
    }

    fn signed(mut file: Vec<u8>) -> Vec<u8> {
        let count = usize::from(file[6]).min(MAX_NETWORKS);
        let sum = crc32_ieee(&[&file[..12], &file[16..16 + 72 * count]].concat());
        file[12..16].copy_from_slice(&sum.to_le_bytes());
        file
    }

    fn read(file: &[u8]) -> Result<WifiProfileList, ListFault> {
        // What was in it before is gone, whatever comes of the file.
        let mut list = list(&[profile(9, 0, b"old", 9)]);
        let result = list.read(file);
        assert!(result.is_ok() || list.is_empty());
        result.map(|()| list)
    }

    #[test]
    fn a_list_of_networks_is_read_and_written_as_its_file_has_it() {
        let saved = read(&file()).unwrap();
        assert!(saved == list(&[profile(100, 0, NAME, 0x33), profile(50, FLAG_TETHER | FLAG_HIDDEN, b"second", 0x44)]));
        assert_eq!((saved.len(), saved.profiles()[0].ssid(), saved.profiles()[1].pmk(), saved.profiles()[1].is_hidden()), (2, NAME, &[0x44; 32], true));
        let mut written = [0xff; FILE_BYTES];
        saved.serialize(&mut written).unwrap();
        assert_eq!(written[..], file());
        assert!(read(&file()[..160]).is_ok(), "the zeros behind the entries may be missing");

        let mut full = WifiProfileList::new();
        for n in 0..MAX_NETWORKS { full.upsert(profile(n as u8, 0, &[b'a'; 32][..=n % 32], n as u8)).unwrap(); }
        assert_eq!(full.len(), 32, "a name is there once");
        for n in 32..MAX_NETWORKS { full.upsert(profile(0, 0, format!("net{n}").as_bytes(), 1)).unwrap(); }
        assert_eq!((full.len(), full.upsert(profile(0, 0, b"one more", 1))), (MAX_NETWORKS, Err(ListFault::Count(MAX_NETWORKS + 1))));
        full.serialize(&mut written).unwrap();
        assert!(read(&written).unwrap() == full);
    }

    #[test]
    fn networks_are_replaced_by_name_and_forgotten() {
        let (one, two, three) = (profile(1, 0, b"one", 1), profile(2, 0, b"two", 2), profile(3, 0, b"three", 3));
        let mut saved = list(&[one, two, three]);
        let newer = profile(7, FLAG_TETHER, b"two", 9);
        saved.upsert(newer).unwrap();
        assert!(saved == list(&[one, newer, three]));
        assert!(saved.remove(b"one") && !saved.remove(b"one") && !saved.remove(b"thre"));
        assert!(saved.profiles() == [newer, three]);
        assert!(saved.remove(b"two") && saved.remove(b"three") && saved.is_empty());
        let mut file = [7; FILE_BYTES];
        assert_eq!((saved.serialize(&mut file), file), (Err(ListFault::Count(0)), [7; FILE_BYTES]));
        assert_eq!(WifiProfile::new(0, 0, b"", PMK).unwrap_err(), ListFault::NameLength(0));
        assert_eq!(WifiProfile::new(0, 0, &[b'a'; 33], PMK).unwrap_err(), ListFault::NameLength(33));
        assert_eq!(WifiProfile::new(0, 4, NAME, PMK).unwrap_err(), ListFault::Reserved(None));
    }

    #[test]
    fn a_bad_list_is_refused_with_its_reason() {
        let with = |at: usize, byte: u8| { let mut file = file(); file[at] = byte; file };
        // Each byte of the header and the entries counts.
        for at in 0..160 {
            let mut file = file();
            file[at] ^= 0x10;
            assert!(read(&file).is_err(), "{at}");
        }
        for at in [5, 12, 16, 20, 60, 159] { assert_eq!(read(&with(at, 0xee)).unwrap_err(), ListFault::Checksum, "{at}"); }
        for (at, byte, fault) in [
            (0, b'm', ListFault::Magic), (4, 1, ListFault::Version(1)), (4, 3, ListFault::Version(3)),
            (6, 0, ListFault::Count(0)), (6, 57, ListFault::Count(57)),
            (5, 1, ListFault::Reserved(None)), (7, 1, ListFault::Reserved(None)), (11, 1, ListFault::Reserved(None)),
            (17, 4, ListFault::Reserved(Some(0))), (91, 1, ListFault::Reserved(Some(1))), (159, 1, ListFault::Reserved(Some(1))),
            (18, 0, ListFault::NameLength(0)), (18, 33, ListFault::NameLength(33)),
            (18, 6, ListFault::Padding(0)), (123, 1, ListFault::Padding(1)),
        ] { assert_eq!(read(&signed(with(at, byte))).unwrap_err(), fault, "{at}"); }
        for len in [0, 15, 16, 159] { assert_eq!(read(&file()[..len]).unwrap_err(), ListFault::Short(len)); }
    }

    #[test]
    fn nothing_shows_a_name_or_a_key() {
        let shown = format!("{:?} {:?}", read(&file()).unwrap(), profile(1, 0, NAME, 0x33));
        assert!(shown.contains("priority: 100") && shown.contains(r#"ssid: "<redacted>", pmk: "<redacted>""#), "{shown}");
        for secret in ["example", "second", "101", "0x33", "51", "68"] { assert!(!shown.contains(secret), "{secret}: {shown}"); }
    }

    fn heard(name: &[u8], n: u8, freq: u16, rssi: i8) -> ScanEntry {
        let mut ap = ScanEntry::named(name);
        (ap.freq, ap.rssi, ap.bssid, ap.has_rsn) = (freq, rssi, [2, 0, 0, 0, 0, n], true);
        ap.band = if freq > 5000 { Band::Ghz5 } else { Band::Ghz2 };
        ap
    }

    #[test]
    fn the_highest_priority_goes_first_and_then_the_strongest() {
        let saved = list(&[profile(10, 0, b"home", 1), profile(200, FLAG_TETHER, b"phone", 2), profile(10, 0, b"office", 3)]);
        let mut scan = [heard(b"home", 1, 5180, -60), heard(b"other", 2, 5180, -20), heard(b"phone", 3, 2412, -85), heard(b"office", 4, 5200, -50), heard(b"home", 5, 2437, -40),
            heard(b"phone", 6, 2412, -10), heard(b"", 7, 2412, -10), heard(b"hom", 8, 2412, -10)];
        scan[5].has_rsn = false;
        let order = |found: &Candidates| found.as_slice().iter().map(|c| (c.profile, c.ap.bssid[5], c.ap.rssi)).collect::<Vec<_>>();
        let mut found = select_candidates(&scan, &saved);
        assert_eq!(order(&found), [(1, 3, -85), (0, 5, -40), (2, 4, -50), (0, 1, -60)]);
        // Heard again: only what is stronger counts.
        found.add(&[heard(b"home", 1, 5180, -30), heard(b"home", 5, 2437, -70)], &saved);
        assert_eq!(order(&found), [(1, 3, -85), (0, 1, -30), (0, 5, -40), (2, 4, -50)]);
        // Of too many the worst are left out.
        for n in 0..40 { found.add(&[heard(b"office", 100 + n, 5200, -90 + n as i8)], &saved); }
        assert_eq!(found.as_slice().len(), Candidates::MOST);
        assert_eq!(order(&found)[..3], [(1, 3, -85), (0, 1, -30), (0, 5, -40)]);
        assert!(found.as_slice()[1..].is_sorted_by_key(|c| -i32::from(c.ap.rssi)));

        // Channel 6 also hears channel 5, which its beacon names.
        let on = |ds_channel, freq| {
            let mut ap = heard(b"home", 1, freq, -40);
            ap.ds_channel = ds_channel;
            Candidate { ap, ..Candidate::default() }.freq()
        };
        assert_eq!([on(5, 2437), on(14, 2472), on(0, 2437), on(0, 5180)], [2432, 2484, 2437, 5180]);
    }

    // ---- DHCP ----

    const SERVER: [u8; 4] = [192, 0, 2, 1];
    const LEASED: [u8; 4] = [192, 0, 2, 2];

    /// A server's offer (2) or its word that the address is given (5).
    fn dhcp_message(kind: u8, xid: &[u8]) -> Vec<u8> { dhcp_lease(kind, xid, 3600) }

    fn dhcp_lease(kind: u8, xid: &[u8], secs: u32) -> Vec<u8> {
        let mut reply = vec![0; 240];
        reply[..4].copy_from_slice(&[2, 1, 6, 0]);
        reply[4..8].copy_from_slice(xid);
        reply[16..20].copy_from_slice(&LEASED);
        reply[28..34].copy_from_slice(&STA);
        reply[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
        let [a, b, c, d] = secs.to_be_bytes();
        reply.extend([53, 1, kind, 54, 4, 192, 0, 2, 1, 51, 4, a, b, c, d, 1, 4, 255, 255, 255, 0, 3, 4, 192, 0, 2, 1, 255]);
        reply
    }

    fn udp(from: Endpoint, to: Endpoint, payload: &[u8]) -> Vec<u8> {
        let mut frame = [0; 1514];
        let len = build_udp(&mut frame, &from, &to, 1, payload).unwrap();
        frame[..len].to_vec()
    }

    #[test]
    fn dhcp_goes_out_to_everyone_and_comes_in_only_from_a_server() {
        let (mut client, mut out) = (DhcpClient::new(STA, 0x0102_0304), [0; 1514]);
        let (_, discover) = client.poll(0).unwrap();
        let len = put_dhcp(&mut out, STA, 1, &discover).unwrap();
        assert_eq!(len, 14 + 20 + 8 + 300);
        assert_eq!((&out[..14], &out[26..38]), (&[255, 255, 255, 255, 255, 255, 2, 0, 0, 0, 0, 1, 8, 0][..], &[0, 0, 0, 0, 255, 255, 255, 255, 0, 68, 0, 67][..]));
        let Ok(Packet::Udp { payload, .. }) = parse_frame(&out[..len]) else { panic!("checksums") };
        assert_eq!(payload, discover);
        assert_eq!(put_dhcp(&mut out[..300], STA, 1, &discover), None);

        let (server, offer) = (Endpoint::new(AP, SERVER, 67), dhcp_message(2, &[1, 2, 3, 4]));
        let good = udp(server, Endpoint::new(STA, LEASED, 68), &offer);
        assert_eq!(dhcp_reply(&good, STA), Some(&offer[..]));
        assert_eq!(dhcp_reply(&udp(server, Endpoint::new(MAC_BROADCAST, [255; 4], 68), &offer), STA), Some(&offer[..]));
        let mut broken = good.clone();
        broken[60] ^= 1;
        for bad in [broken, good[..100].to_vec(), vec![], udp(server, Endpoint::new(STA, LEASED, 69), &offer), udp(Endpoint::new(AP, SERVER, 68), Endpoint::new(STA, LEASED, 68), &offer),
            udp(server, Endpoint::new(AP, LEASED, 68), &offer)] { assert_eq!(dhcp_reply(&bad, STA), None); }

        assert_eq!((client.on_packet(dhcp_reply(&good, STA).unwrap(), 5), client.state()), (None, DhcpState::Requesting));
        let (_, request) = client.poll(5).unwrap();
        assert!(request.windows(6).any(|w| w == [50, 4, 192, 0, 2, 2]));
        let lease = client.on_packet(&dhcp_message(5, &[1, 2, 3, 4]), 6).unwrap();
        assert_eq!((lease.ip, lease.subnet_mask, lease.router, lease.lease_secs), (LEASED, [255, 255, 255, 0], SERVER, 3600));
    }

    // ---- The way in ----

    impl TimedHost for SimSdioCard {
        fn now_ns(&self) -> u64 { u64::from(self.now_ms) * 1_000_000 + u64::from(self.now_us) * 1000 }
        fn sleep(&mut self, ns: u64) -> Result<(), HostError> { self.delay_us(ns.div_ceil(1000) as u32) }
        fn set_deadline_us(&mut self, _: u64) {}
    }

    const ANONCE: [u8; 32] = [0x22; 32];
    const GTK: [u8; 16] = [0xa5; 16];
    const M1: u16 = 0x008a;
    const M2: u16 = 0x010a;
    const M3: u16 = 0x13ca;
    const M4: u16 = 0x030a;

    /// The access point's network: its side of the handshake, a DHCP server and a neighbour with questions.
    #[derive(Default)]
    struct Network {
        /// Message 4 gets lost, so message 3 comes twice.
        loses_m4: bool,
        /// It has another key than the robot, so message 2 is wrong and gets no answer.
        has_other_key: bool,
        /// No server answers.
        has_no_dhcp: bool,
        /// It has an eye on a robot that stays: its gateway answers this often on each link, and then nobody does.
        answers: Option<u32>,
        answered: u32,
        announced: u32,
        renewed: u32,
        control: Vec<Vec<u8>>,
        kck: [u8; 16],
        kek: [u8; 16],
        /// The numbers of the messages 4 that arrived.
        m4: Vec<u8>,
        arp: u32,
        echoes: Vec<Vec<u8>>,
        duck: Vec<Vec<u8>>,
        /// IDs of the messages to the firmware.
        asked: Vec<u16>,
        /// Instead of its questions: bursts of requests to the control port. An answer brings the next one.
        bursts: VecDeque<Vec<Vec<u8>>>,
        pilot: Option<Pilot>,
    }

    /// Drives the duck. It is asked for a datagram once the robot has an address, with `None`, and for the answer to
    /// each of the duck's. Without an answer the whole network falls silent until the next link.
    type Pilot = Box<dyn FnMut(Option<Message>) -> Option<Vec<u8>>>;

    fn eapol(info: u16, replay: u8, data: &[u8], kck: Option<&[u8; 16]>) -> Vec<u8> {
        let mut packet = vec![0; 99];
        packet[..2].copy_from_slice(&[2, 3]);
        packet[2..4].copy_from_slice(&(95 + data.len() as u16).to_be_bytes());
        packet[4] = 2;
        packet[5..7].copy_from_slice(&info.to_be_bytes());
        (packet[8], packet[16]) = (16, replay);
        packet[17..49].copy_from_slice(&ANONCE);
        packet[97..99].copy_from_slice(&(data.len() as u16).to_be_bytes());
        packet.extend(data);
        if let Some(kck) = kck {
            let mic = hmac_sha1(kck, &[&packet]);
            packet[81..97].copy_from_slice(&mic[..16]);
        }
        [&STA[..], &AP, &[0x88, 0x8e], &packet].concat()
    }

    /// The key wrap of RFC 3394 over the security element and the group key with index 1.
    fn key_data(kek: &[u8; 16]) -> Vec<u8> {
        let mut data = [&RSN_WPA2_PSK_CCMP[..], &[0xdd, 22, 0, 0x0f, 0xac, 1, 1, 0], &GTK, &[0xdd, 0]].concat();
        let (aes, words, mut check) = (Aes128::new(kek), data.len() / 8, [0xa6; 8]);
        for n in 0..6 * words {
            let word = &mut data[n % words * 8..][..8];
            let out = aes.encrypt_block(&[&check[..], word].concat().try_into().unwrap());
            check = (u64::from_be_bytes(out[..8].try_into().unwrap()) ^ (n as u64 + 1)).to_be_bytes();
            word.copy_from_slice(&out[8..]);
        }
        [&check[..], &data].concat()
    }

    impl Network {
        fn hear(&mut self, heard: Heard<'_>) -> Vec<Vec<u8>> {
            match heard {
                Heard::Message(id) => {
                    self.asked.push(id);
                    // The robot has its address: the neighbour's turn.
                    if id == 0x006d { self.questions() } else { vec![] }
                }
                Heard::Ethernet(frame) if frame[12..14] == [0x88, 0x8e] => self.handshake(frame),
                Heard::Ethernet(frame) => self.traffic(frame),
            }
        }

        fn handshake(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
            let (head, packet) = frame.split_at(14);
            assert_eq!((&head[..6], &head[6..12]), (&AP[..], &STA[..]));
            let (info, replay) = (u16::from_be_bytes([packet[5], packet[6]]), packet[16]);
            if self.has_other_key { return vec![event(16, &[1])]; }
            if info == M2 {
                self.answered = 0;
                assert_eq!((replay, &packet[99..]), (1, &RSN_WPA2_PSK_CCMP[..]));
                (self.kck, self.kek, _) = derive_ptk_sha1(&PMK, AP, STA, &ANONCE, packet[17..49].try_into().unwrap());
            }
            let mut clear = packet.to_vec();
            clear[81..97].fill(0);
            assert_eq!(packet[81..97], hmac_sha1(&self.kck, &[&clear])[..16], "its signature");
            let m3 = |replay| ethernet(&eapol(M3, replay, &key_data(&self.kek), Some(&self.kck)));
            if info == M2 { return vec![event(16, &[1]), m3(2)]; }
            assert_eq!((info, packet.len()), (M4, 99));
            self.m4.push(replay);
            if self.loses_m4 && self.m4.len() == 1 { vec![event(16, &[0]), m3(3)] } else { vec![event(16, &[1])] }
        }

        /// The next burst of requests, all of it at once.
        fn requests(&mut self) -> Vec<Vec<u8>> {
            let (from, to) = (Endpoint::new(AP, SERVER, 40_000), Endpoint::new(STA, LEASED, 7789));
            self.bursts.pop_front().map(|burst| burst.iter().flat_map(|request| ethernet(&udp(from, to, request))).collect()).into_iter().collect()
        }

        fn questions(&mut self) -> Vec<Vec<u8>> {
            if !self.bursts.is_empty() { return self.requests(); }
            let (from, to) = (Endpoint::new(AP, SERVER, 40_000), Endpoint::new(STA, LEASED, 7788));
            let (mut arp, mut ping, mut drive) = ([0; 60], [0; 1514], [0; 64]);
            let arp_len = build_arp(&mut arp, ARP_OP_REQUEST, &from, &to).unwrap();
            let ping_len = build_icmp(&mut ping, 8, &from, &to, 1, b"\0\x07\0\x01abcdefgh").unwrap();
            let len = Message::Drive([0.1, 0.0, 0.0]).encode_into(&mut drive).unwrap();
            if let Some(pilot) = &mut self.pilot { return pilot(None).map(|word| ethernet(&udp(from, to, &word))).into_iter().collect(); }
            let mut broken = udp(from, Endpoint { port: 7789, ..to }, b"how are you");
            let control = ethernet(&broken);
            // For another station, and with a broken checksum.
            broken[45] ^= 1;
            let (stray, broken) = (ethernet(&udp(from, Endpoint { port: 7789, ip: SERVER, ..to }, b"stray")), ethernet(&broken));
            if self.answers.is_some() { return vec![[control, stray, broken].concat()]; }
            vec![ethernet(&arp[..arp_len]), [ethernet(&ping[..ping_len]), ethernet(&udp(from, to, &drive[..len]))].concat()]
        }

        fn traffic(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
            assert!(self.asked.contains(&0x1404), "the port is still closed");
            match parse_frame(frame).unwrap() {
                _ if self.answers.is_some_and(|most| self.answered >= most) => vec![],
                Packet::Udp { src, dst, payload } if dst.port == 67 && src.ip == LEASED => {
                    assert_eq!((src.mac, dst.mac, dst.ip, &payload[12..16]), (STA, AP, SERVER, &LEASED[..]), "a renewal, straight to the server");
                    self.renewed += 1;
                    vec![ethernet(&udp(Endpoint::new(AP, SERVER, 67), Endpoint::new(STA, LEASED, 68), &dhcp_lease(5, &payload[4..8], 120)))]
                }
                Packet::Udp { src, dst, payload } if dst.port == 67 => {
                    assert_eq!((src.mac, src.ip, dst.mac, payload.len()), (STA, [0; 4], MAC_BROADCAST, 300));
                    if self.has_no_dhcp { return vec![]; }
                    let kind = if payload[242] == 1 { 2 } else { 5 };
                    vec![ethernet(&udp(Endpoint::new(AP, SERVER, 67), Endpoint::new(STA, LEASED, 68), &dhcp_lease(kind, &payload[4..8], if self.answers.is_some() { 120 } else { 3600 })))]
                }
                Packet::Arp { op: ARP_OP_REPLY, sender_mac: STA, sender_ip: LEASED, target_ip: LEASED } => {
                    assert_eq!(frame[..6], MAC_BROADCAST, "everyone hears whose the address is");
                    self.announced += 1;
                    vec![]
                }
                Packet::Arp { op: ARP_OP_REQUEST, sender_mac, sender_ip, target_ip } if self.answers.is_some() => {
                    assert_eq!((sender_mac, sender_ip, target_ip), (STA, LEASED, SERVER));
                    self.answered += 1;
                    let mut reply = [0; 60];
                    let len = build_arp(&mut reply, ARP_OP_REPLY, &Endpoint::new(AP, SERVER, 0), &Endpoint::new(STA, LEASED, 0)).unwrap();
                    vec![ethernet(&reply[..len])]
                }
                Packet::Arp { op, sender_mac, sender_ip, .. } => {
                    assert_eq!((op, sender_mac, sender_ip), (ARP_OP_REPLY, STA, LEASED));
                    self.arp += 1;
                    vec![]
                }
                Packet::Icmp { src, kind, body, .. } => {
                    assert_eq!((src.ip, kind), (LEASED, 0));
                    self.echoes.push(body.to_vec());
                    vec![]
                }
                Packet::Udp { src, dst, payload } if src.port == 7789 => {
                    assert_eq!((src.mac, src.ip, dst.mac, dst.ip, dst.port), (STA, LEASED, AP, SERVER, 40_000));
                    self.control.push(payload.to_vec());
                    self.requests()
                }
                Packet::Udp { src, dst, payload } => {
                    assert_eq!((src.ip, src.port, dst.mac, dst.ip, dst.port), (LEASED, 7788, AP, SERVER, 40_000));
                    self.duck.push(payload.to_vec());
                    let Some(pilot) = &mut self.pilot else { return vec![] };
                    let word = pilot(Some(Message::decode(payload).unwrap().unwrap().0));
                    if word.is_none() { self.answered = u32::MAX; }
                    word.map(|word| ethernet(&udp(dst, src, &word))).into_iter().collect()
                }
                _ => panic!("a frame of another kind"),
            }
        }
    }

    fn air(name: &[u8], n: u8, freq: u16, rssi: i8) -> SimAp {
        let elements = [&[0, name.len() as u8][..], name, &RSN_WPA2_PSK_CCMP].concat();
        SimAp { freq, hidden: None, result: beacon_at(n, rssi, freq, &elements) }
    }

    /// What a run left behind: its log, the network, the channels of each scan and the clock at the end.
    struct Ran {
        lines: Vec<String>,
        network: Rc<RefCell<Network>>,
        scans: Vec<Vec<u16>>,
        ms: u32,
    }

    impl Ran {
        fn line(&self, start: &str) -> &str { self.lines.iter().find(|line| line.starts_with(start)).unwrap_or_else(|| panic!("{start}: {:#?}", self.lines)) }
    }

    /// Boots the firmware, starts the station and runs `wifi_net` for `secs`. Every connection ends with the
    /// next of `joins`. Ahead of the return the interface and the chip are shut down, as the kernel does.
    fn run(saved: &WifiProfileList, aps: Vec<SimAp>, joins: &[u16], network: Network, secs: u64) -> Ran { run_with(saved, aps, joins, network, secs, None) }

    fn run_with(saved: &WifiProfileList, aps: Vec<SimAp>, joins: &[u16], network: Network, secs: u64, service: Option<&mut dyn Service>) -> Ran {
        run_for(saved, aps, joins, network, secs, service, &mut IoCore::new(Bridge::new().split().0))
    }

    fn run_for(saved: &WifiProfileList, aps: Vec<SimAp>, joins: &[u16], network: Network, secs: u64, service: Option<&mut dyn Service>, io: &mut IoCore) -> Ran {
        let stays = service.is_some();
        let service = match service { Some(service) => Some(&mut *service as &mut dyn Service), None => None };
        let (dtop, bt, wifi_image) = (image(0x1101, 4096 + 0x34), image(0x1103, 260), image(0x1102, 332));
        let images = FirmwareSet { dtop: &dtop, oem: &[7; 256], bt: &bt, phy: &[9; 12_288], wifi: &wifi_image };
        let network = Rc::new(RefCell::new(network));
        let mut chip = WqChip::new(WqFault::None, crc32_ieee(&dtop[64..]));
        chip.aps = aps;
        // The first message of the handshake comes with the end of the association.
        chip.joins = joins.iter().map(|&status| vec![if status == 0 { [connected(0), ethernet(&eapol(M1, 1, &[], None))].concat() } else { connected(status) }]).collect();
        chip.peer = Some(Box::new({ let network = network.clone(); move |heard| network.borrow_mut().hear(heard) }));
        let sim = SimSdioCard { chip: Some(chip), ..SimSdioCard::stock() };
        let cmd11 = if sim.accepts_1v8_switch { Cmd11Outcome::Succeeded } else { Cmd11Outcome::NotIssued };
        let gate0 = Gate0Expectation::from_capture(R4::from_raw(sim.ready_r4()), cmd11).unwrap();
        let mut wifi = Wq9201s::new(sim);
        let identity = wifi.enumerate(PowerStart::Cycle { off_ms: 50 }, gate0).unwrap().verify_identity().unwrap();
        let mut operational = wifi.bind(&identity).unwrap();
        let scratch: &mut WqScratch<[u8]> = &mut *Box::new(WqScratch::<[u8; BURST]>::sized());
        let mac = operational.boot_wifi(&images, scratch).unwrap().chip_info.wlan_mac;
        let vif_idx = operational.start_sta(mac, scratch).unwrap().vif_idx;

        let (mut lines, mut frames, mut feeds) = (vec![], vec![0; BURST], 0);
        let end_us = operational.host_mut().now_ns() / 1000 + secs * 1_000_000;
        let setup = Setup { mac, vif_idx, end_us, ticks: || 7, scratch, frames: FrameQueue::new(&mut frames), feed: &mut || feeds += 1, log: &mut |line| lines.push(line.to_string()), service };
        let left = Wifi::new(&mut operational, setup).run(&mut [ScanEntry::default(); ENTRIES], saved, io, &mut NoAudio, &mut NoH264).unwrap();
        let scratch = &mut WqScratch::new();
        operational.remove_if(left, scratch).unwrap();
        operational.shut_down(scratch).unwrap();
        assert!(feeds >= 3, "{feeds}");
        for line in &lines {
            for private in ["example", "second", "02:00", "[2, 0, 0", "[51, 51", "3333"] { assert!(!line.contains(private), "{private}: {line}"); }
        }
        let host = wifi.into_host();
        let ms = host.now_ms;
        assert!(stays || u64::from(ms) * 1000 <= end_us + 1_500_000, "{ms} ms, but {end_us} us at the end");
        Ran { lines, network, scans: host.chip.unwrap().scans, ms }
    }

    #[test]
    fn a_robot_joins_gets_an_address_and_answers() {
        let saved = read(&file()).unwrap();
        // The hotspot's priority is lower, so its better signal does not count.
        let ran = run(&saved, vec![air(NAME, 2, 5200, -60), air(b"second", 3, 2437, -30), air(b"other", 4, 5180, -20)], &[0], Network::default(), 15);
        let scan = ran.line("scan: ");
        assert!(scan.starts_with("scan: ok pass=1 aps=3 dropped=0 malformed=0 networks_loaded=2 matched=2 ms="), "{scan}");
        assert_eq!(ran.scans, [vec![5180, 5200, 5220, 5240], vec![2412, 2417, 2422, 2427, 2432, 2437], vec![2442, 2447, 2452, 2457, 2462]]);
        assert_eq!(ran.line("gate4: try=1 m"), "gate4: try=1 matched_idx=0 priority=100 band=5 freq=5200 rssi=-60 joining");
        let joined = ran.line("gate4: try=1 a");
        assert!(joined.starts_with("gate4: try=1 assoc=ok aid=23 eapol=ok m2_ms=") && joined.contains(" tx_status=Some(1) keys=ok port=open ms="), "{joined}");
        let lease = ran.line("dhcp: ");
        assert!(lease.starts_with("dhcp: ok ip=192.0.2.2 mask=255.255.255.0 gw=192.0.2.1 lease_s=3600 ms="), "{lease}");
        let live = ran.line("live: window_ms=");
        assert!(live.contains(" rx=3 tx=6 arp=1 icmp=1 udp=1/1 credits_min=Some(") && live.contains(" tx_failed=0 lost=0 malformed=0 ") && live.ends_with(" faults=0"), "{live}");

        let network = ran.network.borrow();
        assert_eq!((&network.m4[..], network.announced, network.arp, &network.echoes[..]), (&[2][..], 3, 1, &[b"\0\x07\0\x01abcdefgh".to_vec()][..]));
        let [refused] = &network.duck[..] else { panic!("{:?}", network.duck) };
        assert!(matches!(Message::decode(refused), Ok(Some((Message::Refused(kind), _))) if kind == Message::Drive([0.0; 3]).kind()), "no motion core listens");
        // Both keys, then the port; the address; the end.
        let from = network.asked.iter().position(|&id| id == 0x1800).unwrap();
        assert_eq!(network.asked[from..], [0x1800, 0x0024, 0x0024, 0x1404, 0x006d, 0x0008]);
        assert!(ran.ms > 15_000, "it answers until its time is up");
    }

    /// What a boot that stays does, as far as the network sees it.
    #[derive(Default)]
    struct Steward {
        /// When it was asked whether it is content, and when it first was.
        asked: Vec<u64>,
        now_ns: u64,
        end_ns: u64,
        lives: Vec<Live>,
    }
    impl Service for Steward {
        fn online(&mut self, live: &Live) -> bool {
            assert_eq!(live.ip, LEASED);
            self.asked.push(self.now_ns / 1_000_000);
            self.asked.len() > 1
        }
        fn datagram(&mut self, live: &Live, payload: &[u8], out: &mut [u8; ANSWER_BYTES]) -> Option<usize> {
            self.lives.push(*live);
            assert_eq!(payload, b"how are you");
            out[..4].copy_from_slice(b"fine");
            Some(4)
        }
        fn is_over(&mut self, now_ns: u64) -> bool {
            self.now_ns = now_ns;
            now_ns >= self.end_ns
        }
        fn end_ns(&self) -> Option<u64> { Some(self.end_ns) }
    }

    /// A robot that takes a new image, and when it got each request.
    struct Updater { rig: Rig, now_ns: u64, got_ns: Vec<u64> }
    impl Service for Updater {
        fn online(&mut self, _: &Live) -> bool { true }
        fn datagram(&mut self, live: &Live, payload: &[u8], out: &mut [u8; ANSWER_BYTES]) -> Option<usize> {
            self.got_ns.push(self.now_ns);
            self.rig.ota.on_datagram(live, payload, &mut self.rig.duck, out)
        }
        fn is_over(&mut self, now_ns: u64) -> bool {
            (self.now_ns, self.rig.duck.now_ns) = (now_ns, now_ns);
            self.rig.exit().is_some()
        }
        fn end_ns(&self) -> Option<u64> { self.rig.ota.exit_ns() }
    }

    #[test]
    fn a_burst_of_chunks_is_taken_without_a_pause_and_answered_once() {
        let image = ota_tests::kernel(47 * 1024 + 5);
        let chunks = ota_tests::chunks(7, &image);
        let other = ota_tests::chunks(8, &image);
        let hello = b"MCTL\x01\x01".to_vec();
        let bursts = VecDeque::from([
            vec![ota_tests::begin_request(7, &image)],
            // More than the link takes at once.
            chunks[..40].to_vec(),
            // Another request, or a chunk of another transfer, gets its own answer, and so does what comes before it.
            vec![chunks[40].clone(), hello.clone(), chunks[41].clone(), other[0].clone()],
            // The last chunk is answered whatever follows, and one that comes again tells no less.
            [&chunks[42..], &[chunks[3].clone(), ota_tests::commit_request(7)]].concat(),
        ]);
        let mut updater = Updater { rig: Rig::new(), now_ns: 0, got_ns: vec![] };
        let ran = run_with(&list(&[profile(5, 0, NAME, 0x33)]), vec![air(NAME, 2, 5200, -60)], &[0], Network { bursts, answers: Some(100), ..Network::default() }, 30, Some(&mut updater));
        let network = ran.network.borrow();
        let ack = |received_chunks| Some(OtaReply::Ack { session_id: 7, received_chunks, total_chunks: 48, next_missing: received_chunks });
        let answers: Vec<_> = network.control.iter().map(|answer| OtaReply::parse(answer)).collect();
        assert_eq!(answers, [ack(0), ack(40), ack(41), None, ack(42), Some(OtaReply::Reject { session_id: 8, code: OtaReject::NoSession }), ack(48), ack(48), Some(OtaReply::Ready { session_id: 7 })]);
        assert!(updater.rig.duck.flashed == [image]);
        // No time passes in the simulation but in a wait.
        let got = &updater.got_ns;
        assert!(got.len() == 1 + 40 + 4 + 8 && got[1..41].iter().all(|&ns| ns == got[1]), "{got:?}");
        // The chip's interrupt ends each wait, so the four round trips take no longer than the chip.
        assert!(got[got.len() - 1] - got[0] < 10_000_000, "{got:?}");
        assert!(ran.line("live: window").contains("/0 fw_msgs="), "no interrupt for nothing");
        // The boot ended when it was to, not at some later look.
        assert_eq!(u64::from(ran.ms) / 10, (updater.rig.ota.exit_ns().unwrap() / 1_000_000) / 10);
    }

    #[test]
    fn a_robot_that_stays_keeps_its_address_and_comes_back() {
        let saved = list(&[profile(5, 0, NAME, 0x33)]);
        let mut steward = Steward { end_ns: 400_000_000_000, ..Steward::default() };
        // The time for a boot is 30 s, and nobody answers any more after the gateway has 12 times.
        let network = Network { answers: Some(12), ..Network::default() };
        let ran = run_with(&saved, vec![air(NAME, 2, 5200, -60)], &[0, 0, 0, 0, 0, 0], network, 30, Some(&mut steward));
        assert!((400_000..402_000).contains(&ran.ms), "{} ms: the time no longer ends, and then the service ends it", ran.ms);
        // 10 s after it was not content it was asked again.
        assert!((9_990..10_050).contains(&(steward.asked[1] - steward.asked[0])), "{:?}", steward.asked);
        let links = ran.lines.iter().filter(|line| line.starts_with("dhcp: ok ")).count();
        assert!((2..=5).contains(&links) && steward.asked.len() == links + 1, "{:#?}", ran.lines);
        assert_eq!(ran.lines.iter().filter(|line| *line == "link: lost: nobody answers").count(), links - 1, "{:#?}", ran.lines);
        assert!(ran.line("link: none").ends_with("the next search in 1000 ms"));
        assert!(ran.line("dhcp: renewed").ends_with("lease_s=120"));
        let network = ran.network.borrow();
        assert!(network.renewed >= 1 && network.announced as usize == 3 * links);
        // Only the one datagram that was whole and for this station.
        assert_eq!((network.control.len(), &network.control[0][..], steward.lives.len()), (links, &b"fine"[..], links));
        assert!(steward.lives[0].rx > 0);
    }

    /// Core 1, whose steps the service's clock drives.
    struct WithMotion<'a> {
        motion: Motion<'a>,
        due_ns: u64,
        end_ns: u64,
    }
    impl Service for WithMotion<'_> {
        fn online(&mut self, _: &Live) -> bool { true }
        fn datagram(&mut self, _: &Live, _: &[u8], _: &mut [u8; ANSWER_BYTES]) -> Option<usize> { None }
        fn is_over(&mut self, now_ns: u64) -> bool {
            if now_ns >= self.due_ns {
                self.due_ns = now_ns + 20_000_000;
                self.motion.tick(|| now_ns / 1000);
            }
            now_ns >= self.end_ns
        }
    }

    #[test]
    fn a_driver_moves_the_same_motion_core_again_after_a_lost_link() {
        let word = |message: Message| {
            let mut word = vec![0; 64];
            let len = message.encode_into(&mut word).unwrap();
            word.truncate(len);
            Some(word)
        };
        let servos = Rc::new(RefCell::new(robot()));
        let seen = Rc::new(RefCell::new(vec![]));
        let (mut link, mut states) = (0, 0);
        let pilot: Pilot = Box::new({
            let (servos, seen) = (servos.clone(), seen.clone());
            move |message| {
                let Some(message) = message else {
                    (link, states) = (link + 1, 0);
                    return Some(vec![]);
                };
                let Message::State(state) = message else { panic!("{message:?}") };
                states += 1;
                let pushing = servos.borrow().torque().iter().filter(|&&torque| torque != 0).count();
                if matches!((link, states), (1 | 2, 1 | 30) | (2, 35)) { seen.borrow_mut().push((link, state.mode, pushing, state.telemetry.limited_by.as_str().to_string())); }
                match (link, states) {
                    (1 | 2, 1) => word(Message::Init),
                    (1, 30) => None,
                    (2, 30) => word(Message::EStop),
                    _ => Some(vec![]),
                }
            }
        });
        let mut bridge = Bridge::new();
        let (io, end) = bridge.split();
        let mut core = WithMotion { motion: motion(&servos, end), due_ns: 0, end_ns: 60_000_000_000 };
        let network = Network { answers: Some(1000), pilot: Some(pilot), ..Network::default() };
        let ran = run_for(&list(&[profile(5, 0, NAME, 0x33)]), vec![air(NAME, 2, 5200, -60)], &[0; 3], network, 30, Some(&mut core), &mut IoCore::new(io));
        assert_eq!(ran.lines.iter().filter(|line| *line == "link: lost: nobody answers").count(), 1, "{:#?}", ran.lines);
        let state = |link, mode, pushing, why: &str| (link, mode, pushing, why.to_string());
        assert_eq!(seen.borrow()[..], [state(1, WireMode::Limp, 0, "none"), state(1, WireMode::Idle, 15, "none"), state(2, WireMode::Idle, 15, "none"),
            state(2, WireMode::Idle, 15, "none"), state(2, WireMode::EmergencyStop, 0, "emergency_stop")]);
    }

    #[test]
    fn a_service_ends_the_boot_whatever_goes_on() {
        let saved = list(&[profile(5, 0, NAME, 0x33)]);
        // During the handshake, between two searches, and on the link.
        for (aps, end_ms, has_other_key) in [(vec![air(NAME, 2, 5200, -60)], 3_500, true), (vec![], 9_000, false), (vec![air(NAME, 2, 5200, -60)], 6_000, false)] {
            let mut steward = Steward { end_ns: end_ms * 1_000_000, ..Steward::default() };
            let ran = run_with(&saved, aps, &[0; 4], Network { answers: Some(100), has_other_key, ..Network::default() }, 60, Some(&mut steward));
            assert!(u64::from(ran.ms) < end_ms + 7_000, "{end_ms}: {} ms {:#?}", ran.ms, ran.lines);
            assert_eq!(ran.network.borrow().asked.last(), Some(&8), "the interface is removed");
        }
    }

    #[test]
    fn the_next_network_follows_one_that_fails() {
        // The first does not let it in, and the second has no server; then there is no third.
        let saved = list(&[profile(5, 0, NAME, 0x33), profile(9, 0, b"second", 0x44)]);
        let ran = run(&saved, vec![air(NAME, 2, 5200, -60), air(b"second", 3, 5180, -30)], &[17, 0], Network::default(), 15);
        assert!(ran.line("gate4: try=1 matched").contains("matched_idx=1 priority=9 band=5 freq=5180"));
        let failed = ran.line("gate4: try=1 assoc");
        assert!(failed.starts_with("gate4: try=1 assoc=failed err=Chip(Gate4Error { step: Associate, fault: NotAssociated(17) })"), "{failed}");
        assert!(ran.line("gate4: try=2 assoc").contains(" keys=ok port=open") && ran.line("dhcp: ").starts_with("dhcp: ok ") && ran.line("live: window").contains(" icmp=1 "));

        let ran = run(&saved, vec![air(NAME, 2, 5200, -60)], &[0], Network { has_no_dhcp: true, ..Network::default() }, 30);
        let none = ran.line("dhcp: ");
        assert!(none.starts_with("dhcp: err=NoLease(Selecting) ms=1000"), "{none}");
        assert!(!ran.lines.iter().any(|line| line.starts_with("live: ")));
        // The firmware starts over: a reset, and a new interface, which the end removes.
        let asked = &ran.network.borrow().asked;
        let after = &asked[asked.iter().position(|&id| id == 0x1404).unwrap() + 1..];
        assert!(after[0] == 0 && after.contains(&6) && after.ends_with(&[8]), "{after:x?}");
    }

    #[test]
    fn a_lost_message_4_is_sent_again_ahead_of_the_keys() {
        let ran = run(&list(&[profile(5, 0, NAME, 0x33)]), vec![air(NAME, 2, 5200, -60)], &[0], Network { loses_m4: true, ..Network::default() }, 15);
        let network = ran.network.borrow();
        assert_eq!((&network.m4[..], network.arp), (&[2, 3][..], 1));
        assert!(ran.line("gate4: try=1 assoc").contains(" tx_status=Some(1) keys=ok port=open"));
    }

    #[test]
    fn an_access_point_that_never_answers_gets_no_key() {
        let ran = run(&list(&[profile(5, 0, NAME, 0x33)]), vec![air(NAME, 2, 5200, -60)], &[], Network::default(), 15);
        assert!(ran.line("gate4: try=1 assoc").starts_with("gate4: try=1 assoc=failed err=Chip(Gate4Error { step: Associate, fault: Link(NoAnswer(Wlan)) })"), "{:#?}", ran.lines);
        assert!(!ran.network.borrow().asked.contains(&0x0024), "no key is set");

        let ran = run(&list(&[profile(5, 0, NAME, 0x44)]), vec![air(NAME, 2, 5200, -60)], &[0], Network { has_other_key: true, ..Network::default() }, 15);
        let failed = ran.line("gate4: try=1 assoc");
        assert!(failed.starts_with("gate4: try=1 assoc=ok aid=23 eapol=failed m2_ms=") && failed.contains(" err=NoMessage(3, None) ms=5"), "{failed}");
        assert!(!ran.network.borrow().asked.contains(&0x0024), "no key is set");
    }

    #[test]
    fn names_are_said_aloud_only_for_hidden_networks_that_nothing_else_finds() {
        let saved = list(&[profile(5, 0, b"second", 0x44), profile(5, FLAG_HIDDEN, NAME, 0x33)]);
        let hidden = || SimAp { hidden: Some(NAME.to_vec()), ..air(NAME, 2, 2437, -60) };
        let ran = run(&saved, vec![hidden()], &[], Network::default(), 15);
        assert!(ran.line("scan: ").starts_with("scan: ok pass=3 aps=1 dropped=0 malformed=0 networks_loaded=2 matched=1 "));
        assert_eq!((ran.scans.len(), ran.scans[7].len()), (8, 11));
        assert!(ran.line("gate4: try=1 m").contains("matched_idx=1 priority=5 band=2 freq=2437"));

        let ran = run(&saved, vec![hidden(), air(b"second", 3, 5745, -60)], &[], Network::default(), 15);
        assert!(ran.line("scan: ").starts_with("scan: ok pass=2 aps=1 dropped=0 malformed=0 networks_loaded=2 matched=1 "));
        assert_eq!(ran.scans.len(), 7);

        // Without a saved network in sight the chip only ever listens.
        let ran = run(&list(&[profile(5, 0, NAME, 0x33)]), vec![air(b"other", 2, 5200, -60)], &[], Network::default(), 15);
        assert_eq!((ran.lines.len(), ran.scans.len()), (1, 7));
        assert!(ran.lines[0].contains(" pass=2 aps=1 ") && ran.lines[0].contains(" matched=0 "), "{:?}", ran.lines);
        assert!(!ran.network.borrow().asked.contains(&0x1800));
    }
}

/// The MicroDuck's own servos behind the motion core.
#[cfg(test)]
mod motion_tests {
    use super::{duck_setup::*, policy_check, tests::{ServoLine, Servos}};
    use duck_ctl::{config::{FULL_PWM, STANDING}, safety::Governor, wire::Message, DxlBodyImu, PolicySlot, Servo};
    use dxl2::DxlBus;
    use microduck_runtime::{Bridge, MotionBoard, MotionCore, MotionEnd, Senses};
    use std::cell::{Cell, RefCell};

    pub struct Quiet;
    impl MotionBoard for Quiet {
        fn sense(&mut self, _: u64) -> Senses { Senses::default() }
    }

    pub type Motion<'a> = MotionCore<'a, ServoLine<'a>, DxlBodyImu, Quiet>;

    /// The servos as they were read from the robot: on a full pack, and with torque on from the system before.
    pub fn robot() -> Servos {
        let map = servo_map().unwrap();
        let mut servos = Servos::with_ids(map.ids());
        for (i, table) in servos.tables.iter_mut().enumerate() {
            let place = &map.servos()[i];
            (table[1], table[63], table[70]) = (4, 0x34, 1);
            table[20..24].copy_from_slice(&place.homing_offset.to_le_bytes());
            table[132..136].copy_from_slice(&place.to_steps(STANDING.get(i).copied().unwrap_or(0.0)).unwrap().to_le_bytes());
            table[144..146].copy_from_slice(&82u16.to_le_bytes());
        }
        servos
    }

    pub fn motion<'a>(servos: &'a RefCell<Servos>, end: MotionEnd<'a>) -> Motion<'a> {
        MotionCore::new(DxlBus::new(ServoLine(servos), bus()), servo_map().unwrap(), config(), body_imu(), Quiet, end).map_err(|(e, _)| e).unwrap()
    }

    #[test]
    fn the_robots_servos_and_limits_pass_every_check() {
        let map = servo_map().unwrap();
        assert_eq!(*map.ids(), [20, 21, 22, 23, 24, 10, 11, 12, 13, 14, 30, 31, 32, 33, 34]);
        for servo in Servo::ALL {
            let place = map.get(servo);
            assert_eq!(place.homing_offset, if matches!(servo, Servo::LeftKnee | Servo::RightKnee) { -512 } else { 0 }, "{servo:?}");
            if let Some(stands_at) = STANDING.get(servo as usize) { assert!((place.min_rad..=place.max_rad).contains(stands_at), "{servo:?}"); }
            for n in 0..=100 {
                let rad = place.min_rad + (place.max_rad - place.min_rad) * n as f32 / 100.0;
                assert!((place.to_radians(place.to_steps(rad).unwrap()) - rad).abs() < 0.002, "{servo:?} {rad}");
            }
        }
        let config = config();
        // All of the pack, as the stock system: heat and the supply's limits guard the motors.
        assert_eq!((config.goal_pwm, config.hot_c, config.too_hot_c), (FULL_PWM, 60, 68));
        assert_eq!((config.servo_too_low_v, config.servo_too_high_v), (6.2, 8.4));
        assert!(Governor::new(config).is_ok());
        assert_eq!(POLICIES.iter().filter(|file| file.is_required).map(|file| (file.path, file.slots)).collect::<Vec<_>>(), [(policy_check::PATH, &[PolicySlot::Walk, PolicySlot::StandUp][..])]);
        // The telemetry has room for 28 bytes of a name.
        assert!(POLICIES.iter().all(|file| file.name().ends_with(".onnx") && file.name().len() <= 28));
    }

    #[test]
    fn a_stop_ahead_of_a_reset_waits_for_every_servo() {
        let (servos, mut bridge) = (RefCell::new(robot()), Bridge::new());
        let (mut io, end) = bridge.split();
        let stopper = end.stopper();
        let (motion, now_ns) = (RefCell::new(motion(&servos, end)), Cell::new(1_000_000_000));
        // Core 1 takes a step every 20 ms.
        let pass = |ns: u64| {
            let before = now_ns.replace(now_ns.get() + ns);
            if before / 20_000_000 != now_ns.get() / 20_000_000 { motion.borrow_mut().tick(|| now_ns.get() / 1000); }
        };
        let wait = || {
            let start = now_ns.get();
            (wait_until_off(|| stopper.is_off(), || now_ns.get(), pass), (now_ns.get() - start) / 1_000_000)
        };
        assert_eq!(servos.borrow().torque(), [1; 15], "left on by the system before");
        assert!(!stopper.is_off());
        pass(20_000_000);
        assert_eq!((servos.borrow().torque(), stopper.is_off()), (vec![0; 15], true), "the first step takes it");

        let mut stand = |secs: u64| {
            for _ in 0..50 * secs {
                io.take();
                if stopper.is_off() { assert!(io.send(now_ns.get() / 1000, &Message::Init)); }
                pass(20_000_000);
            }
            assert_eq!((servos.borrow().torque(), stopper.is_off()), (vec![1; 15], false));
        };
        stand(1);
        stopper.stop();
        assert_eq!(wait(), (true, 20));
        assert_eq!(servos.borrow().torque(), [0; 15]);
        // One that is not there any more cannot confirm it. The others are off, and the wait ends.
        stand(1);
        servos.borrow_mut().dead.push(23);
        stopper.stop();
        assert_eq!(wait(), (false, STOP_NS / 1_000_000));
        assert_eq!(servos.borrow().torque().iter().map(|&torque| u32::from(torque)).sum::<u32>(), 1);
        servos.borrow_mut().dead.clear();
        assert!(wait().0, "it comes back, and the motion core has gone on trying");
    }
}

/// The control port of a robot that stays.
#[cfg(test)]
mod ota_tests {
    use super::wifi_ota::{boot_nonce, is_superseded, Board, Exit, InstallOutcome, Live, ModelSlot, Ota, Status, ANSWER_BYTES, BUILD_TAG, MODEL_MAGIC, MODEL_ROOM};
    use makepad_os_core::{arm64::{branch_to, ImageHeader, IMAGE_FLAGS_4K_ANYWHERE}, ota::Sha256, rk3566_ota::{OtaPacket, OtaReject, OtaReply, MAX_PACKET_BYTES, MAX_TRANSFER_BYTES}};
    use makepad_os_net::crypto::hmac_sha256;

    const KEY: [u8; 32] = [0x5a; 32];
    const NONCE: u64 = 0x0102_0304_0506_0708;
    const SEC: u64 = 1_000_000_000;
    const LIVE: Live = Live { ip: [192, 0, 2, 2], rx: 10, tx: 20, duck_msgs: 30 };

    pub struct Duck {
        pub now_ns: u64,
        status: Status,
        log: Vec<u8>,
        /// The images it was given, whether it takes them, and how often it was sent back to the stock system.
        pub flashed: Vec<Vec<u8>>,
        takes: bool,
        /// What its eyes were handed, the models that they came to, and whether they are there and can look with one.
        slot: ModelSlot,
        models: Vec<Vec<u8>>,
        has_eyes: bool,
        sees: bool,
        clears: bool,
        stocked: u32,
    }
    impl Board for Duck {
        fn now_ns(&mut self) -> u64 { self.now_ns }
        fn status(&mut self) -> Status { self.status }
        fn copy_log(&mut self, offset: u64, out: &mut [u8]) -> (u64, usize) {
            let rest = self.log.get(offset as usize..).unwrap_or(&[]);
            let len = rest.len().min(out.len());
            out[..len].copy_from_slice(&rest[..len]);
            (self.log.len() as u64, len)
        }
        fn flash(&mut self, image: &[u8], sha256: &[u8; 32]) -> bool {
            assert_eq!(Sha256::digest(image), *sha256);
            self.flashed.push(image.to_vec());
            self.now_ns += 5 * SEC;
            self.takes
        }
        fn start_model_install(&mut self, session_id: u32, bytes: Vec<u8>) -> bool { self.has_eyes && self.slot.offer(session_id, bytes).is_ok() }
        fn poll_model_install(&mut self, session_id: u32) -> InstallOutcome { self.slot.outcome(session_id) }
        fn stock_next(&mut self) -> bool {
            self.stocked += 1;
            self.clears
        }
    }

    impl Duck {
        /// The eyes' thread gets its turn.
        fn look(&mut self) {
            if let Some(model) = self.slot.take() {
                self.models.push(model);
                self.slot.settle(self.sees);
            }
        }
    }

    pub struct Rig { pub ota: Ota, pub duck: Duck }

    impl Rig {
        pub fn new() -> Self {
            let mut ota = Ota::new(NONCE);
            assert!(ota.set_key(&KEY));
            let status = Status { uptime_ms: 12_345, permanent: true, boot_a_left: Some(1), slot_ready: true, soc_temp_mc: Some(41_500) };
            Self { ota, duck: Duck { now_ns: SEC, status, log: (0..3000u32).map(|n| n as u8).collect(), flashed: vec![], takes: true, slot: ModelSlot::new(), models: vec![], has_eyes: true, sees: true, clears: true, stocked: 0 } }
        }
        fn send(&mut self, datagram: &[u8]) -> Option<Vec<u8>> {
            let mut out = [0; ANSWER_BYTES];
            self.ota.on_datagram(&LIVE, datagram, &mut self.duck, &mut out).map(|len| out[..len].to_vec())
        }
        fn ask(&mut self, request: &[u8]) -> Vec<u8> { self.send(&signed(&KEY, NONCE, request)).unwrap() }
        fn packet(&mut self, packet: OtaPacket) -> OtaReply {
            let mut buf = [0; MAX_PACKET_BYTES];
            let len = packet.encode(&mut buf).unwrap();
            OtaReply::parse(&self.ask(&buf[..len])).unwrap()
        }
        /// The same packet for a model.
        fn model(&mut self, packet: OtaPacket) -> OtaReply { OtaReply::parse(&self.ask(&model_packet(packet))).unwrap() }
        /// Sends all of a model that is announced as `terms`, and the word that this was all, which its eyes do not wait for.
        fn upload(&mut self, session_id: u32, terms: OtaPacket, model: &[u8]) -> OtaReply {
            let total_chunks = model.len().div_ceil(1024) as u16;
            assert_eq!(self.model(terms), OtaReply::Ack { session_id, received_chunks: 0, total_chunks, next_missing: 0 });
            for (index, data) in (0..).zip(model.chunks(1024)) {
                assert_eq!(self.model(OtaPacket::Chunk { session_id, index, data }), OtaReply::Ack { session_id, received_chunks: index + 1, total_chunks, next_missing: index + 1 });
            }
            self.model(OtaPacket::Commit { session_id })
        }
        pub fn exit(&mut self) -> Option<Exit> { self.ota.poll(self.duck.now_ns) }
        fn exit_after(&mut self, ns: u64) -> Option<Exit> {
            self.duck.now_ns += ns;
            self.exit()
        }
        /// Begins `image` and sends all of it.
        fn transfer(&mut self, session_id: u32, image: &[u8]) {
            assert!(matches!(self.packet(begin(session_id, image)), OtaReply::Ack { received_chunks: 0, .. }));
            for (index, data) in (0..).zip(image.chunks(1024)) { assert!(matches!(self.packet(OtaPacket::Chunk { session_id, index, data }), OtaReply::Ack { .. })); }
        }
    }

    fn signed(key: &[u8], nonce: u64, request: &[u8]) -> Vec<u8> {
        let nonce = nonce.to_le_bytes();
        [request, &nonce, &hmac_sha256(key, &[&nonce, request])].concat()
    }
    fn control(op: u8, param: &[u8]) -> Vec<u8> { [b"MCTL\x01", &[op][..], param].concat() }
    fn refusal(why: &str) -> Vec<u8> { control(0xff, why.as_bytes()) }
    fn begin(session_id: u32, image: &[u8]) -> OtaPacket<'static> { OtaPacket::Begin { session_id, total_bytes: image.len() as u32, chunk_size: 1024, sha256: Sha256::digest(image) } }
    fn reject(session_id: u32, code: OtaReject) -> OtaReply { OtaReply::Reject { session_id, code } }
    /// All of it is there, and there is no more to tell yet.
    fn whole(session_id: u32, file: &[u8]) -> OtaReply {
        let chunks = file.len().div_ceil(1024) as u16;
        OtaReply::Ack { session_id, received_chunks: chunks, total_chunks: chunks, next_missing: chunks }
    }

    fn request(packet: OtaPacket) -> Vec<u8> {
        let mut buf = [0; MAX_PACKET_BYTES];
        let len = packet.encode(&mut buf).unwrap();
        signed(&KEY, NONCE, &buf[..len])
    }
    fn model_packet(packet: OtaPacket) -> Vec<u8> {
        let mut buf = [0; MAX_PACKET_BYTES];
        let len = packet.encode(&mut buf).unwrap();
        buf[..4].copy_from_slice(&MODEL_MAGIC);
        buf[..len].to_vec()
    }
    pub fn begin_request(session_id: u32, image: &[u8]) -> Vec<u8> { request(begin(session_id, image)) }
    pub fn commit_request(session_id: u32) -> Vec<u8> { request(OtaPacket::Commit { session_id }) }
    pub fn chunks(session_id: u32, image: &[u8]) -> Vec<Vec<u8>> {
        (0..).zip(image.chunks(1024)).map(|(index, data)| request(OtaPacket::Chunk { session_id, index, data })).collect()
    }

    pub fn kernel(len: usize) -> Vec<u8> {
        let mut image: Vec<u8> = (0..len as u32).map(|i| (i.wrapping_mul(0x9e37_79b1) >> 24) as u8).collect();
        image[..64].copy_from_slice(&ImageHeader { code0: branch_to(64), text_offset: 0x28_0000, image_size: len as u64 + 0x8000, flags: IMAGE_FLAGS_4K_ANYWHERE }.encode());
        image
    }

    #[test]
    fn hello_tells_everyone_the_nonce_and_nothing_private() {
        let mut rig = Rig::new();
        let hello = [&b"MCTL\x01\x81\x08\x07\x06\x05\x04\x03\x02\x01\x39\x30\0\0\0\0\0\0\x01\x01\x01"[..], BUILD_TAG.as_bytes()].concat();
        assert_eq!(rig.send(b"MCTL\x01\x01"), Some(hello.clone()));
        // Without a key nothing else is answered, and no image is taken.
        for file in [&KEY[..31], &[0x5a; 33], &[]] { assert!(!rig.ota.set_key(file)); }
        rig.duck.status.boot_a_left = None;
        assert_eq!(rig.send(b"MCTL\x01\x01").unwrap()[22..25], [1, 255, 0]);
        for request in [control(2, &[]), control(5, &[]), b"MOTA\x01\x03\x01\0\0\0".to_vec()] { assert_eq!(rig.ask(&request), refusal("no key on the robot")); }
        assert_eq!((rig.duck.stocked, rig.exit_after(9 * SEC)), (0, None));
        // What is no request at all gets no answer.
        for noise in [&b""[..], b"MCT", b"MCTL", b"MCTL\x01", b"MCTL\x02\x01", b"HELO\x01\x01"] { assert_eq!(rig.send(noise), None); }
        let nonces = [(1, 2, [3; 6], 4), (2, 2, [3; 6], 4), (1, 3, [3; 6], 4), (1, 2, [4; 6], 4), (1, 2, [3; 6], 5)].map(|(ns, ticks, mac, boot)| boot_nonce(ns, ticks, mac, boot));
        assert!((1..5).all(|n| !nonces[..n].contains(&nonces[n])), "{nonces:x?}");
    }

    #[test]
    fn only_the_key_and_this_boots_nonce_open_a_request() {
        let mut rig = Rig::new();
        let stock = control(5, &[]);
        let good = signed(&KEY, NONCE, &stock);
        let commit = b"MOTA\x01\x03\x01\0\0\0";
        for bad in [signed(&[0x5b; 32], NONCE, &stock), signed(&KEY, NONCE + 1, &stock), signed(&[0; 32], NONCE, commit), signed(&KEY, NONCE - 1, commit)] {
            assert_eq!(rig.send(&bad), Some(refusal("wrong key or boot nonce")));
        }
        for at in 6..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 1;
            assert_eq!(rig.send(&bad), Some(refusal("wrong key or boot nonce")), "byte {at}");
        }
        for bad in [&stock[..], &good[..good.len() - 7]] { assert_eq!(rig.send(bad), Some(refusal("not authenticated"))); }
        assert_eq!(rig.send(&good[..good.len() - 1]), Some(refusal("wrong key or boot nonce")));
        assert_eq!((rig.duck.stocked, rig.exit_after(9 * SEC)), (0, None));
        assert_eq!(rig.send(&good), Some(control(0x85, b"OK")));
        assert_eq!(rig.duck.stocked, 1);
    }

    #[test]
    fn the_robot_tells_how_it_is_and_what_it_logged() {
        let mut rig = Rig::new();
        let text = |rig: &mut Rig| String::from_utf8(rig.ask(&control(2, &[])).split_off(6)).unwrap();
        assert_eq!(text(&mut rig), format!("uptime_ms=12345\npermanent=1\nboot_a_left=1\nip=192.0.2.2\nsoc_temp_mc=41500\nrx=10\ntx=20\nduck_msgs=30\nota_ready=1\nbuild_tag={BUILD_TAG}\n"));
        (rig.duck.status.soc_temp_mc, rig.duck.status.boot_a_left, rig.duck.status.slot_ready) = (None, None, false);
        let unknown = text(&mut rig);
        assert!(["soc_temp_mc=unknown\n", "boot_a_left=unknown\n", "ota_ready=0\n"].iter().all(|line| unknown.contains(line)), "{unknown}");

        let mut log: Vec<u8> = vec![];
        for len in [1024, 1024, 952, 0] {
            let answer = rig.ask(&control(3, &(log.len() as u32).to_le_bytes()));
            assert_eq!((&answer[..10], answer.len()), (&b"MCTL\x01\x83\xb8\x0b\0\0"[..], 10 + len));
            log.extend(&answer[10..]);
        }
        assert!(log == rig.duck.log);
        for odd in [control(3, &[]), control(3, &[0; 5]), control(2, &[0]), control(4, &[0]), control(1, &[]), control(9, &[])] { assert_eq!(rig.ask(&odd), refusal("no such request")); }
    }

    #[test]
    fn a_reset_waits_until_its_answer_is_out() {
        let mut rig = Rig::new();
        for _ in 0..3 {
            assert_eq!(rig.ask(&control(4, &[])), control(0x84, b"OK"));
            assert_eq!(rig.exit_after(SEC / 4), None, "the answer may be lost and asked for again");
        }
        assert_eq!((rig.exit_after(SEC / 2), rig.duck.stocked), (Some(Exit::Reboot), 0));

        // The stock system only once the counter is cleared, and then nothing leads elsewhere.
        let mut rig = Rig::new();
        rig.duck.clears = false;
        assert_eq!(rig.ask(&control(5, &[])), refusal("BOOT_A_LEFT was not cleared, see the log"));
        assert_eq!(rig.exit_after(9 * SEC), None);
        rig.duck.clears = true;
        for op in [5, 5, 4] { assert_eq!(rig.ask(&control(op, &[])), control(op | 0x80, b"OK")); }
        assert_eq!((rig.exit_after(SEC), rig.duck.stocked), (Some(Exit::Stock), 2));
        assert_eq!(rig.packet(begin(1, &kernel(5000))), reject(1, OtaReject::Busy));
    }

    #[test]
    fn a_new_kernel_goes_from_the_air_into_the_slot() {
        let image = kernel(300_001);
        let mut rig = Rig::new();
        let commit = OtaPacket::Commit { session_id: 7 };
        assert_eq!(rig.packet(commit), reject(7, OtaReject::NoSession));
        assert!(matches!(rig.packet(begin(7, &image)), OtaReply::Ack { total_chunks: 293, next_missing: 0, .. }));
        assert_eq!(rig.packet(begin(8, &image)), reject(8, OtaReject::Busy));
        // Backwards, and the last one is late.
        for (index, data) in (0..).zip(image.chunks(1024)).collect::<Vec<_>>().into_iter().rev().filter(|c| c.0 != 292) { rig.packet(OtaPacket::Chunk { session_id: 7, index, data }); }
        assert_eq!(rig.packet(commit), OtaReply::Ack { session_id: 7, received_chunks: 292, total_chunks: 293, next_missing: 292 });
        assert!(rig.duck.flashed.is_empty() && rig.exit().is_none());
        rig.packet(OtaPacket::Chunk { session_id: 7, index: 292, data: &image[292 * 1024..] });
        for _ in 0..3 { assert_eq!((rig.packet(commit), rig.exit_after(SEC / 4)), (OtaReply::Ready { session_id: 7 }, None)); }
        assert!(rig.duck.flashed == [&image[..]], "once");
        assert_eq!(rig.packet(begin(8, &image)), reject(8, OtaReject::Busy));
        assert_eq!(rig.exit_after(SEC / 2), Some(Exit::Reboot));
    }

    #[test]
    fn a_transfer_that_fails_keeps_its_reason_and_no_memory_of_the_next() {
        let image = kernel(5000);
        let mut rig = Rig::new();
        let (commit, abort) = (|session_id| OtaPacket::Commit { session_id }, |session_id| OtaPacket::Abort { session_id });
        // The slot does not take it.
        rig.duck.takes = false;
        rig.transfer(1, &image);
        for _ in 0..2 { assert_eq!(rig.packet(commit(1)), reject(1, OtaReject::NotInstalled)); }
        assert_eq!((rig.duck.flashed.len(), rig.exit_after(9 * SEC)), (1, None));
        // Given up, by the sender and by silence.
        rig.transfer(2, &image);
        for _ in 0..2 { assert_eq!(rig.packet(abort(2)), reject(2, OtaReject::Aborted)); }
        rig.transfer(3, &image);
        assert_eq!(rig.exit_after(29 * SEC), None);
        assert!(matches!(rig.packet(begin(3, &image)), OtaReply::Ack { received_chunks: 5, .. }), "a word keeps it open");
        assert_eq!(rig.exit_after(29 * SEC), None);
        rig.packet(begin(9, &image));
        assert_eq!(rig.exit_after(SEC), None);
        assert_eq!(rig.packet(commit(3)), reject(3, OtaReject::Aborted), "another sender does not");
        // No image for this board, and sizes that cannot be.
        let mut other = image.clone();
        other[0x38] = 0;
        rig.transfer(4, &other);
        assert_eq!(rig.packet(commit(4)), reject(4, OtaReject::BadImage));
        for (session_id, total_bytes) in [(5, 0), (6, MAX_TRANSFER_BYTES as u32 + 1), (7, u32::MAX)] {
            assert_eq!(rig.packet(OtaPacket::Begin { session_id, total_bytes, chunk_size: 1024, sha256: [0; 32] }), reject(session_id, OtaReject::BadSize));
        }
        assert_eq!(rig.duck.flashed.len(), 1);
        // A boot that is not confirmed, or has no file for it, takes none.
        rig.duck.takes = true;
        for (permanent, slot_ready) in [(false, true), (true, false)] {
            (rig.duck.status.permanent, rig.duck.status.slot_ready) = (permanent, slot_ready);
            assert_eq!(rig.packet(begin(8, &image)), reject(8, OtaReject::NotInstalled));
        }
        (rig.duck.status.permanent, rig.duck.status.slot_ready) = (true, true);
        rig.transfer(8, &image);
        assert_eq!(rig.packet(commit(8)), OtaReply::Ready { session_id: 8 });
    }

    #[test]
    fn a_model_goes_from_the_air_to_the_eyes_and_nothing_restarts() {
        // No image, and its last chunk is short.
        let model: Vec<u8> = (0..800_001u32).map(|i| (i.wrapping_mul(0x9e37_79b1) >> 24) as u8).collect();
        let (begin_model, commit) = (model_packet(begin(1, &model)), model_packet(OtaPacket::Commit { session_id: 1 }));
        let mut rig = Rig::new();
        for request in [&begin_model, &commit] {
            for bad in [signed(&[0x5b; 32], NONCE, request), signed(&KEY, NONCE + 1, request)] { assert_eq!(rig.send(&bad), Some(refusal("wrong key or boot nonce"))); }
            // A digest over a kernel's packet opens no model's.
            let mut swapped = signed(&KEY, NONCE, &[b"MOTA", &request[4..]].concat());
            swapped[..4].copy_from_slice(&MODEL_MAGIC);
            assert_eq!(rig.send(&swapped), Some(refusal("wrong key or boot nonce")));
        }
        assert_eq!(rig.model(OtaPacket::Commit { session_id: 1 }), reject(1, OtaReject::NoSession));

        // It needs no place on the card.
        rig.duck.status.slot_ready = false;
        assert_eq!(rig.upload(2, begin(2, &model), &model), whole(2, &model));
        rig.duck.look();
        for _ in 0..2 { assert_eq!(rig.model(OtaPacket::Commit { session_id: 2 }), OtaReply::Ready { session_id: 2 }, "its answer was lost"); }
        assert!(rig.duck.models == [&model[..]], "once");
        // Another than was announced, one that the eyes do not take, and one that is too large.
        assert_eq!(rig.upload(3, begin(3, &model[1..]), &model[..800_000]), reject(3, OtaReject::BadDigest));
        assert_eq!(rig.duck.models.len(), 1);
        (rig.duck.sees, rig.duck.has_eyes) = (false, false);
        assert_eq!(rig.upload(4, begin(4, &model[..5000]), &model[..5000]), reject(4, OtaReject::NotInstalled), "nobody is there to take it");
        rig.duck.has_eyes = true;
        assert_eq!(rig.upload(10, begin(10, &model[..5000]), &model[..5000]), whole(10, &model[..5000]));
        rig.duck.look();
        for session_id in [10, 10] { assert_eq!(rig.model(OtaPacket::Commit { session_id }), reject(session_id, OtaReject::NotInstalled)); }
        assert_eq!(rig.duck.models.len(), 2);
        rig.duck.sees = true;
        let too_large = OtaPacket::Begin { session_id: 5, total_bytes: MODEL_ROOM as u32 + 1, chunk_size: 1024, sha256: [0; 32] };
        assert_eq!(rig.model(too_large), reject(5, OtaReject::BadSize));
        assert_eq!((rig.exit_after(99 * SEC), rig.ota.exit_ns(), rig.duck.stocked, rig.duck.flashed.len()), (None, None, 0, 0));

        // A kernel follows in the same boot, and then nothing else.
        rig.duck.status.slot_ready = true;
        assert_eq!(rig.upload(6, begin(6, &model), &model), whole(6, &model));
        rig.duck.look();
        assert_eq!(rig.model(OtaPacket::Commit { session_id: 6 }), OtaReply::Ready { session_id: 6 });
        let image = kernel(5000);
        rig.transfer(7, &image);
        assert_eq!(rig.packet(OtaPacket::Commit { session_id: 7 }), OtaReply::Ready { session_id: 7 });
        assert!(rig.duck.flashed == [&image[..]]);
        for session_id in [7, 8] { assert_eq!(rig.model(begin(session_id, &model)), reject(session_id, OtaReject::Busy)); }
        assert_eq!(rig.exit_after(SEC), Some(Exit::Reboot));
    }

    #[test]
    fn a_model_that_the_eyes_have_not_come_to_yet_is_neither_ready_nor_replaced() {
        let (first, second) = (vec![1; 5000], vec![2; 6000]);
        let commit = |session_id| OtaPacket::Commit { session_id };
        let mut rig = Rig::new();
        assert_eq!(rig.upload(1, begin(1, &first), &first), whole(1, &first));
        // However long that takes.
        assert_eq!(rig.exit_after(99 * SEC), None);
        for _ in 0..2 {
            for packet in [commit(1), begin(1, &first)] { assert_eq!(rig.model(packet), whole(1, &first)); }
            assert_eq!(rig.model(begin(2, &second)), reject(2, OtaReject::Busy));
            assert_eq!(rig.model(commit(2)), reject(2, OtaReject::NoSession));
        }
        // They took it, and still read it.
        let model = rig.duck.slot.take().unwrap();
        assert_eq!((model == first, rig.model(commit(1)), rig.model(begin(2, &second))), (true, whole(1, &first), reject(2, OtaReject::Busy)));
        assert!(rig.duck.slot.offer(2, second.clone()) == Err(second.clone()));
        rig.duck.slot.settle(true);
        // The next one may begin at once, also if the first sender never asks again.
        assert_eq!(rig.upload(2, begin(2, &second), &second), whole(2, &second));
        assert_eq!(rig.duck.slot.outcome(1), InstallOutcome::Rejected, "that is over");
        rig.duck.look();
        assert_eq!(rig.model(commit(2)), OtaReply::Ready { session_id: 2 });
        assert!(rig.duck.models == [second]);

        // A kernel does not wait for the eyes.
        assert_eq!(rig.upload(3, begin(3, &first), &first), whole(3, &first));
        rig.transfer(3, &kernel(5000));
        assert_eq!(rig.packet(commit(3)), OtaReply::Ready { session_id: 3 });
        assert_eq!(rig.exit_after(SEC), Some(Exit::Reboot));
    }

    #[test]
    fn what_became_of_a_model_says_nothing_about_a_kernel_of_the_same_session() {
        let image = kernel(5000);
        let commit = OtaPacket::Commit { session_id: 1 };
        for is_silent in [false, true] {
            // Given up by its sender, or by silence.
            let end = |rig: &mut Rig| if is_silent { assert_eq!(rig.exit_after(30 * SEC), None) };
            let mut rig = Rig::new();
            assert!(matches!(rig.model(begin(1, &image)), OtaReply::Ack { .. }));
            end(&mut rig);
            if !is_silent { rig.model(OtaPacket::Abort { session_id: 1 }); }
            assert_eq!((rig.packet(commit), rig.model(commit)), (reject(1, OtaReject::NoSession), reject(1, OtaReject::Aborted)));
            rig.transfer(1, &image);
            assert_eq!(rig.packet(commit), OtaReply::Ready { session_id: 1 });

            let mut rig = Rig::new();
            rig.transfer(1, &image);
            end(&mut rig);
            if !is_silent { rig.packet(OtaPacket::Abort { session_id: 1 }); }
            assert_eq!((rig.model(commit), rig.packet(commit)), (reject(1, OtaReject::NoSession), reject(1, OtaReject::Aborted)));
            assert_eq!(rig.upload(1, begin(1, &image), &image), whole(1, &image));
            rig.duck.look();
            assert_eq!(rig.model(commit), OtaReply::Ready { session_id: 1 });
        }
        // One that could not be installed, either way.
        let mut rig = Rig::new();
        (rig.duck.takes, rig.duck.sees) = (false, false);
        rig.upload(1, begin(1, &image), &image);
        rig.duck.look();
        assert_eq!(rig.model(commit), reject(1, OtaReject::NotInstalled));
        rig.transfer(1, &image);
        assert_eq!(rig.packet(commit), reject(1, OtaReject::NotInstalled));
        rig.duck.sees = true;
        rig.upload(1, begin(1, &image), &image);
        rig.duck.look();
        assert_eq!(rig.model(commit), OtaReply::Ready { session_id: 1 });
    }

    #[test]
    fn a_model_and_a_kernel_never_mix() {
        let image = kernel(5000);
        let mut rig = Rig::new();
        rig.transfer(1, &image);
        // The same session by name, and all of it is there.
        assert_eq!(rig.model(OtaPacket::Commit { session_id: 1 }), reject(1, OtaReject::NoSession));
        assert_eq!(rig.model(begin(1, &image)), reject(1, OtaReject::Busy));
        assert!(rig.duck.models.is_empty());
        assert_eq!(rig.packet(OtaPacket::Abort { session_id: 1 }), reject(1, OtaReject::Aborted));
        for (index, data) in (0..).zip(image.chunks(1024)) {
            if index == 0 { assert!(matches!(rig.model(begin(2, &image)), OtaReply::Ack { .. })); }
            rig.model(OtaPacket::Chunk { session_id: 2, index, data });
        }
        assert_eq!(rig.packet(OtaPacket::Commit { session_id: 2 }), reject(2, OtaReject::NoSession));
        assert_eq!(rig.packet(begin(2, &image)), reject(2, OtaReject::Busy));
        assert!(rig.duck.flashed.is_empty());
        assert_eq!(rig.exit_after(30 * SEC), None);
        assert_eq!(rig.model(OtaPacket::Commit { session_id: 2 }), reject(2, OtaReject::Aborted), "silence ends it too");

        // In a burst of a model's chunks the last one is answered, and one of a kernel's is none of them.
        let mut ack = [0; 16];
        OtaReply::Ack { session_id: 3, received_chunks: 1, total_chunks: 5, next_missing: 1 }.encode(&mut ack).unwrap();
        let chunk = |index| OtaPacket::Chunk { session_id: 3, index, data: &[7; 1024] };
        let models = [0, 1].map(|index| signed(&KEY, NONCE, &model_packet(chunk(index))));
        assert!(is_superseded(&models[0], &ack, || Some(&models[1])));
        let other = request(chunk(1));
        assert!(!is_superseded(&models[0], &ack, || Some(&other)) && !is_superseded(&other, &ack, || Some(&models[1])) && !is_superseded(&models[0], &ack, || None));
    }
}
