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

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum GadgetProfile {
    #[default]
    HidKeyboard,
    UsbMidi,
    HidMouse,
    CdcSerial,
    CompositeDebug,
}
impl GadgetProfile {
    pub const ALL: [Self; 5] = [
        Self::HidKeyboard,
        Self::UsbMidi,
        Self::HidMouse,
        Self::CdcSerial,
        Self::CompositeDebug,
    ];
    pub fn product(self) -> &'static str {
        match self {
            Self::HidKeyboard => "Makepad HID Keyboard",
            Self::UsbMidi => "Makepad MIDI Controller",
            Self::HidMouse => "Makepad HID Mouse",
            Self::CdcSerial => "Makepad Serial",
            Self::CompositeDebug => "Makepad Composite Debug",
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
    pub fn interfaces(self) -> u8 {
        match self {
            Self::CompositeDebug => 4,
            Self::UsbMidi | Self::CdcSerial => 2,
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
}
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct MouseReport {
    pub buttons: u8,
    pub dx: i8,
    pub dy: i8,
    pub wheel: i8,
}
impl MouseReport {
    pub fn bytes(self) -> [u8; 4] {
        [
            self.buttons & 7,
            self.dx.max(-127) as u8,
            self.dy.max(-127) as u8,
            self.wheel.max(-127) as u8,
        ]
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
    pub fn summary(self) -> &'static str {
        match self.0[0] & 15 {
            8 => "Note off",
            9 if self.0[3] == 0 => "Note off",
            9 => "Note on",
            11 => "Control change",
            12 => "Program change",
            14 => "Pitch bend",
            _ => "MIDI event",
        }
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
