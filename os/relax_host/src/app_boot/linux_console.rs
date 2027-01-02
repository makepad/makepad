//! A terminal reader owns one private guest. Only serial bytes cross the domain
//! boundary. No disk, network, clipboard, workspace or host command execution.
use makepad_os_arm64_softvm::{SoftVm, SoftVmConfig, StepOutcome, SLICE_QUANTUM};
use std::cell::RefCell;
use std::sync::atomic::AtomicBool;

const RAM: u64 = 192 << 20;
const CLOSED: isize = -1;
const IDLE: isize = -2;

enum Guest {
    Soft(Box<SoftVm>),
    #[cfg(target_arch = "x86_64")]
    Hardware(Box<crate::pal_hypervisor::PalHypervisor>, Box<makepad_os_vmm::machine::LinuxMachine>),
}

fn image(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("Cannot read {path} ({e})"))
}

/// The kernel's own bytes, plain or packed. They must fit the guest's RAM.
fn restored(path: &str, stored: Vec<u8>) -> Result<Vec<u8>, String> {
    makepad_os_core::lz4_boot::unpack(stored, RAM).map_err(|e| format!("Damaged kernel {path} ({e:?})"))
}

impl Guest {
    fn open() -> Result<Self, String> {
        let mode = match std::fs::read_to_string("/etc/terminal-vm") {
            Ok(mode) => mode,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "softvm".to_owned(),
            Err(e) => return Err(format!("Cannot read /etc/terminal-vm ({e})")),
        };
        match mode.trim() {
            "realvm" => return Self::hardware(),
            "softvm" => {}
            _ => return Err("Set /etc/terminal-vm to softvm or realvm".into()),
        }
        let path = "/vm/Image-arm64";
        let kernel = restored(path, image(path)?)?;
        let initrd = image("/vm/initramfs-arm64.cpio")?;
        let pal = super::BOOT_PAL.get().ok_or("Missing console PAL")?;
        let mut config = SoftVmConfig {
            ram_bytes: RAM,
            cmdline: "console=ttyAMA0 earlycon=pl011,0x09000000 nokaslr kpti=off rdinit=/init quiet panic=-1".into(),
            ..Default::default()
        };
        if (pal.getrandom)(config.rng_seed.as_mut_ptr(), config.rng_seed.len()) != config.rng_seed.len() {
            return Err("No guest seed available".into());
        }
        let mut vm = SoftVm::new(config).map_err(|e| format!("SoftVM allocation failed ({e:?})"))?;
        vm.load_linux_image(&kernel, Some(&initrd)).map_err(|e| format!("Invalid ARM64 guest ({e:?})"))?;
        Ok(Self::Soft(Box::new(vm)))
    }

    #[cfg(not(target_arch = "x86_64"))]
    fn hardware() -> Result<Self, String> {
        Err("Hardware Linux guests require a supported hypervisor. Select softvm on this board.".into())
    }

    #[cfg(target_arch = "x86_64")]
    fn hardware() -> Result<Self, String> {
        use crate::pal_hypervisor::PalHypervisor;
        use makepad_os_vmm::{machine::{LinuxDevices, LinuxMachine, LinuxVmConfig}, HvBackendKind};
        let pal = super::BOOT_PAL.get().ok_or("Missing console PAL")?;
        let caps = PalHypervisor::query_caps(pal).map_err(|e| format!("Hypervisor query failed ({e:?})"))?;
        if !matches!(HvBackendKind::from_u32(caps.backend), HvBackendKind::AmdSvm | HvBackendKind::IntelVmx) {
            return Err("Hardware Linux guest unavailable. Select softvm.".into());
        }
        let kernel = {
            let mut found = None;
            for path in ["/vm/vmlinux-x86_64", "/vm/bzImage-x86_64", "/vm/vmlinux"] {
                match std::fs::read(path) {
                    Ok(stored) => {
                        found = Some(restored(path, stored)?);
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(format!("Cannot read {path} ({e})")),
                }
            }
            found.ok_or_else(|| "Missing /vm/vmlinux-x86_64".to_string())?
        };
        let initrd = image("/vm/initramfs-x86_64.cpio")?;
        let mut hv = PalHypervisor::create(pal).map_err(|e| format!("VM creation failed ({e:?})"))?;
        let cfg = LinuxVmConfig {
            ram_bytes: RAM, enable_console: false,
            cmdline: "console=ttyS0 rdinit=/init quiet panic=-1".into(),
            ..Default::default()
        };
        let devices = LinuxDevices::default();
        let vm = LinuxMachine::new(&mut hv, &cfg, &kernel, Some(&initrd), devices)
            .map_err(|e| format!("Invalid x86 Linux guest ({e:?})"))?;
        Ok(Self::Hardware(Box::new(hv), Box::new(vm)))
    }

    fn send(&mut self, data: &[u8]) -> usize {
        match self {
            Self::Soft(vm) => {
                let n = data.len().min(makepad_os_arm64_softvm::dev::pl011::PL011_RING_CAP - vm.bus.uart.rx_len());
                vm.bus.uart.push_rx(&data[..n]);
                n
            }
            #[cfg(target_arch = "x86_64")]
            Self::Hardware(_, vm) => vm.push_serial_input(data),
        }
    }

    fn step(&mut self) -> Result<(Vec<u8>, bool), String> {
        match self {
            Self::Soft(vm) => {
                let idle = match vm.run(SLICE_QUANTUM, &AtomicBool::new(false)) {
                    StepOutcome::BudgetExhausted { .. } => false,
                    StepOutcome::WaitingForInterrupt { .. } => {
                        vm.advance_idle_clock(makepad_os_arm64_softvm::dev::timer::IDLE_QUANTUM_TICKS);
                        true
                    }
                    other => return Err(format!("Linux guest stopped ({other:?})")),
                };
                Ok((vm.bus.uart.drain_tx(), idle))
            }
            #[cfg(target_arch = "x86_64")]
            Self::Hardware(hv, vm) => {
                use makepad_os_vmm::machine::VcpuStep;
                let now = (super::BOOT_PAL.get().unwrap().monotonic_ns)();
                let idle = match vm.run_vcpu_once(&mut **hv, 0, now).map_err(|e| format!("VM error ({e:?})"))? {
                    VcpuStep::Continue => false,
                    VcpuStep::Halted { .. } => true,
                    other => return Err(format!("Linux guest stopped ({other:?})")),
                };
                Ok((vm.serial.take_tx(), idle))
            }
        }
    }
}

#[derive(Default)]
struct Console {
    guest: Option<Guest>,
    output: std::vec::IntoIter<u8>,
}

impl Console {
    fn read(&mut self, out: &mut [u8]) -> isize {
        if self.output.len() == 0 {
            let Some(vm) = self.guest.as_mut() else { return CLOSED };
            match vm.step() {
                Ok((bytes, idle)) => {
                    if bytes.is_empty() { return if idle { IDLE } else { 0 }; }
                    self.output = bytes.into_iter();
                }
                Err(e) => {
                    self.guest = None;
                    self.output = format!("\r\n{e}\r\n").into_bytes().into_iter();
                }
            }
        }
        let n = out.len().min(self.output.len());
        out[..n].copy_from_slice(&self.output.as_slice()[..n]);
        self.output.nth(n - 1);
        n as isize
    }
}

thread_local! {
    static CONSOLE: RefCell<Console> = RefCell::new(Console::default());
}

/// Called on the terminal reader thread. No raw guest handle crosses the ABI.
pub(super) extern "C" fn console(op: u32, buf: *mut u8, len: usize) -> isize {
    CONSOLE.with(|slot| {
        let Ok(mut c) = slot.try_borrow_mut() else { return CLOSED };
        match op {
            0 => {
                let message = match Guest::open() {
                    Ok(vm) => {
                        let mode = match &vm {
                            Guest::Soft(_) => "SoftVM   ARM64",
                            #[cfg(target_arch = "x86_64")]
                            Guest::Hardware(..) => "Hardware VM   x86-64",
                        };
                        println!("[linux-console] starting {mode}");
                        c.guest = Some(vm);
                        format!("MakepadOS   /   {mode}\r\n")
                    }
                    Err(e) => {
                        println!("[linux-console] {e}");
                        c.guest = None;
                        format!("{e}\r\n")
                    }
                };
                c.output = message.into_bytes().into_iter();
                0
            }
            3 => { *c = Console::default(); 0 }
            1 | 2 if !buf.is_null() && len != 0 && len <= isize::MAX as usize => {
                // SAFETY: the calling domain lends its exclusive byte buffer for this
                // synchronous call. Neither the VM nor the host retains the slice.
                let bytes = unsafe { std::slice::from_raw_parts_mut(buf, len) };
                if op == 1 { c.guest.as_mut().map_or(CLOSED, |vm| vm.send(bytes) as isize) }
                else { c.read(bytes) }
            }
            _ => CLOSED,
        }
    })
}
