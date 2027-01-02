//! A few words on the serial port: `status`, `volts`, `temps`, `estop`, `wifi`.

use crate::bridge::Snapshot;
use crate::io::IoCounters;
use core::fmt::Write;
use duck_ctl::wire::{Message, RobotState};
use duck_ctl::Servo;

/// The serial port, which never waits.
pub trait ConsolePort {
    fn read(&mut self, out: &mut [u8]) -> usize;
    /// Returns how many bytes it took.
    fn write(&mut self, bytes: &[u8]) -> usize;
}

impl<M: makepad_os_core::drv::Mmio, D: usb_dwc3_gadget::GadgetDma, C: makepad_os_core::drv::Clock> ConsolePort
    for usb_dwc3_gadget::UsbGadget<'_, M, D, C>
{
    fn read(&mut self, out: &mut [u8]) -> usize {
        self.read_serial(out)
    }
    fn write(&mut self, bytes: &[u8]) -> usize {
        self.write_serial(bytes)
    }
}

const LINE: usize = 32;
/// The longest answer, and more. What does not fit because nobody reads is cut.
const OUTPUT: usize = 1024;

pub(crate) struct Console {
    line: [u8; LINE],
    /// More than `LINE` for one that is too long.
    len: usize,
    out: [u8; OUTPUT],
    written: usize,
    sent: usize,
}

impl Write for Console {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let room = &mut self.out[self.written..];
        let len = text.len().min(room.len());
        room[..len].copy_from_slice(&text.as_bytes()[..len]);
        self.written += len;
        Ok(())
    }
}

/// What the console tells about.
pub(crate) struct View<'a> {
    pub snapshot: Option<&'a Snapshot>,
    /// The motion core has reported lately.
    pub moving: bool,
    pub driven: bool,
    pub counters: &'a IoCounters,
    pub wifi: &'a str,
}

impl Console {
    pub(crate) const fn new() -> Self {
        Self { line: [0; LINE], len: 0, out: [0; OUTPUT], written: 0, sent: 0 }
    }

    /// Reads and answers. True if a line asked for a stop.
    pub(crate) fn poll(&mut self, port: &mut impl ConsolePort, view: &View) -> bool {
        let (mut input, mut stop) = ([0; 64], false);
        let count = port.read(&mut input).min(input.len());
        for &byte in &input[..count] {
            match byte {
                b'\r' | b'\n' => {
                    _ = self.write_str("\r\n");
                    let (line, len) = (self.line, core::mem::take(&mut self.len));
                    let word = line.get(..len).and_then(|line| core::str::from_utf8(line).ok()).unwrap_or("?").trim_ascii();
                    stop |= word == "estop";
                    self.answer(word, view);
                }
                8 | 0x7f if self.len > 0 => {
                    self.len -= 1;
                    _ = self.write_str("\x08 \x08");
                }
                b' '..=b'~' => {
                    if let Some(place) = self.line.get_mut(self.len) {
                        *place = byte;
                        _ = self.write_char(char::from(byte));
                    }
                    self.len = (self.len + 1).min(LINE + 1);
                }
                _ => {}
            }
        }
        self.sent += port.write(&self.out[self.sent..self.written]).min(self.written - self.sent);
        if self.sent == self.written {
            (self.sent, self.written) = (0, 0);
        }
        stop
    }

    fn answer(&mut self, word: &str, view: &View) {
        let state = view.snapshot.and_then(|snapshot| match Message::decode(&snapshot.state) {
            Ok(Some((Message::State(state), _))) => Some((snapshot, state)),
            _ => None,
        });
        // Writing here cannot fail.
        _ = match (word, state) {
            ("", _) => Ok(()),
            ("estop", _) => self.write_str("stopping\r\n"),
            ("wifi", _) => writeln!(self, "{}\r", view.wifi),
            ("status", state) => self.status(view, state.as_ref()),
            ("volts" | "temps", None) => self.write_str("the motion core does not run\r\n"),
            ("volts", Some((snapshot, _))) => self.each(|servo| snapshot.volts[servo as usize], "V"),
            ("temps", Some((snapshot, state))) => {
                let heard = |servo: Servo| snapshot.volts[servo as usize].map(|_| state.temps_c[servo as usize]);
                self.each(heard, "C").and_then(|()| match snapshot.soc_temp_mc {
                    Some(temp) => writeln!(self, "{:>16} {:.1} C\r", "soc", temp as f32 / 1000.0),
                    None => writeln!(self, "{:>16} unknown\r", "soc"),
                })
            }
            _ => self.write_str("status volts temps estop wifi\r\n"),
        };
    }

    fn each(&mut self, value: impl Fn(Servo) -> Option<f32>, unit: &str) -> core::fmt::Result {
        for servo in Servo::ALL {
            match value(servo) {
                Some(value) => writeln!(self, "{:>16} {value:.1} {unit}\r", servo.name())?,
                None => writeln!(self, "{:>16} silent\r", servo.name())?,
            }
        }
        Ok(())
    }

    fn status(&mut self, view: &View, state: Option<&(&Snapshot, RobotState)>) -> core::fmt::Result {
        match state {
            Some((_, s)) if view.moving => writeln!(
                self, "{:?}, limited by {}, policy {}, supply {:.1} V, {:.1} Hz, {} steps missed\r",
                s.mode, s.telemetry.limited_by.as_str(), s.telemetry.policy_mode.as_str(), s.battery_v, s.loop_hz, s.missed_ticks
            )?,
            Some(_) => self.write_str("the motion core has stopped reporting\r\n")?,
            None => self.write_str("the motion core does not run\r\n")?,
        }
        let c = view.counters;
        writeln!(self, "driven: {}, bad messages {}, strangers {}, commands refused {}\r", view.driven, c.bad_messages, c.strangers, c.refused)?;
        writeln!(self, "dropped: mic frames {}, speaker samples {}, pictures {}\r", c.mic_dropped, c.speaker_dropped, c.pictures_dropped)
    }
}
