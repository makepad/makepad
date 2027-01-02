//! Internal boot policy and early framebuffer menu. The loader supplies the pinned
//! owner key, the keyboard transport, and persistent failure counts. USB discovery
//! starts only after `start` returns a picker. Jump using the returned bytes so a
//! removable device cannot substitute a different kernel after verification.
#![forbid(unsafe_code)]

use alloc::{format, string::String, vec::Vec};
use crate::abi::{BootArch, FramebufferInfo, PixelFormat, BOOT_FLAG_EXTERNAL_MEDIA, BOOT_FLAG_UNSIGNED_BOOT};
use crate::boot_splash::{pack_pixel, COLOR_BG, COLOR_FILL_RIGHT, COLOR_LOGO, COLOR_TEXT_ERR, COLOR_TEXT_FG, COLOR_TRACK_BG};
use crate::font8x16::{glyph, GLYPH_HEIGHT, GLYPH_WIDTH};
use crate::{ed25519::verify_boot_signature, kernel_verify};

pub const CONFIRM_MS: u64 = 2000;

/// Enrolled when building the trusted loader, independent of all candidate disks.
pub fn owner_key() -> Option<[u8; 32]> {
    const fn digit(c: u8) -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => panic!("MAKEPAD_OWNER_PK must be hexadecimal"),
        }
    }
    // A provisioning error must never silently select the unenrolled boot path.
    const PIN: Option<[u8; 32]> = match option_env!("MAKEPAD_OWNER_PK") {
        None => None,
        Some(hex) => {
            let bytes = hex.as_bytes();
            assert!(bytes.len() == 64, "MAKEPAD_OWNER_PK must contain 64 hex digits");
            let mut key = [0; 32];
            let mut i = 0;
            while i < 32 {
                key[i] = digit(bytes[2*i]) << 4 | digit(bytes[2*i+1]);
                i += 1;
            }
            Some(key)
        }
    };
    PIN
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keyboard {
    BuiltIn,
    Wired(u32), // stable connection ID
    Other,
}

impl Keyboard {
    /// USB boot-protocol report. Firmware keys map to the corresponding HID usages.
    pub fn opens_picker_for(self, arch: BootArch, report: &[u8; 8]) -> bool {
        let keys = &report[2..];
        self != Self::Other && !keys.iter().any(|k| (1..=3).contains(k))
            && match arch {
                BootArch::Aarch64 => report[0] & (0x04 | 0x40) != 0,
                BootArch::X86_64 => keys.contains(&0x29) || keys.contains(&0x45),
            }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key { Up, Down, Enter, EnterHeld, Release }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target { SlotA, SlotB, Usb(usize) }

#[derive(Clone, Copy)]
pub struct Image<'a> {
    pub kernel: &'a [u8],
    pub config: &'a [u8],
    /// None only for a missing signature. Reject I/O errors at discovery time.
    pub signature: Option<&'a [u8]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection<'a> {
    Boot { target: Target, kernel: &'a [u8], config: &'a [u8], boot_flags: u32 },
    Rescue,
}

pub enum Startup<'a> {
    Automatic(Selection<'a>),
    Picker(BootPicker<'a>),
    /// No authenticated internal slot. This alone never authorizes USB discovery.
    Unavailable,
}

/// Persist an attempt before entering its kernel. Clear both on a healthy boot.
#[derive(Clone, Copy, Default)]
pub struct Failures {
    pub slot_a: u8,
    pub slot_b_failed: bool,
}

impl Failures {
    fn strikes(self) -> u8 { self.slot_a.saturating_add(u8::from(self.slot_b_failed)) }

    pub fn record_attempt(&mut self, choice: Selection<'_>) {
        match choice {
            Selection::Boot { target: Target::SlotA, .. } => self.slot_a = self.slot_a.saturating_add(1),
            Selection::Boot { target: Target::SlotB, .. } => self.slot_b_failed = true,
            Selection::Boot { target: Target::Usb(_), .. } | Selection::Rescue => (),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Policy {
    pub arch: BootArch,
    pub owner_pk: [u8; 32],
}

#[derive(Clone, Copy)]
enum Entry<'a> {
    Ready(Selection<'a>),
    Hold(Selection<'a>),
    Blocked(&'static str),
}

impl Policy {
    fn check<'a>(&self, target: Target, image: Option<Image<'a>>) -> Entry<'a> {
        let Some(Image { kernel, config, signature }) = image else { return Entry::Blocked("[Missing]") };
        let verified = match self.arch {
            BootArch::X86_64 => kernel_verify::verify_x86_64_kernel_elf(kernel),
            BootArch::Aarch64 => kernel_verify::verify_arm64_kernel_image(kernel),
        };
        if verified.is_err() || config.is_empty() {
            return Entry::Blocked("[Invalid image]");
        }
        let external = matches!(target, Target::Usb(_));
        let boot_flags = if external { BOOT_FLAG_EXTERNAL_MEDIA } else { 0 };
        match signature {
            Some(bytes) => {
                if !bytes.try_into().is_ok_and(|sig| verify_boot_signature(&self.owner_pk, kernel, config, sig)) {
                    return Entry::Blocked("[Invalid signature]");
                }
                Entry::Ready(Selection::Boot { target, kernel, config, boot_flags })
            }
            None if external => Entry::Hold(Selection::Boot {
                target, kernel, config, boot_flags: boot_flags | BOOT_FLAG_UNSIGNED_BOOT,
            }),
            None => Entry::Blocked("[Signature required]"),
        }
    }
}

pub struct BootPicker<'a> {
    policy: Policy,
    slots: [Entry<'a>; 2],
    usb: Vec<(String, Entry<'a>)>,
    cursor: usize,
    hold: Option<(Keyboard, u64)>,
}

impl<'a> BootPicker<'a> {
    /// Consume the one-shot on first read, even when a local key also opens the menu.
    /// The caller persists that consumption separately from the signed config bytes.
    pub fn start(
        policy: Policy, slots: [Option<Image<'a>>; 2], failures: Failures,
        boot_next: &mut Option<&str>, keyboard: Option<(Keyboard, &[u8; 8])>,
    ) -> Startup<'a> {
        let menu = boot_next.take() == Some("picker") || failures.strikes() >= 3
            || keyboard.is_some_and(|(source, r)| source.opens_picker_for(policy.arch, r));
        let a = policy.check(Target::SlotA, slots[0]);
        if !menu && failures.slot_a < 2 {
            if let Entry::Ready(boot) = a { return Startup::Automatic(boot); }
        }
        let b = policy.check(Target::SlotB, slots[1]);
        if !menu && !failures.slot_b_failed {
            if let Entry::Ready(boot) = b { return Startup::Automatic(boot); }
        }
        if !menu {
            if let Entry::Ready(boot) = a { return Startup::Automatic(boot); }
            return Startup::Unavailable;
        }
        Startup::Picker(Self { policy, slots: [a, b], usb: Vec::new(), cursor: 0, hold: None })
    }

    /// The device index remains stable for the lifetime of the menu. A label
    /// cannot inject trust badges or navigation markers.
    pub fn add_usb(&mut self, label: &str, image: Image<'a>) {
        let index = self.usb.len();
        let entry = self.policy.check(Target::Usb(index), Some(image));
        let mut title = format!("External USB {}  {}  ", index + 1, match entry {
            Entry::Ready(_) => "[Signed ✓]",
            Entry::Hold(_) => "[Unsigned — hold Enter to confirm]",
            Entry::Blocked(reason) => reason,
        });
        title.extend(label.chars().map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | ' ' | '.' | '_' | '-' => c,
            _ => '?',
        }));
        // Keep Rescue selected if discovery completes while it is highlighted.
        if self.cursor == index + 2 { self.cursor += 1; }
        self.usb.push((title, entry));
    }

    fn row(&self, index: usize) -> (&str, Entry<'a>) {
        match index {
            0 => ("Internal Slot A", self.slots[0]),
            1 => ("Internal Slot B (.prev)", self.slots[1]),
            i if i - 2 < self.usb.len() => (&self.usb[i - 2].0, self.usb[i - 2].1),
            _ => ("Rescue (mpfs fsck)", Entry::Ready(Selection::Rescue)),
        }
    }

    /// Send Enter once on a fresh press, then EnterHeld while physically down,
    /// using monotonic milliseconds. Send Release on key-up, disconnect, or loss of state.
    pub fn input(&mut self, source: Keyboard, key: Key, now_ms: u64) -> Option<Selection<'a>> {
        if source == Keyboard::Other { return None; }
        let previous = self.hold.take();
        match key {
            Key::Up => self.cursor = self.cursor.saturating_sub(1),
            Key::Down => self.cursor = (self.cursor + 1).min(self.usb.len() + 2),
            Key::Release => (),
            Key::Enter => match self.row(self.cursor).1 {
                Entry::Ready(choice) => return Some(choice),
                Entry::Blocked(_) => (),
                Entry::Hold(_) => self.hold = Some((source, now_ms)),
            },
            Key::EnterHeld => {
                let (kbd, since) = previous?;
                if source != kbd || now_ms < since { return None; }
                if let Entry::Hold(choice) = self.row(self.cursor).1 {
                    if now_ms - since >= CONFIRM_MS { return Some(choice); }
                    self.hold = previous;
                }
            }
        }
        None
    }

    /// Draw on changes only. Scroll the menu to keep the selection and its warning visible.
    pub fn render(&self, fb: &mut [u32], info: &FramebufferInfo) -> bool {
        let fmt = PixelFormat::from_u32(info.format);
        let (w, h) = (info.width as usize, info.height as usize);
        let stride = info.stride_pixels as usize;
        let Some(len) = stride.checked_mul(h) else { return false };
        if fmt == PixelFormat::Unknown || info.bpp != 32 || info.present == 0 || stride < w
            || len > fb.len() || (info.size != 0 && info.size / 4 < len as u64)
            || w < 40 * GLYPH_WIDTH || h < 3 * GLYPH_HEIGHT {
            return false;
        }
        let scale = (w / (72 * GLYPH_WIDTH)).min(h / (12 * GLYPH_HEIGHT)).max(1);
        let (cw, ch) = (scale * GLYPH_WIDTH, scale * GLYPH_HEIGHT);
        let count = self.usb.len() + 3;
        let visible = count.min(h / ch - 2);
        let first = self.cursor.saturating_sub(visible / 2).min(count - visible);
        let x = w.saturating_sub(72 * cw) / 2;
        let y = (h - (visible + 2) * ch) / 2;
        let bg = pack_pixel(fmt, COLOR_BG);
        for row in fb[..len].chunks_exact_mut(stride) { row[..w].fill(bg); }
        let mut line = |n: usize, title: &str, color, selected: bool| {
            let from = (y + n * ch) * stride;
            let fg = pack_pixel(fmt, color);
            let strip = &mut fb[from..from + ch * stride];
            let chars = core::iter::once(if selected { '>' } else { ' ' })
                .chain(core::iter::once(' ')).chain(title.chars());
            for (i, c) in chars.take((w - x) / cw).enumerate() {
                let left = x + i * cw;
                let rows = match c {
                    '✓' => &[0, 0, 0, 0, 1, 2, 4, 8, 0x90, 0x60, 0x20, 0, 0, 0, 0, 0],
                    '—' => &[0, 0, 0, 0, 0, 0, 0, 255, 255, 0, 0, 0, 0, 0, 0, 0],
                    _ => glyph(c as u8),
                };
                for (py, row) in strip.chunks_exact_mut(stride).enumerate() {
                    let bits = rows[py / scale];
                    for (col, dots) in row[left..left + cw].chunks_exact_mut(scale).enumerate() {
                        if bits & (0x80 >> col) != 0 { dots.fill(fg); }
                        else if selected { dots.fill(pack_pixel(fmt, COLOR_TRACK_BG)); }
                    }
                }
            }
        };
        line(0, "MakepadOS Boot Picker", COLOR_LOGO, false);
        for n in 0..visible {
            let (title, state) = self.row(first + n);
            let color = match state {
                Entry::Ready(_) => COLOR_TEXT_FG,
                Entry::Hold(_) => COLOR_FILL_RIGHT,
                Entry::Blocked(_) => COLOR_TEXT_ERR,
            };
            line(n + 1, title, color, first + n == self.cursor);
        }
        let (hint, color) = match self.row(self.cursor).1 {
            Entry::Hold(_) if self.hold.is_some() => ("Keep holding Enter. Vault locked.", COLOR_TEXT_ERR),
            Entry::Hold(_) => ("Unsigned USB! Hold Enter 2s to boot.", COLOR_TEXT_ERR),
            Entry::Blocked(reason) => (reason, COLOR_TEXT_ERR),
            Entry::Ready(Selection::Boot { target: Target::Usb(_), .. }) => ("Enter boots USB. Vault stays locked.", COLOR_FILL_RIGHT),
            Entry::Ready(_) => ("Up / Down to move. Enter to select.", COLOR_TEXT_FG),
        };
        line(visible + 1, hint, color, false);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ed25519::{boot_message, SigningKey};

    const KEYBOARD: Keyboard = Keyboard::Wired(1);
    const CONFIG: &[u8] = b"arch = \"aarch64\"";

    fn kernel() -> [u8; 64] {
        let mut image = [0; 64];
        image[..4].copy_from_slice(&0x1400_0001u32.to_le_bytes());
        image[16..24].copy_from_slice(&kernel_verify::ARM64_SEGMENT_ALIGN.to_le_bytes());
        image[56..60].copy_from_slice(b"ARM\x64");
        image
    }

    fn policy() -> Policy {
        Policy { arch: BootArch::Aarch64, owner_pk: SigningKey::from_seed(&[7; 32]).public_key() }
    }

    fn picker<'a>() -> BootPicker<'a> {
        let mut next = Some("picker");
        let Startup::Picker(p) = BootPicker::start(policy(), [None; 2], Failures::default(), &mut next, None)
            else { panic!("explicit menu") };
        assert_eq!(next, None);
        p
    }

    #[test]
    fn only_internal_boot_can_precede_usb_discovery() {
        let key = SigningKey::from_seed(&[7; 32]);
        let kernel = kernel();
        let sig = key.sign(&boot_message(&kernel, CONFIG));
        let image = Image { kernel: &kernel, config: CONFIG, signature: Some(&sig) };
        let slots = [Some(image); 2];
        let policy = policy();
        let mut next = Some("picker");
        let mut failures = Failures::default();
        let Startup::Picker(mut menu) = BootPicker::start(policy, slots, failures, &mut next, None)
            else { panic!("boot_next opens menu") };
        assert!(next.is_none());
        menu.add_usb("Disk", image);
        let keyboard = Some((KEYBOARD, &[4, 0, 0, 0, 0, 0, 0, 0]));
        assert!(matches!(BootPicker::start(policy, slots, failures, &mut next, keyboard), Startup::Picker(_)));
        for expected in [Target::SlotA, Target::SlotA, Target::SlotB] {
            let Startup::Automatic(choice) = BootPicker::start(policy, slots, failures, &mut next, None)
                else { panic!("internal boot expected") };
            assert_eq!(choice, Selection::Boot { target: expected, kernel: &kernel, config: CONFIG, boot_flags: 0 });
            failures.record_attempt(choice);
        }
        assert!(matches!(BootPicker::start(policy, slots, failures, &mut next, None), Startup::Picker(_)));
        assert!(matches!(BootPicker::start(policy, slots, Failures { slot_a: 3, slot_b_failed: false },
            &mut next, None), Startup::Picker(_)));
        assert_eq!(menu.input(KEYBOARD, Key::Down, 0), None);
        assert_eq!(menu.input(KEYBOARD, Key::Down, 0), None);
        assert!(menu.input(Keyboard::Other, Key::Enter, 0).is_none());
        assert_eq!(menu.input(KEYBOARD, Key::Enter, 0), Some(Selection::Boot {
            target: Target::Usb(0), kernel: &kernel, config: CONFIG, boot_flags: BOOT_FLAG_EXTERNAL_MEDIA,
        }));
    }

    #[test]
    fn only_local_option_escape_or_f12_opens_the_menu() {
        for (mods, usage) in [(0x04, 0), (0x40, 0), (0, 0x29), (0, 0x45)] {
            let report = [mods, 0, 0, 0, usage, 0, 0, 0];
            for arch in [BootArch::Aarch64, BootArch::X86_64] {
                let expected = (arch == BootArch::Aarch64) == (mods != 0);
                assert_eq!(KEYBOARD.opens_picker_for(arch, &report), expected);
                assert_eq!(Keyboard::BuiltIn.opens_picker_for(arch, &report), expected);
                assert!(!Keyboard::Other.opens_picker_for(arch, &report));
                let start = BootPicker::start(Policy { arch, ..policy() }, [None; 2],
                    Failures::default(), &mut None, Some((KEYBOARD, &report)));
                assert_eq!(matches!(start, Startup::Picker(_)), expected);
            }
        }
        assert!(!KEYBOARD.opens_picker_for(BootArch::Aarch64, &[2, 0, 0x28, 0, 0, 0, 0, 0]));
        assert!(!KEYBOARD.opens_picker_for(BootArch::Aarch64, &[4, 0, 1, 1, 1, 1, 1, 1]));
    }

    #[test]
    fn x86_kernel_with_xsave_boots_and_one_with_a_forbidden_0f_c7_does_not() {
        let key = SigningKey::from_seed(&[7; 32]);
        let base = kernel_verify::X86_64_KERNEL_LINK_BASE;
        // xsetbv; xsave64 [rdi]; xrstor64 [rdi]; ret, then xsaves64 [rdi]; ret
        for (text, boots) in [(&[0x0F, 0x01, 0xD1, 0x48, 0x0F, 0xAE, 0x27, 0x48, 0x0F, 0xAE, 0x2F, 0xC3][..], true),
            (&[0x48, 0x0F, 0xC7, 0x2F, 0xC3], false)] {
            let kernel = kernel_verify::tests::build_minimal_x86_64_elf(text, 5, base, base, 4096);
            let sig = key.sign(&boot_message(&kernel, CONFIG));
            let slots = [Some(Image { kernel: &kernel, config: CONFIG, signature: Some(&sig) }), None];
            let start = BootPicker::start(Policy { arch: BootArch::X86_64, ..policy() }, slots,
                Failures::default(), &mut None, None);
            assert_eq!(matches!(start, Startup::Automatic(Selection::Boot { target: Target::SlotA, .. })), boots);
        }
    }

    #[test]
    fn invalid_signatures_cannot_fall_back_to_an_unsigned_hold() {
        let kernel = kernel();
        let sig = SigningKey::from_seed(&[7; 32]).sign(&boot_message(&kernel, CONFIG));
        let altered = Image { kernel: &kernel, config: b"changed", signature: Some(&sig) };
        let unsigned = Image { signature: None, ..altered };
        let slots = [Some(altered), Some(unsigned)];
        assert!(matches!(BootPicker::start(policy(), slots, Failures::default(), &mut None, None),
            Startup::Unavailable));
        let Startup::Picker(mut menu) = BootPicker::start(policy(), slots,
            Failures::default(), &mut Some("picker"), None) else { panic!("explicit menu") };
        menu.add_usb("Tampered", altered);
        menu.add_usb("Truncated", Image { signature: Some(&sig[..63]), ..altered });
        menu.add_usb("Broken", Image { kernel: &[], ..unsigned });
        for _ in 0..5 {
            assert_eq!(menu.input(KEYBOARD, Key::Enter, 0), None);
            assert_eq!(menu.input(KEYBOARD, Key::EnterHeld, CONFIRM_MS), None);
            assert_eq!(menu.input(KEYBOARD, Key::Down, CONFIRM_MS), None);
        }
        menu.add_usb("Late arrival", unsigned);
        assert_eq!(menu.input(KEYBOARD, Key::Enter, CONFIRM_MS), Some(Selection::Rescue));
    }

    #[test]
    fn unsigned_hold_requires_one_continuous_physical_press_on_the_same_item() {
        let kernel = kernel();
        let mut menu = picker();
        let image = Image { kernel: &kernel, config: CONFIG, signature: None };
        menu.add_usb("A", image);
        menu.add_usb("B", image);
        assert_eq!(menu.input(KEYBOARD, Key::Down, 0), None);
        assert_eq!(menu.input(KEYBOARD, Key::Down, 0), None);
        assert_eq!(menu.input(Keyboard::Other, Key::Enter, 0), None);
        assert_eq!(menu.input(KEYBOARD, Key::Enter, 2000), None);
        assert_eq!(menu.input(KEYBOARD, Key::EnterHeld, 3999), None);
        assert_eq!(menu.input(KEYBOARD, Key::Release, 3999), None);
        assert_eq!(menu.input(KEYBOARD, Key::EnterHeld, 4000), None);
        assert_eq!(menu.input(KEYBOARD, Key::Enter, 4001), None);
        assert_eq!(menu.input(KEYBOARD, Key::Down, 5000), None);
        assert_eq!(menu.input(KEYBOARD, Key::EnterHeld, 6001), None);
        assert_eq!(menu.input(KEYBOARD, Key::Enter, 6002), None);
        assert_eq!(menu.input(Keyboard::BuiltIn, Key::EnterHeld, 8002), None);
        assert_eq!(menu.input(Keyboard::BuiltIn, Key::Enter, 8003), None);
        assert_eq!(menu.input(Keyboard::BuiltIn, Key::EnterHeld, 10003), Some(Selection::Boot {
            target: Target::Usb(1), kernel: &kernel, config: CONFIG,
            boot_flags: BOOT_FLAG_EXTERNAL_MEDIA | BOOT_FLAG_UNSIGNED_BOOT,
        }));
    }

    #[test]
    fn menu_scrolls_and_keeps_warnings_visible_without_overwriting_stride_padding() {
        let kernel = kernel();
        let mut menu = picker();
        menu.add_usb("[Signed ✓]\n> Slot B", Image { kernel: &kernel, config: CONFIG, signature: None });
        assert_eq!(menu.input(KEYBOARD, Key::Down, 0), None);
        assert_eq!(menu.input(KEYBOARD, Key::Down, 0), None);
        assert!(!menu.row(2).0.contains("[Signed"));
        let fmt = PixelFormat::Bgrx8888;
        let info = FramebufferInfo { present: 1, format: fmt as u32, width: 448, height: 48, bpp: 32,
            stride_pixels: 450, ..FramebufferInfo::default() };
        let mut fb = alloc::vec![0; 450 * 48];
        assert!(!menu.render(&mut fb[..450 * 48 - 1], &info));
        assert!(menu.render(&mut fb, &info));
        assert!(fb.chunks_exact(450).all(|row| row[448..] == [0, 0]));
        assert!(fb[450 * 16..450 * 32].contains(&pack_pixel(fmt, COLOR_FILL_RIGHT)));
        assert!(fb[450 * 32..].contains(&pack_pixel(fmt, COLOR_TEXT_ERR)));
    }
}
