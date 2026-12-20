//! Linux termios2 subset used by makepad-serial for raw USB byte streams.
//! CDC opens share line state. A bridge requires a single owner and fresh setup on open.
use super::{pal, Lock, RawFutexMutex, EFAULT, EINVAL, ENOTTY, EOPNOTSUPP, EPERM};
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicBool, Ordering};
use makepad_os_core::abi::{
    UsbSerialConfig, USB_SERIAL_DTR, USB_SERIAL_RTS, USB_SERIAL_SET_CONTROL, USB_SERIAL_SET_LINE,
};

const EBUSY: i32 = 16;
const TIOCEXCL: u64 = 0x540c;
const TIOCNXCL: u64 = 0x540d;
const TIOCMBIS: u64 = 0x5416;
const TIOCMBIC: u64 = 0x5417;
const TCGETS2: u64 = 0x802c_542a;
const TCSETS2: u64 = 0x402c_542b;
const BOTHER: u32 = 0o010000;
const CS8: u32 = 0o60;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Termios2 {
    input: u32,
    output: u32,
    control: u32,
    local: u32,
    discipline: u8,
    cc: [u8; 19],
    ispeed: u32,
    ospeed: u32,
}

const _: () = assert!(core::mem::size_of::<Termios2>() == 44);

pub(super) struct Line {
    bridge: bool,
    configured: AtomicBool,
    exclusive: AtomicBool,
    update: RawFutexMutex,
    settings: Lock<(Termios2, u32)>,
}

static LINES: Lock<BTreeMap<u32, Weak<Line>>> = Lock::new(BTreeMap::new());

impl Line {
    pub(super) fn ready(&self) -> bool {
        !self.bridge || self.configured.load(Ordering::Acquire)
    }
}

pub(super) fn open(id: u32, bridge: bool) -> Result<Arc<Line>, i32> {
    let mut lines = LINES.lock();
    if let Some(line) = lines.get(&id).and_then(Weak::upgrade) {
        return if bridge || line.bridge || line.exclusive.load(Ordering::Acquire) { Err(EBUSY) } else { Ok(line) };
    }
    lines.retain(|_, line| line.strong_count() != 0);
    // Opening alone must not configure the device or assert either control line.
    let term = Termios2 { control: CS8 | BOTHER, ..Default::default() };
    let line = Arc::new(Line {
        bridge,
        configured: AtomicBool::new(false),
        exclusive: AtomicBool::new(false),
        update: RawFutexMutex::new(),
        settings: Lock::new((term, 0)),
    });
    lines.insert(id, Arc::downgrade(&line));
    Ok(line)
}

/// SAFETY: for the four pointer-taking requests the caller supplies the corresponding
/// termios2 or int, writable for TCGETS2 and readable otherwise.
pub(super) unsafe fn ioctl(id: u32, line: &Arc<Line>, request: u64, arg: usize) -> Result<(), i32> {
    match request {
        TIOCEXCL | TIOCNXCL => {
            let _registry = LINES.lock();
            if request == TIOCEXCL && Arc::strong_count(line) != 1 { return Err(EBUSY); }
            line.exclusive.store(request == TIOCEXCL, Ordering::Release);
            return Ok(());
        }
        TCGETS2 | TCSETS2 | TIOCMBIS | TIOCMBIC if arg == 0 => return Err(EFAULT),
        TCGETS2 => {
            let term = line.settings.lock().0;
            // SAFETY: TCGETS2 supplies a writable pointer to 44 bytes.
            unsafe { (arg as *mut Termios2).write_unaligned(term) };
            return Ok(());
        }
        TCSETS2 | TIOCMBIS | TIOCMBIC => {}
        _ => return Err(ENOTTY),
    }
    // Serialize the device requests on this port only. No descriptor table or
    // signal mutex is held over a potentially blocking USB control transfer.
    let _update = line.update.lock();
    let (mut term, mut control) = *line.settings.lock();
    let what = if request == TCSETS2 {
        // SAFETY: TCSETS2 supplies a readable termios2.
        term = unsafe { (arg as *const Termios2).read_unaligned() };
        if term.ospeed == 0 || term.ispeed != term.ospeed { return Err(EINVAL); }
        // Numeric baud, 8N1, no hardware or software flow control or line processing.
        if term.control & (0o010017 | CS8 | 0o500 | 0x8000_0000) != BOTHER | CS8
            || term.output != 0 || term.local != 0 || term.input & !0o4 != 0 || term.discipline != 0
        {
            return Err(EOPNOTSUPP);
        }
        USB_SERIAL_SET_LINE
    } else {
        if !line.ready() { return Err(EPERM); }
        // SAFETY: TIOCMBIS and TIOCMBIC take a readable int bit mask.
        let mask = unsafe { (arg as *const u32).read_unaligned() };
        if mask & !6 != 0 { return Err(EINVAL); }
        let bits = (if mask & 2 != 0 { USB_SERIAL_DTR } else { 0 })
            | (if mask & 4 != 0 { USB_SERIAL_RTS } else { 0 });
        if request == TIOCMBIS { control |= bits; } else { control &= !bits; }
        USB_SERIAL_SET_CONTROL
    };
    let cfg = UsbSerialConfig { what: what as u16, baud: term.ospeed, data_bits: 8, control, ..Default::default() };
    let rc = (pal().usb_serial_config)(id, &cfg);
    if rc < 0 { return Err(-rc); }
    *line.settings.lock() = (term, control);
    if request == TCSETS2 { line.configured.store(true, Ordering::Release); }
    Ok(())
}
