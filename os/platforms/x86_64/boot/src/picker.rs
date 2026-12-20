//! Internal-first boot and wired, physical-presence-only recovery.
use super::{legacy_files, maybe_decompress_block, media::{Disk, Route}, uefi, BootFiles, Handle, Loader, Payload, PAGE};
use alloc::vec::Vec;
use core::ptr::null_mut;
use makepad_os_boot_volume as volume;
use makepad_os_core::{
    abi::{BootArch, FramebufferInfo, NetBootCfg, BOOT_FLAG_ROLLED_BACK, MAX_BOOT_RESERVED, SLOT_A, SLOT_B},
    boot_picker::{owner_key, BootPicker, Failures, Key, Keyboard, Policy, Selection, Startup, Target, CONFIRM_MS},
    hal::HalError, lz4_boot, ota::Sha256,
};

const ARCH: BootArch = BootArch::X86_64;
const STATE_GUID: uefi::Guid = uefi::Guid(0xf075_10f0, 0x24ad, 0x4af9, [0x9a, 0x6a, 0x9c, 0x80, 0x56, 0x4e, 0x5d, 0x31]);
const STATE_NAME: [u16; 16] = super::ucs2("MakepadBootInfo");

/// Boot-services-only variable. Byte zero counts consecutive loader failures.
/// The remaining bytes identify a consumed boot_next in the immutable signed
/// configuration. An unchanged successful boot incurs no NVRAM write.
pub struct Attempt<'l> {
    loader: &'l Loader,
    state: [u8; 33],
    internal: bool,
}

impl<'l> Attempt<'l> {
    pub fn new(loader: &'l Loader) -> Self {
        let mut state = [0; 33];
        // SAFETY: this is the firmware's system table, before ExitBootServices.
        if let Some(rt) = unsafe { loader.st.runtime_services.as_ref() } {
            let mut size = state.len();
            let status = (rt.get_variable)(STATE_NAME.as_ptr(), &STATE_GUID, null_mut(), &mut size, state.as_mut_ptr());
            if uefi::is_error(status) || size != state.len() { state.fill(0); }
        }
        Self { loader, state, internal: false }
    }

    fn set(&mut self, state: [u8; 33]) {
        if self.state == state { return; }
        self.state = state;
        // SAFETY: the variable is accessed only while boot services are live.
        let rt = unsafe { self.loader.st.runtime_services.as_ref() };
        if rt.is_none_or(|rt| uefi::is_error((rt.set_variable)(
            STATE_NAME.as_ptr(), &STATE_GUID, 3, state.len(), state.as_ptr(),
        ))) {
            self.loader.print("[boot] cannot persist internal boot status\n");
        }
    }

    fn consume(&mut self, candidate: &Candidate<'_>) -> Option<&'static str> {
        let next = candidate.kernels.next_picker();
        let digest = if next {
            let mut hash = Sha256::new();
            hash.update(&candidate.layout.disk_guid);
            hash.update(candidate.kernels.config());
            hash.finalize()
        } else { [0; 32] };
        if self.state[1..] == digest { return None; }
        let mut state = self.state;
        state[1..].copy_from_slice(&digest);
        self.set(state);
        next.then_some("picker")
    }

    /// The loader can attest to verification, loading and mapping the kernel.
    /// No EFI runtime mappings are retained by the kernel.
    pub fn loaded(&mut self) {
        if self.internal {
            self.internal = false;
            let mut state = self.state;
            state[0] = 0;
            self.set(state);
        }
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if self.internal {
            let mut state = self.state;
            state[0] = state[0].saturating_add(1);
            self.set(state);
        }
    }
}

struct Candidate<'l> {
    disk: Disk<'l>,
    layout: volume::Layout,
    kernels: volume::Kernels,
}

impl<'l> Candidate<'l> {
    fn probe(mut disk: Disk<'l>) -> Result<Option<Self>, HalError> {
        let Some(layout) = volume::probe(&mut disk, ARCH)? else { return Ok(None) };
        let kernels = layout.kernels(&mut disk)?;
        Ok(Some(Self { disk, layout, kernels }))
    }

    fn payload(&self, l: &Loader, file: &volume::File) -> Result<Payload, &'static str> {
        if file.len() == 0 || file.len() > isize::MAX as u64 { return Err("invalid image file length"); }
        let len = file.len() as usize;
        let block = l.alloc(len.div_ceil(PAGE as usize), None)?;
        // SAFETY: fresh loader pages, large enough for the entire verified file.
        let dst = unsafe { core::slice::from_raw_parts_mut(block.base as *mut u8, len) };
        let mut disk = self.disk;
        if file.read(&mut disk, dst).is_err() {
            l.free(block);
            return Err("cannot read MAKEPADOS file");
        }
        Ok((block, len))
    }

    fn check_home(&self, l: &Loader) -> Result<(), &'static str> {
        l.print("[rescue] checking home.mpfs (read-only)\n");
        let home = self.layout.home.device(self.disk).map_err(|_| "invalid home.mpfs extents")?;
        let report = fs_mpfs::fsck::check(&mut fs_exfat::image::MpfsDevice(home), true);
        if !report.clean() { return Err("home.mpfs failed fsck"); }
        l.print("[rescue] home.mpfs passed fsck\n");
        Ok(())
    }

    fn load(&self, l: &'l Loader, kernel: &[u8], slot: u8, flags: u32) -> Result<BootFiles<'l>, &'static str> {
        // Copy exactly the bytes approved by BootPicker, even for removable media.
        let mut files = BootFiles {
            loader: l, elf: copy_bytes(l, kernel)?, slot, flags,
            jit: None, data: [None; MAX_BOOT_RESERVED - 2], net: NetBootCfg::ABSENT,
        };
        let (jit, size) = self.payload(l, &self.layout.jit)?;
        // SAFETY: payload returned a live block of at least size bytes.
        if !lz4_boot::is_mkplz4(unsafe { core::slice::from_raw_parts(jit.base as *const u8, size) }) {
            l.free(jit);
            return Err("missing MKPLZ401 header on MAKEPADOS JIT");
        }
        files.jit = Some(maybe_decompress_block(l, jit, size, "makepad-jit", isize::MAX as u64, true, None)?);
        files.data[0] = Some(self.payload(l, &self.layout.cache)?);
        files.data[1] = Some(self.payload(l, &self.layout.home)?);
        for (index, asset) in self.layout.assets.iter().enumerate() {
            if let Some(file) = asset {
                files.data[index + 2] = Some(self.payload(l, file)?);
            }
        }
        files.data[5] = Some(copy_bytes(l, self.layout.app.as_bytes())?);
        Ok(files)
    }
}

fn copy_bytes(l: &Loader, bytes: &[u8]) -> Result<Payload, &'static str> {
    let block = l.alloc(bytes.len().div_ceil(PAGE as usize), None)?;
    // SAFETY: the source cannot overlap these fresh loader pages.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), block.base as *mut u8, bytes.len()) };
    Ok((block, bytes.len()))
}

pub fn select<'l>(l: &'l Loader, fb: &FramebufferInfo, attempt: &mut Attempt<'l>) -> Result<Option<BootFiles<'l>>, &'static str> {
    let inputs = keyboards(l);
    let mut trigger = opening_key(l, &inputs);
    let mut legacy = false;
    let fixed = l.internal_disk();
    let internal = fixed.and_then(|disk| match Candidate::probe(disk) {
        Ok(Some(c)) => Some(c),
        Ok(None) => { legacy = true; None }
        Err(_) => {
            l.print("[boot] invalid MAKEPADOS volume\n");
            None
        }
    });
    if trigger.is_none() { trigger = opening_key(l, &inputs); }
    let slots = internal.as_ref().map_or([None; 2], |c| c.kernels.slots());
    let mut next = internal.as_ref().and_then(|c| attempt.consume(c));
    // A zero key is small-order and fails strict Ed25519 verification. An
    // unprovisioned loader can still offer physically confirmed USB recovery.
    let policy = Policy { arch: ARCH, owner_pk: owner_key().unwrap_or_default() };
    let failures = Failures { slot_a: attempt.state[0], slot_b_failed: false };
    let mut usb = Vec::new();
    let choice = match BootPicker::start(policy, slots, failures, &mut next, trigger.as_ref().map(|(k, r)| (*k, r))) {
        Startup::Automatic(choice) => choice,
        Startup::Unavailable => {
            attempt.internal = true;
            // Legacy ESP digests provide integrity only. An enrolled loader
            // must not downgrade when the signed volume disappears.
            if legacy && option_env!("MAKEPAD_OWNER_PK").is_none() {
                return legacy_files(l).map(Some);
            }
            return Err("no verified internal kernel (Esc or F12 for Boot Picker)");
        }
        Startup::Picker(mut menu) => {
            // The first possible read of any USB storage is inside this arm.
            for disk in l.usb_disks() {
                if let Ok(Some(c)) = Candidate::probe(disk) {
                    if c.kernels.slots()[0].is_some() { usb.push(c); }
                }
            }
            for c in &usb {
                if let Some(image) = c.kernels.slots()[0] { menu.add_usb("MAKEPADOS", image); }
            }
            run_menu(l, fb, &inputs, &mut menu)?
        }
    };
    let Selection::Boot { target, kernel, boot_flags, .. } = choice else {
        internal.as_ref().ok_or("no internal home.mpfs for Rescue")?.check_home(l)?;
        return Ok(None);
    };
    if let Target::Usb(index) = target {
        return usb[index].load(l, kernel, SLOT_A, boot_flags).map(Some);
    }
    attempt.internal = true;
    let (slot, flags) = if target == Target::SlotB { (SLOT_B, BOOT_FLAG_ROLLED_BACK) } else { (SLOT_A, 0) };
    internal.as_ref().ok_or("missing internal image")?.load(l, kernel, slot, flags).map(Some)
}

/// Only individual physical keyboard handles. ConsoleIn may also aggregate
/// network and serial consoles, which cannot authorize recovery.
fn keyboards(l: &Loader) -> Vec<(Handle, Keyboard)> {
    let mut inputs = Vec::new();
    for h in l.handles(&uefi::INPUT_EX_GUID) {
        let keyboard = match l.route(h) {
            Some(Route::Keyboard) => Keyboard::BuiltIn,
            Some(Route::Usb) if usb_keyboard(l, h).is_some() => Keyboard::Wired(inputs.len() as u32),
            _ => continue,
        };
        inputs.push((h, keyboard));
    }
    inputs
}

fn read_key(l: &Loader, h: Handle) -> Option<uefi::KeyData> {
    let input = l.protocol::<uefi::InputEx>(h, &uefi::INPUT_EX_GUID)?;
    let mut key = uefi::KeyData::default();
    // SAFETY: HandleProtocol returned this per-keyboard text input interface.
    (unsafe { ((*input).read)(input, &mut key) } == 0).then_some(key)
}

fn opening_key(l: &Loader, inputs: &[(Handle, Keyboard)]) -> Option<(Keyboard, [u8; 8])> {
    for &(h, source) in inputs {
        if matches!(source, Keyboard::Wired(_)) {
            if let Some(report) = usb_report(l, h) {
                if source.opens_picker_for(ARCH, &report) { return Some((source, report)); }
                continue;
            }
        }
        // UEFI scan codes (Appendix B) mapped to HID usages for BootPicker.
        if let Some(key) = read_key(l, h) {
            let usage = match key.scan {
                0x17 => 0x29, // Esc
                0x16 => 0x45, // F12
                _ => continue,
            };
            return Some((source, [0, 0, usage, 0, 0, 0, 0, 0]));
        }
    }
    None
}

fn usb_keyboard(l: &Loader, h: Handle) -> Option<(*mut uefi::UsbIo, u8)> {
    let io = l.protocol::<uefi::UsbIo>(h, &uefi::USB_IO_GUID)?;
    let mut desc = [0; 9];
    // SAFETY: GetInterfaceDescriptor writes the nine-byte USB interface descriptor.
    let ok = unsafe { ((*io).interface)(io, &mut desc) } == 0;
    (ok && desc[5..8] == [3, 1, 1]).then_some((io, desc[2]))
}

/// SimpleTextInputEx reports presses and typematic repeats, never releases.
/// Only the physical device's current boot-protocol input report can prove
/// that Enter is still down. Any loss of state cancels the hold.
fn usb_report(l: &Loader, h: Handle) -> Option<[u8; 8]> {
    let (io, index) = usb_keyboard(l, h)?;
    let get = |request, value_hi, dst: &mut [u8]| {
        let setup = [0xa1, request, 0, value_hi, index, 0, dst.len() as u8, 0];
        let mut result = 0;
        // SAFETY: synchronous EfiUsbDataIn with exact request and buffer lengths.
        let status = unsafe { ((*io).control)(io, &setup, 0, 100, dst.as_mut_ptr(), dst.len(), &mut result) };
        status == 0 && result == 0
    };
    let mut protocol = [0xff];
    let mut report = [0xff; 8];
    // HID GET_PROTOCOL: Boot, then GET_REPORT: Input.
    (get(3, 0, &mut protocol) && protocol == [0] && get(1, 1, &mut report)).then_some(report)
}

fn enter_down(l: &Loader, h: Handle) -> bool {
    let Some(report) = usb_report(l, h) else { return false };
    report[0..2] == [0, 0]
        && report[2..].contains(&0x28)
        && report[2..].iter().all(|&key| matches!(key, 0 | 0x28))
}

fn render(menu: &BootPicker<'_>, fb: &FramebufferInfo) -> Result<(), &'static str> {
    if fb.present == 0 || fb.phys_base == 0 || fb.phys_base % 4 != 0 || fb.size > isize::MAX as u64 {
        return Err("Boot Picker needs a framebuffer");
    }
    // SAFETY: the firmware's current linear GOP framebuffer is identity-mapped
    // and exclusively drawn by the picker for the duration of this call.
    let pixels = unsafe { core::slice::from_raw_parts_mut(fb.phys_base as *mut u32, fb.size as usize / 4) };
    menu.render(pixels, fb).then_some(()).ok_or("unsupported Boot Picker display mode")
}

fn run_menu<'a>(l: &Loader, fb: &FramebufferInfo, inputs: &[(Handle, Keyboard)], menu: &mut BootPicker<'a>) -> Result<Selection<'a>, &'static str> {
    let mut live = Vec::new();
    let mut events = Vec::new();
    for &(h, source) in inputs {
        if let Some(input) = l.protocol::<uefi::InputEx>(h, &uefi::INPUT_EX_GUID) {
            // SAFETY: reset the input queue to discard events from before the menu.
            if unsafe { ((*input).reset)(input, 0) } == 0 {
                live.push((h, source));
                events.push(unsafe { (*input).wait_for_key });
            }
        }
    }
    if live.is_empty() { return Err("Boot Picker needs a local wired keyboard"); }
    render(menu, fb)?;
    const STEP_MS: u64 = 20;
    loop {
        let mut index = 0;
        if (l.bs.wait_for_event)(events.len(), events.as_ptr(), &mut index) != 0 {
            return Err("Boot Picker keyboard disconnected");
        }
        let (h, source) = live[index];
        let Some(data) = read_key(l, h) else { continue };
        let key = match (data.scan, data.unicode) {
            (1, _) => Key::Up,
            (2, _) => Key::Down,
            (0, 13) => Key::Enter,
            _ => continue,
        };
        if let Some(choice) = menu.input(source, key, 0) { return Ok(choice); }
        render(menu, fb)?;
        if key == Key::Enter {
            if matches!(source, Keyboard::Wired(_)) && enter_down(l, h) {
                let mut held = 0;
                while held < CONFIRM_MS {
                    if (l.bs.stall)(STEP_MS as usize * 1000) != 0 || !enter_down(l, h) { break; }
                    held += STEP_MS;
                    if let Some(choice) = menu.input(source, Key::EnterHeld, held) { return Ok(choice); }
                }
            }
            let _ = menu.input(source, Key::Release, 0);
            render(menu, fb)?;
        }
    }
}
