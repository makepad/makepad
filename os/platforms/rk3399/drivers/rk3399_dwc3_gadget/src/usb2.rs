pub use makepad_os_core::usb::SetupPacket;

pub const GET_STATUS: u8 = 0;
pub const CLEAR_FEATURE: u8 = 1;
pub const SET_FEATURE: u8 = 3;
pub const SET_ADDRESS: u8 = 5;
pub const GET_DESCRIPTOR: u8 = 6;
pub const GET_CONFIGURATION: u8 = 8;
pub const SET_CONFIGURATION: u8 = 9;
pub const GET_INTERFACE: u8 = 10;
pub const SET_INTERFACE: u8 = 11;

pub const GET_REPORT: u8 = 1;
pub const GET_IDLE: u8 = 2;
pub const GET_PROTOCOL: u8 = 3;
pub const SET_REPORT: u8 = 9;
pub const SET_IDLE: u8 = 10;
pub const SET_PROTOCOL: u8 = 11;

pub const SET_LINE_CODING: u8 = 0x20;
pub const GET_LINE_CODING: u8 = 0x21;
pub const SET_CONTROL_LINE_STATE: u8 = 0x22;
pub const SEND_BREAK: u8 = 0x23;

/// The numbers cross the kernel boundary: append, never reorder.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum GadgetProfile {
    #[default]
    HidKeyboard = 0,
    UsbMidi = 1,
    HidMouse = 2,
    CdcSerial = 3,
    CompositeDebug = 4,
    HidGamepad = 5,
    HidMedia = 6,
    /// A sound card: what the host plays reaches the audio monitor.
    UsbAudio = 7,
}
/// One HID function. Its interface number depends on the profile that carries it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hid {
    Keyboard,
    Mouse,
    Gamepad,
    Media,
}
impl Hid {
    /// Boot devices answer GET/SET_PROTOCOL; the others have no boot report.
    pub fn boot(self) -> bool {
        matches!(self, Self::Keyboard | Self::Mouse)
    }
}
impl GadgetProfile {
    pub const ALL: [Self; 8] = [
        Self::HidKeyboard,
        Self::UsbMidi,
        Self::HidMouse,
        Self::CdcSerial,
        Self::CompositeDebug,
        Self::HidGamepad,
        Self::HidMedia,
        Self::UsbAudio,
    ];
    pub fn from_index(index: u32) -> Option<Self> {
        Self::ALL.get(index as usize).copied()
    }
    pub fn product(self) -> &'static str {
        match self {
            Self::HidKeyboard => "Makepad HID Keyboard",
            Self::UsbMidi => "Makepad MIDI Controller",
            Self::HidMouse => "Makepad HID Touchpad",
            Self::CdcSerial => "Makepad Serial",
            Self::CompositeDebug => "Makepad Composite Debug",
            Self::HidGamepad => "Makepad HID Gamepad",
            Self::HidMedia => "Makepad Media Deck",
            Self::UsbAudio => "Makepad Scope Audio",
        }
    }
    pub fn keyboard(self) -> bool {
        matches!(self, Self::HidKeyboard | Self::CompositeDebug)
    }
    pub fn mouse(self) -> bool {
        matches!(self, Self::HidMouse | Self::CompositeDebug)
    }
    pub fn midi(self) -> bool {
        matches!(self, Self::UsbMidi | Self::CompositeDebug)
    }
    pub fn hid(self, interface: u16) -> Option<Hid> {
        match (self, interface) {
            (Self::HidKeyboard | Self::CompositeDebug, 0) => Some(Hid::Keyboard),
            (Self::HidMouse, 0) | (Self::CompositeDebug, 1) => Some(Hid::Mouse),
            (Self::HidGamepad, 0) => Some(Hid::Gamepad),
            (Self::HidMedia, 0) => Some(Hid::Media),
            _ => None,
        }
    }
    pub fn interfaces(self) -> u8 {
        match self {
            Self::CompositeDebug => 4,
            Self::UsbMidi | Self::CdcSerial | Self::UsbAudio => 2,
            _ => 1,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeviceState {
    Detached,
    Attached,
    Default,
    Addressed(u8),
    Configured(u8),
    Suspended,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Speed {
    Full,
    High,
}
impl Speed {
    pub fn bulk(self) -> u16 {
        match self {
            Self::Full => 64,
            Self::High => 512,
        }
    }
}
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct KeyboardLeds(pub u8);
impl KeyboardLeds {
    pub fn num(self) -> bool {
        self.0 & 1 != 0
    }
    pub fn caps(self) -> bool {
        self.0 & 2 != 0
    }
    pub fn scroll(self) -> bool {
        self.0 & 4 != 0
    }
    pub fn compose(self) -> bool {
        self.0 & 8 != 0
    }
    pub fn kana(self) -> bool {
        self.0 & 16 != 0
    }
}
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct BootKeyboardReport {
    pub modifiers: u8,
    pub keys: [u8; 6],
}
impl BootKeyboardReport {
    pub fn bytes(self) -> [u8; 8] {
        let mut b = [0; 8];
        b[0] = self.modifiers;
        b[2..].copy_from_slice(&self.keys);
        b
    }
    pub fn parse(b: [u8; 8]) -> Self {
        let [modifiers, _, keys @ ..] = b;
        Self { modifiers, keys }
    }
}
/// Relative motion. `pan` is horizontal scroll, positive to the right.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct MouseReport {
    pub buttons: u8,
    pub dx: i8,
    pub dy: i8,
    pub wheel: i8,
    pub pan: i8,
}
impl MouseReport {
    pub const BOOT_BYTES: usize = 3;
    pub fn bytes(self) -> [u8; 5] {
        let axis = |v: i8| v.max(-127) as u8;
        [self.buttons & 7, axis(self.dx), axis(self.dy), axis(self.wheel), axis(self.pan)]
    }
    pub fn parse(b: [u8; 5]) -> Self {
        Self { buttons: b[0], dx: b[1] as i8, dy: b[2] as i8, wheel: b[3] as i8, pan: b[4] as i8 }
    }
}
/// 16 buttons, an 8-way hat (0 is up, clockwise, 8 is released) and two sticks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GamepadReport {
    pub buttons: u16,
    pub hat: u8,
    pub left: [i8; 2],
    pub right: [i8; 2],
}
impl Default for GamepadReport {
    fn default() -> Self {
        Self { buttons: 0, hat: Self::HAT_RELEASED, left: [0; 2], right: [0; 2] }
    }
}
impl GamepadReport {
    pub const HAT_RELEASED: u8 = 8;
    /// The hat direction for held D-pad arms. Opposite arms cancel.
    pub fn hat(up: bool, right: bool, down: bool, left: bool) -> u8 {
        match (i8::from(right) - i8::from(left), i8::from(down) - i8::from(up)) {
            (0, -1) => 0,
            (1, -1) => 1,
            (1, 0) => 2,
            (1, 1) => 3,
            (0, 1) => 4,
            (-1, 1) => 5,
            (-1, 0) => 6,
            (-1, -1) => 7,
            _ => Self::HAT_RELEASED,
        }
    }
    pub fn bytes(self) -> [u8; 7] {
        let [lo, hi] = self.buttons.to_le_bytes();
        let axis = |v: i8| v.max(-127) as u8;
        [lo, hi, self.hat.min(Self::HAT_RELEASED), axis(self.left[0]), axis(self.left[1]),
            axis(self.right[0]), axis(self.right[1])]
    }
    pub fn parse(b: [u8; 7]) -> Self {
        Self {
            buttons: u16::from_le_bytes([b[0], b[1]]),
            hat: b[2],
            left: [b[3] as i8, b[4] as i8],
            right: [b[5] as i8, b[6] as i8],
        }
    }
}
/// HID Usage Tables, Consumer page (0x0c).
pub mod consumer {
    pub const BRIGHTNESS_UP: u16 = 0x6f;
    pub const BRIGHTNESS_DOWN: u16 = 0x70;
    pub const NEXT: u16 = 0xb5;
    pub const PREVIOUS: u16 = 0xb6;
    pub const STOP: u16 = 0xb7;
    pub const PLAY_PAUSE: u16 = 0xcd;
    pub const MUTE: u16 = 0xe2;
    pub const VOLUME_UP: u16 = 0xe9;
    pub const VOLUME_DOWN: u16 = 0xea;
}
/// The media deck's two reports: one held consumer usage (0 releases it), or a
/// macro key chord.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MediaReport {
    Consumer(u16),
    Macro(BootKeyboardReport),
}
impl MediaReport {
    pub const CONSUMER_ID: u8 = 1;
    pub const MACRO_ID: u8 = 2;
    pub fn bytes(self) -> ([u8; 8], usize) {
        let mut b = [0; 8];
        match self {
            Self::Consumer(usage) => {
                let [lo, hi] = usage.min(0x3ff).to_le_bytes();
                b[..3].copy_from_slice(&[Self::CONSUMER_ID, lo, hi]);
                (b, 3)
            }
            Self::Macro(r) => {
                b[..2].copy_from_slice(&[Self::MACRO_ID, r.modifiers]);
                b[2..].copy_from_slice(&r.keys);
                (b, 8)
            }
        }
    }
    pub fn parse(b: &[u8]) -> Option<Self> {
        match *b {
            [Self::CONSUMER_ID, lo, hi] => Some(Self::Consumer(u16::from_le_bytes([lo, hi]))),
            [Self::MACRO_ID, modifiers, a, b, c, d, e, f] => {
                Some(Self::Macro(BootKeyboardReport { modifiers, keys: [a, b, c, d, e, f] }))
            }
            _ => None,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MidiEventPacket(pub [u8; 4]);
impl MidiEventPacket {
    fn voice(cin: u8, channel: u8, a: u8, b: u8) -> Self {
        Self([cin, cin << 4 | (channel & 15), a.min(127), b.min(127)])
    }
    pub fn note_on(ch: u8, note: u8, velocity: u8) -> Self {
        Self::voice(9, ch, note, velocity)
    }
    pub fn note_off(ch: u8, note: u8, velocity: u8) -> Self {
        Self::voice(8, ch, note, velocity)
    }
    pub fn control_change(ch: u8, cc: u8, value: u8) -> Self {
        Self::voice(11, ch, cc, value)
    }
    pub fn pitch_bend(ch: u8, value: u16) -> Self {
        let v = value.min(16383);
        Self::voice(14, ch, (v & 127) as u8, (v >> 7) as u8)
    }
    pub fn program_change(ch: u8, program: u8) -> Self {
        Self::voice(12, ch, program, 0)
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CdcLineCoding {
    pub baud: u32,
    pub stop_bits: u8,
    pub parity: u8,
    pub data_bits: u8,
}
impl Default for CdcLineCoding {
    fn default() -> Self {
        Self {
            baud: 115200,
            stop_bits: 0,
            parity: 0,
            data_bits: 8,
        }
    }
}
impl CdcLineCoding {
    pub fn bytes(self) -> [u8; 7] {
        let [a, b, c, d] = self.baud.to_le_bytes();
        [a, b, c, d, self.stop_bits, self.parity, self.data_bits]
    }
    pub fn parse(b: &[u8]) -> Option<Self> {
        let &[a, b, c, d, stop_bits, parity, data_bits] = b else {
            return None;
        };
        (stop_bits <= 2 && parity <= 4 && matches!(data_bits, 5..=8 | 16)).then_some(Self {
            baud: u32::from_le_bytes([a, b, c, d]),
            stop_bits,
            parity,
            data_bits,
        })
    }
}
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct CdcControlLines {
    pub dtr: bool,
    pub rts: bool,
}
