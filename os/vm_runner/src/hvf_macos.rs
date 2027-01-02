//! Apple Silicon Hypervisor.framework backend. The Arm traps, PSCI and the interrupt
//! controller are `makepad_os_vmm::arm64`'s, shared with the MakepadOS hypervisor's VMM.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use native::Hvf;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod native {
    use crate::{devices::DeviceBus, BootState, HostRam, VmBackend};
    use makepad_os_core::arm64::SCTLR_EL1_MMU_OFF;
    use makepad_os_core::hv::vcpu_mpidr;
    use makepad_os_vmm::arm64::{self as arm, psci, Effect, Gic, Mmio, Psci};
    use makepad_os_vmm::RamBacking;
    use std::ffi::{c_char, c_void};
    use std::mem::MaybeUninit;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::thread;
    use std::time::Duration;

    type Cf = *const c_void;

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        fn SecTaskCreateFromSelf(allocator: Cf) -> Cf;
        fn SecTaskCopyValueForEntitlement(task: Cf, key: Cf, error: *mut Cf) -> Cf;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(allocator: Cf, text: *const c_char, encoding: u32) -> Cf;
        fn CFEqual(left: Cf, right: Cf) -> u8;
        fn CFRelease(object: Cf);
        static kCFBooleanTrue: Cf;
    }

    fn check_entitlement() -> Result<(), String> {
        // SAFETY: null selects the default allocator. Both inputs to Copy and Equal
        // are live CF objects. Balance each non-null Create/Copy result once.
        let granted = unsafe {
            let task = SecTaskCreateFromSelf(ptr::null());
            let key = CFStringCreateWithCString(ptr::null(), c"com.apple.security.hypervisor".as_ptr(), 0x0800_0100);
            let value = if key.is_null() || task.is_null() {
                ptr::null()
            } else {
                SecTaskCopyValueForEntitlement(task, key, ptr::null_mut())
            };
            let ok = !value.is_null() && CFEqual(value, kCFBooleanTrue) != 0;
            for object in [value, key, task] {
                if !object.is_null() { CFRelease(object); }
            }
            ok
        };
        if granted { return Ok(()); }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe = exe.to_string_lossy().replace('\'', "'\\''");
        Err(format!("Missing com.apple.security.hypervisor. To ad-hoc sign a development copy, run\n\
            ent=$(mktemp) && printf '%s\\n' '<plist version=\"1.0\"><dict><key>com.apple.security.hypervisor</key><true/></dict></plist>' >\"$ent\" && \
            codesign --force --sign - --entitlements \"$ent\" '{exe}' && rm -f \"$ent\""))
    }

    // Hypervisor.framework arm64 ABI (hv_vcpu_types.h, hv_vcpu.h, hv_vm.h).
    #[repr(C)]
    struct Exception {
        syndrome: u64,
        _va: MaybeUninit<u64>,
        ipa: MaybeUninit<u64>,
    }

    #[repr(C)]
    struct Exit {
        reason: u32,
        exception: MaybeUninit<Exception>,
    }

    const _: () = assert!(size_of::<Exit>() == 32 && std::mem::offset_of!(Exit, exception) == 8);
    const PC: u32 = 31;
    const CPSR: u32 = 34;
    const MPIDR_EL1: u32 = 0xc005;
    const SCTLR_EL1: u32 = 0xc080;
    const CNTV_CTL_EL0: u32 = 0xdf19;
    const CNTV_CVAL_EL0: u32 = 0xdf1a;

    #[link(name = "Hypervisor", kind = "framework")]
    extern "C" {
        fn hv_vm_get_max_vcpu_count(count: *mut u32) -> i32;
        fn hv_vm_create(config: *const c_void) -> i32;
        fn hv_vm_destroy() -> i32;
        fn hv_vm_map(addr: *mut c_void, gpa: u64, size: usize, flags: u64) -> i32;
        fn hv_vcpu_create(id: *mut u64, exit: *mut *mut Exit, config: *const c_void) -> i32;
        fn hv_vcpu_destroy(id: u64) -> i32;
        fn hv_vcpu_run(id: u64) -> i32;
        fn hv_vcpu_set_reg(id: u64, reg: u32, value: u64) -> i32;
        fn hv_vcpu_get_reg(id: u64, reg: u32, value: *mut u64) -> i32;
        fn hv_vcpu_set_sys_reg(id: u64, reg: u32, value: u64) -> i32;
        fn hv_vcpu_get_sys_reg(id: u64, reg: u32, value: *mut u64) -> i32;
        fn hv_vcpu_set_pending_interrupt(id: u64, kind: u32, pending: bool) -> i32;
        fn hv_vcpu_set_vtimer_mask(id: u64, masked: bool) -> i32;
        fn hv_vcpu_get_vtimer_offset(id: u64, offset: *mut u64) -> i32;
        fn hv_vcpus_exit(ids: *mut u64, count: u32) -> i32;
    }

    #[repr(C)]
    #[derive(Default)]
    struct Timebase { numer: u32, denom: u32 }

    extern "C" {
        fn mach_absolute_time() -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }

    fn check(result: i32, operation: &str) -> Result<(), String> {
        if result == 0 { Ok(()) } else { Err(format!("{operation} failed ({result:#x})")) }
    }

    #[derive(Default)]
    struct Slot {
        owner: Option<thread::Thread>,
        start: Option<(u64, u64)>,
        handle: Option<u64>,
    }

    impl Slot {
        fn power(&self) -> psci::Power {
            if self.handle.is_some() {
                psci::Power::On
            } else if self.start.is_some() {
                psci::Power::OnPending
            } else {
                psci::Power::Off
            }
        }
    }

    /// The vCPU's thread owns its exit record and every register operation.
    /// Other threads can only interrupt it while holding the slot lock.
    struct Cpu<'a> {
        handle: u64,
        exit: *mut Exit,
        slot: &'a Mutex<Slot>,
    }

    impl Drop for Cpu<'_> {
        fn drop(&mut self) {
            let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.handle = None;
            // SAFETY: this is the creating thread, after run returned and any kick completed.
            let rc = unsafe { hv_vcpu_destroy(self.handle) };
            if rc != 0 { eprintln!("hv_vcpu_destroy failed ({rc:#x})"); }
        }
    }

    impl<'a> Cpu<'a> {
        fn start(slot: &'a Mutex<Slot>, id: usize, pc: u64, arg: u64) -> Result<Self, String> {
            let mut handle = 0;
            let mut exit = ptr::null_mut();
            // SAFETY: writable outputs of the declared ABI types, null selects default config.
            check(unsafe { hv_vcpu_create(&mut handle, &mut exit, ptr::null()) }, "hv_vcpu_create")?;
            let cpu = Self { handle, exit, slot };
            if exit.is_null() { return Err("HVF returned an empty exit record".into()); }
            {
                let mut state = slot.lock().unwrap();
                state.handle = Some(handle);
                state.start = None;
            }
            // SAFETY: live, stopped vCPU on its owning thread. The Arm kernel
            // installs its own stack and tables from EL1h with DAIF masked.
            unsafe {
                check(hv_vcpu_set_sys_reg(handle, MPIDR_EL1, vcpu_mpidr(id as u32)), "set MPIDR_EL1")?;
                check(hv_vcpu_set_sys_reg(handle, SCTLR_EL1, SCTLR_EL1_MMU_OFF), "set SCTLR_EL1")?;
            }
            cpu.set(CPSR, 0x3c5)?;
            cpu.set(PC, pc)?;
            cpu.set(0, arg)?;
            Ok(cpu)
        }

        fn get(&self, reg: u32) -> Result<u64, String> {
            let mut value = 0;
            // SAFETY: owner thread, live vCPU, valid register and writable output.
            check(unsafe { hv_vcpu_get_reg(self.handle, reg, &mut value) }, "hv_vcpu_get_reg")?;
            Ok(value)
        }

        fn set(&self, reg: u32, value: u64) -> Result<(), String> {
            // SAFETY: owner thread, live vCPU and a valid general register, PC or CPSR.
            check(unsafe { hv_vcpu_set_reg(self.handle, reg, value) }, "hv_vcpu_set_reg")
        }

        fn advance(&self) -> Result<(), String> {
            self.set(PC, self.get(PC)?.wrapping_add(4))
        }

        fn wait_for_irq(&self, timebase: &Timebase) -> Result<(), String> {
            let (mut ctl, mut compare, mut offset) = (0, 0, 0);
            // SAFETY: owner reads a live vCPU's virtual timer into u64 outputs.
            // HVF defines CNTVCT_EL0 as mach_absolute_time() minus this offset.
            let now = unsafe {
                check(hv_vcpu_get_sys_reg(self.handle, CNTV_CTL_EL0, &mut ctl), "read CNTV_CTL_EL0")?;
                check(hv_vcpu_get_sys_reg(self.handle, CNTV_CVAL_EL0, &mut compare), "read CNTV_CVAL_EL0")?;
                check(hv_vcpu_get_vtimer_offset(self.handle, &mut offset), "get timer offset")?;
                mach_absolute_time().wrapping_sub(offset)
            };
            if ctl & 3 != 1 {
                thread::park();
            } else if compare > now {
                let ns = u128::from(compare - now) * u128::from(timebase.numer) / u128::from(timebase.denom);
                thread::park_timeout(Duration::from_nanos(ns.min(u64::MAX as u128) as u64));
            }
            Ok(())
        }
    }

    pub struct Hvf {
        ram: Vec<(u64, HostRam)>,
        slots: Vec<Mutex<Slot>>,
        stopped: AtomicBool,
        gic: Mutex<Gic>,
        timebase: Timebase,
    }

    impl Drop for Hvf {
        fn drop(&mut self) {
            // SAFETY: each vCPU borrows self for its entire life and therefore
            // has been destroyed. All retained mappings still have their RAM.
            let rc = unsafe { hv_vm_destroy() };
            if rc != 0 {
                eprintln!("hv_vm_destroy failed ({rc:#x}), retaining mapped memory");
                std::mem::forget(std::mem::take(&mut self.ram));
            }
        }
    }

    impl Hvf {
        pub fn new(cpus: u32) -> Result<Self, String> {
            check_entitlement()?;
            let mut max = 0;
            let mut timebase = Timebase::default();
            // SAFETY: both outputs have the correct size and alignment.
            unsafe {
                check(hv_vm_get_max_vcpu_count(&mut max), "hv_vm_get_max_vcpu_count")?;
                check(mach_timebase_info(&mut timebase), "mach_timebase_info")?;
            }
            if !(1..=max).contains(&cpus) { return Err(format!("HVF requires 1..={max} vCPUs")); }
            // SAFETY: null selects the default VM. Only a successful create
            // takes responsibility for the process-wide HVF instance.
            check(unsafe { hv_vm_create(ptr::null()) }, "hv_vm_create")?;
            Ok(Self {
                ram: Vec::new(), slots: (0..cpus).map(|_| Mutex::new(Slot::default())).collect(),
                stopped: AtomicBool::new(false), gic: Mutex::new(Gic::new(cpus as usize, crate::GICD, crate::GICR)), timebase,
            })
        }

        fn cpu_on(&self, target: u64, pc: u64, context: u64) -> i64 {
            let Some(slot) = arm::cpu_index(target).and_then(|id| self.slots.get(id)) else { return psci::INVALID_PARAMETERS };
            let entry_ok = pc & 3 == 0 && self.ram.iter().any(|(base, ram)| *base != crate::FB_PHYS && pc.wrapping_sub(*base) < ram.len() as u64);
            let mut slot = slot.lock().unwrap();
            let result = slot.power().cpu_on(entry_ok);
            if result == 0 {
                slot.start = Some((pc, context));
                if let Some(thread) = &slot.owner { thread.unpark(); }
            }
            result
        }

        fn affinity(&self, target: u64) -> i64 {
            let Some(slot) = arm::cpu_index(target).and_then(|id| self.slots.get(id)) else { return psci::INVALID_PARAMETERS };
            let power = slot.lock().unwrap().power();
            power.affinity_info()
        }

        fn mmio(&self, bus: &Mutex<DeviceBus>, ipa: u64, size: usize, write: Option<u64>) -> Result<u64, String> {
            if let Some(value) = self.gic.lock().unwrap().mmio(ipa, size, write) {
                return Ok(value);
            }
            let mut bus = bus.lock().unwrap();
            let value = bus.access(ipa, size, write)?;
            let irqs = bus.take_irqs();
            drop(bus);
            crate::deliver_irqs(self, irqs)?;
            Ok(value)
        }

        fn run_online(&self, id: usize, cpu: &Cpu<'_>, bus: &Mutex<DeviceBus>) -> Result<(), String> {
            let mut line = false;
            while !self.stopped.load(Ordering::Acquire) {
                let pending = self.gic.lock().unwrap().pending(id).is_some();
                // The line falls with every `hv_vcpu_run`, whether or not the guest took it.
                if line || pending {
                    // SAFETY: owner sets the virtual IRQ line (type 0) between guest entries.
                    check(unsafe { hv_vcpu_set_pending_interrupt(cpu.handle, 0, pending) }, "inject IRQ")?;
                    line = pending;
                }
                // SAFETY: only the creating thread runs this live vCPU.
                check(unsafe { hv_vcpu_run(cpu.handle) }, "hv_vcpu_run")?;
                // SAFETY: HVF owns this non-null record until destroy. A successful
                // run initializes reason, and the next run cannot overlap this read.
                let exit = unsafe { &*cpu.exit };
                match exit.reason {
                    0 => continue, // kicked from another thread
                    1 => {}
                    2 => {
                        self.gic.lock().unwrap().timer(id);
                        continue;
                    }
                    reason => return Err(format!("unknown HVF exit {reason}")),
                }
                // SAFETY: reason == HV_EXIT_REASON_EXCEPTION initializes the exception record.
                let ex = unsafe { exit.exception.assume_init_ref() };
                let esr = ex.syndrome;
                let ec = esr >> 26 & 63;
                if let Some(access) = Mmio::decode(esr) {
                    let write = if access.write {
                        Some(if access.rt == 31 { 0 } else { access.transfer(cpu.get(access.rt)?) })
                    } else { None };
                    // SAFETY: this is a scalar data abort with a valid fault address.
                    let ipa = unsafe { ex.ipa.assume_init() };
                    let value = self.mmio(bus, ipa, access.size, write)?;
                    if !access.write && access.rt != 31 { cpu.set(access.rt, access.transfer(value))?; }
                } else if ec == 0x18 {
                    let rt = (esr >> 5 & 31) as u32;
                    let read = esr & 1 != 0;
                    let value = if rt != 31 && !read { cpu.get(rt)? } else { 0 };
                    let mut gic = self.gic.lock().unwrap();
                    match gic.sysreg(id, esr, value) {
                        Some(Effect::Value(value)) => {
                            if read && rt != 31 { cpu.set(rt, value)?; }
                        }
                        Some(Effect::TimerEoi) => {
                            // SAFETY: HVF masked this vCPU's timer at activation.
                            // The guest has now acknowledged and deactivated it.
                            check(unsafe { hv_vcpu_set_vtimer_mask(cpu.handle, false) }, "unmask CNTV")?;
                        }
                        Some(Effect::SendSgi(request)) => gic.sgi(id, request, |dest| {
                            if dest != id { self.kick_vcpu(dest as u32); }
                        }),
                        None => return Err(format!("unsupported EL1 system register trap ESR={esr:#x}")),
                    }
                } else if ec == 0x16 || ec == 0x17 {
                    let args = [cpu.get(0)?, cpu.get(1)?, cpu.get(2)?, cpu.get(3)?];
                    let (call, advance) = arm::psci(esr, args).ok_or("invalid PSCI trap")?;
                    let rc = match call {
                        Psci::Return(value) => value,
                        Psci::CpuOn { target, pc, context } => self.cpu_on(target, pc, context) as u64,
                        Psci::Affinity(target) => self.affinity(target) as u64,
                        Psci::CpuOff => {
                            self.gic.lock().unwrap().power_off(id);
                            return Ok(());
                        }
                        Psci::Off | Psci::Reset => {
                            self.stop();
                            return Ok(());
                        }
                    };
                    cpu.set(0, rc)?;
                    if !advance { continue; }
                } else if ec == 1 {
                    if esr & 1 != 0 {
                        thread::yield_now(); // WFE may be paired with an untrapped SEV.
                    } else if self.gic.lock().unwrap().pending(id).is_none() {
                        cpu.wait_for_irq(&self.timebase)?;
                    }
                } else {
                    return Err(format!("unexpected HVF exception ESR={esr:#x} PC={:#x}", cpu.get(PC)?));
                }
                cpu.advance()?;
            }
            Ok(())
        }
    }

    impl VmBackend for Hvf {
        fn map_ram(&mut self, gpa: u64, len: usize) -> Result<Box<dyn RamBacking>, String> {
            if gpa % 16384 != 0 || gpa.checked_add(len as u64).is_none() {
                return Err("invalid HVF guest address".into());
            }
            let ram = HostRam::new(len)?;
            let flags = if gpa == crate::FB_PHYS { 3 } else { 7 };
            // SAFETY: HostRam owns len zeroed bytes, aligned and sized to 16 KiB.
            // Retain a clone until hv_vm_destroy even if the device bus drops first.
            check(unsafe { hv_vm_map(ram.ptr().cast(), gpa, len, flags) }, "hv_vm_map")?;
            self.ram.push((gpa, ram.clone()));
            Ok(Box::new(ram))
        }

        fn create_vcpu(&self, id: u32, boot: BootState) -> Result<(), String> {
            let mut slot = self.slots.get(id as usize).ok_or("invalid vCPU")?.lock().unwrap();
            if slot.owner.is_some() { return Err("duplicate vCPU".into()); }
            slot.owner = Some(thread::current());
            // CPU_ON may already have set a secondary's entry and context.
            if id == 0 { slot.start = Some((boot.entry, boot.arg)); }
            Ok(())
        }

        fn run_vcpu(&self, id: u32, bus: &Mutex<DeviceBus>) -> Result<(), String> {
            let slot = self.slots.get(id as usize).ok_or("invalid vCPU")?;
            if slot.lock().unwrap().owner.as_ref().map(thread::Thread::id) != Some(thread::current().id()) {
                return Err("HVF vCPU must run on its owner thread".into());
            }
            while !self.stopped.load(Ordering::Acquire) {
                let start = slot.lock().unwrap().start;
                if let Some((pc, arg)) = start {
                    // Every PSCI power cycle starts with fresh architectural state.
                    let cpu = Cpu::start(slot, id as usize, pc, arg)?;
                    self.run_online(id as usize, &cpu, bus)?;
                } else {
                    thread::park();
                }
            }
            Ok(())
        }

        fn pulse_irq(&self, irq: u32) -> Result<(), String> {
            let dest = self.gic.lock().unwrap().pulse(irq);
            if let Some(dest) = dest { self.kick_vcpu(dest as u32); }
            Ok(())
        }

        fn kick_vcpu(&self, id: u32) {
            let Some(slot) = self.slots.get(id as usize) else { return };
            let slot = slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(thread) = &slot.owner { thread.unpark(); }
            if let Some(mut handle) = slot.handle {
                // SAFETY: the lock keeps this one vCPU handle live during the
                // cross-thread kick. HVF also latches a kick before guest entry.
                let rc = unsafe { hv_vcpus_exit(&mut handle, 1) };
                if rc != 0 { eprintln!("hv_vcpus_exit failed ({rc:#x})"); }
            }
        }

        fn stop(&self) {
            self.stopped.store(true, Ordering::Release);
            for id in 0..self.slots.len() { self.kick_vcpu(id as u32); }
        }
    }

    #[test]
    fn hvf_boot_smoke() {
        use crate::{image_loader::BootImage, VmRunConfig, VmSession};
        use makepad_os_core::arm64::{branch_to, ImageHeader, IMAGE_FLAGS_4K_ANYWHERE};

        if let Err(message) = check_entitlement() {
            assert!(message.contains("com.apple.security.hypervisor"));
            assert!(message.contains("codesign --force --sign - --entitlements"));
            assert!(std::env::var_os("MAKEPAD_REQUIRE_HVF").is_none(), "{message}");
            eprintln!("Verified signing guidance. The test binary lacks the HVF entitlement.");
            return;
        }

        // The BSP enables virtual timer PPI 27. With IRQs masked it can
        // inspect the interrupt number directly after WFI, without vectors.
        // 'O' depends on both the INTID and PSCI version. The secondary
        // writes its CPU_ON context ('K') and powers off both CPUs.
        let code: &[u32] = &[
            0xd538_cca3,                      // mrs x3, ICC_SRE_EL1
            0xd2a1_0001, 0x5280_0242,         // GICD, enable affinity routing and Group 1
            0xb900_0022, 0xd2a1_0161,         // str w2,[x1] / mov x1,#0x080b0000 (GICR SGI)
            0x52a1_0002, 0xb900_8022,         // mov w2,#1<<27 / str w2,[x1,#0x80]
            0xb901_0022, 0x5280_1e02,         // str w2,[x1,#0x100] / mov w2,#0xf0
            0xd518_4602, 0x5280_0022,         // msr ICC_PMR_EL1,x2 / mov w2,#1
            0xd518_cce2, 0xd29f_e003,         // msr ICC_IGRPEN1_EL1,x2 / mov x3,#0xff00
            0xd51b_e303, 0xd51b_e322,         // msr CNTV_TVAL_EL0,x3 / msr CNTV_CTL_EL0,x2
            0xd503_3fdf, 0xd503_207f,         // isb / wfi
            0xd538_cc03, 0xd51b_e33f,         // mrs x3,ICC_IAR1_EL1 / disable timer
            0xd518_cc23, 0xaa03_03f3,         // msr ICC_EOIR1_EL1,x3 / mov x19,x3
            0x52b0_8000, 0xd400_0002,         // PSCI_VERSION via hvc #0
            0x5310_7c00, 0x0b13_0000,         // lsr w0,w0,#16 / add w0,w0,w19
            0x1100_cc02,                      // add w2,w0,#51
            0xd2a1_2001, 0x3900_0022,         // mov x1, #0x09000000 / strb w2, [x1]
            0x5280_0060, 0x72b8_8000,         // mov w0, #3 / movk w0, #0xc400, lsl #16
            0x5280_0021, 0x1000_00a2,         // mov w1, #1 / adr x2, secondary
            0x5280_0963, 0xd400_0002,         // mov w3, #'K' / hvc #0
            0xd503_207f, 0x17ff_ffff,         // wfi / b .-4
            0xd2a1_2001, 0x3900_0020,         // secondary: mov x1, #0x09000000 / strb w0, [x1]
            0x5280_0100, 0x72b0_8000,         // mov w0, #8 / movk w0, #0x8400, lsl #16
            0xd400_0002, 0xd420_0000,         // hvc #0 / brk #0 if SYSTEM_OFF returned
        ];
        let mut kernel = ImageHeader {
            code0: branch_to(64), text_offset: 0, image_size: 4096, flags: IMAGE_FLAGS_4K_ANYWHERE,
        }.encode().to_vec();
        kernel.extend(code.iter().copied().flat_map(u32::to_le_bytes));
        let image = BootImage::new(kernel);
        let config = VmRunConfig { cpus: 2, mem_mb: 8, headless: true, timeout_secs: 1, ..VmRunConfig::default() };
        let hvf = Hvf::new(config.cpus).unwrap();
        let session = VmSession::with_backend(config, image, hvf).unwrap();
        let serial = session.serial.clone();
        session.wait().unwrap();
        assert_eq!(serial.bytes(), b"OK");
        if let Some(kernel) = std::env::var_os("MAKEPAD_VM_VIRT_KERNEL") {
            let config = VmRunConfig { cpus: 2, mem_mb: 256, headless: true, timeout_secs: 5, ..VmRunConfig::default() };
            let disk = crate::tests::Temp::new("hvf-blk", &[0; 4096]);
            let session = VmSession::direct(config, std::path::Path::new(&kernel), Some(&disk.0), None).unwrap();
            let serial = session.serial.clone();
            let result = session.wait();
            let log = String::from_utf8_lossy(&serial.bytes()).into_owned();
            eprintln!("{log}");
            result.unwrap();
            assert!(log.contains("[virtio-blk] 8 sectors, IRQ 37"));
            assert!(log.contains("[virtio-net] MAC"));
            assert!(log.contains("[virtio-input] event queue ready, IRQ 39"));
            assert!(log.contains("[smp] 2 CPUs online"));
            assert!(log.contains("[virt] kernel boot complete, no JIT initrd"));
        }
    }
}
