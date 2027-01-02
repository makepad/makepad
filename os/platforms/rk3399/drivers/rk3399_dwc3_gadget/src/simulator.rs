//! A host on the other end of the port, for a machine without the controller. The app
//! talks to it exactly as to the kernel: the same port, worker and engine run, and only
//! the transport is simulated.
use crate::{descriptors::*, front_sim::*, gadget::*, passthrough::Forwarded, port::*, usb2::*};
use alloc::{boxed::Box, collections::VecDeque};
use core::cell::RefCell;
use usb_audio::clock::UAC_SET_CUR;

const GREETING: &[u8] = b"\x1b[1;36mUSB serial\x1b[0m  simulated host\r\n\
\x1b[32m115200 8N1\x1b[0m  typed text comes back\r\n\r\n\x1b[1;33m$\x1b[0m ";

/// A period of 100 steps at 16 bits, by Bhaskara's approximation.
fn sine(t: u32) -> i32 {
    let half = (t % 50) as i32;
    let p = half * (50 - half);
    let v = 32_767 * 4 * p / (5 * 625 - p);
    if t < 50 { v } else { -v }
}

pub struct Simulator {
    /// What is plugged into the front port.
    pub front: SimFrontHub,
    ticks: u32,
    port: RefCell<GadgetPort>,
    worker: GadgetWorker,
    host: VirtualHostSim,
    leds: u8,
    keys: [u8; 6],
    greeted: bool,
    /// OUT packets the device has not armed an endpoint for yet.
    serial_out: VecDeque<u8>,
    midi_out: VecDeque<MidiEventPacket>,
    /// Frames the host has played.
    played: u32,
}
impl Default for Simulator {
    fn default() -> Self {
        let front = SimFrontHub::default();
        let mut worker = GadgetWorker::default();
        worker.hub = Some(Box::new(front.clone()));
        Self {
            worker,
            front,
            ticks: 0,
            port: Default::default(),
            host: Default::default(),
            leds: 0,
            keys: [0; 6],
            greeted: false,
            serial_out: VecDeque::new(),
            midi_out: VecDeque::new(),
            played: 0,
        }
    }
}
impl GadgetLink for Simulator {
    fn call(&mut self, op: u32, arg: u32, data: &mut [u8]) -> i64 {
        call(&self.port, &self.front, op, arg, data)
    }
}
impl Simulator {
    /// The clock of the events' `t_ns`: the one simulated captures use.
    pub fn set_clock(&mut self, now_ns: fn() -> u64) {
        self.worker.engine.telemetry.clock = Some(now_ns);
    }
    pub fn tick(&mut self, elapsed_ms: u32) -> Result {
        self.worker.turn(&self.port, &mut self.host, elapsed_ms);
        if let Some((_, engine)) = &mut self.worker.front {
            let mut device = Forwarded { engine, ring: &mut self.worker.engine.telemetry };
            if device.engine.state == DeviceState::Attached {
                self.host.enumerate(&mut device)?;
                self.host.control(&mut device, SetupPacket::set_interface(3, 1), &[])?;
                self.host.drain(&mut device)?;
            }
            // A little traffic both ways: the device sends these back.
            self.ticks = self.ticks.wrapping_add(1);
            for (every, ep, data) in [(32, DUT_SERIAL_OUT, &b"hello\r\n"[..]), (48, DUT_LOOP_OUT, &[0x55, 0xaa, 1, 2])] {
                if self.ticks % every == 0 && self.host.can_send(ep) {
                    self.host.send_out(&mut device, ep, data)?;
                }
            }
            self.host.received.clear();
            self.worker.publish(&self.port);
            return Ok(());
        }
        if self.worker.engine.state == DeviceState::Attached {
            (self.leds, self.keys, self.greeted) = (0, [0; 6], false);
            self.serial_out.clear();
            self.midi_out.clear();
            self.host.enumerate(&mut self.worker.engine)?;
        }
        if matches!(self.worker.engine.state, DeviceState::Configured(_)) {
            self.answer()?;
            if self.worker.engine.profile == GadgetProfile::UsbAudio {
                self.play(elapsed_ms.min(VirtualHostSim::ISO_ROOM as u32))?;
            }
        }
        self.worker.publish(&self.port);
        Ok(())
    }
    /// The host plays a 480 Hz tone on the left and a 960 Hz one on the right, 48 kHz in 24 bits.
    fn play(&mut self, ms: u32) -> Result {
        let engine = &mut self.worker.engine;
        if !self.host.endpoints.iter().any(|e| e.address == AUDIO_OUT) {
            self.played = 0;
            self.host.control(engine, SetupPacket::set_interface(AUDIO_STREAMING, 2), &[])?;
            let rate = SetupPacket::class_endpoint_out(UAC_SET_CUR, AUDIO_RATE, AUDIO_OUT.into(), 3);
            self.host.control(engine, rate, &48_000u32.to_le_bytes()[..3])?;
        }
        for _ in 0..ms {
            let mut packet = [0; 288];
            for frame in packet.chunks_exact_mut(6) {
                let t = self.played % 100;
                frame[..3].copy_from_slice(&(sine(t) << 6).to_le_bytes()[..3]);
                frame[3..].copy_from_slice(&(sine(t * 2 % 100) << 6).to_le_bytes()[..3]);
                self.played = self.played.wrapping_add(1);
            }
            self.host.send_iso(AUDIO_OUT, &[&packet])?;
        }
        self.host.drain(engine)
    }
    fn answer(&mut self) -> Result {
        let engine = &mut self.worker.engine;
        let profile = engine.profile;
        if profile == GadgetProfile::CdcSerial && !self.greeted {
            self.greeted = true;
            self.serial_out.extend(GREETING);
        }
        while let Some((ep, data)) = self.host.received.pop_front() {
            if profile == GadgetProfile::CdcSerial && ep == SERIAL_IN {
                for byte in data {
                    match byte {
                        b'\r' => self.serial_out.extend(b"\r\n\x1b[1;33m$\x1b[0m "),
                        12 => self.serial_out.extend(b"\x1b[2J\x1b[H\x1b[1;33m$\x1b[0m "),
                        8 | 127 => self.serial_out.extend(b"\x08 \x08"),
                        byte => self.serial_out.push_back(byte),
                    }
                }
            } else if profile.midi() && ep == MIDI_IN {
                self.midi_out.extend(data.chunks_exact(4).map(|v| MidiEventPacket([v[0], v[1], v[2], v[3]])));
            } else if let (true, KEY_IN, Ok(report)) = (profile.keyboard(), ep, <[u8; 8]>::try_from(&data[..])) {
                // The host owns the lock lights: it toggles one at each new press of its key.
                let keys = BootKeyboardReport::parse(report).keys;
                let mut leds = self.leds;
                for (usage, bit) in [(0x53, 1), (0x39, 2), (0x47, 4)] {
                    if keys.contains(&usage) && !self.keys.contains(&usage) {
                        leds ^= bit;
                    }
                }
                self.keys = keys;
                if leds != self.leds {
                    self.leds = leds;
                    self.host.leds(engine, leds)?;
                }
            }
        }
        while !self.serial_out.is_empty() && self.host.can_send(SERIAL_OUT) {
            let n = self.serial_out.len().min(64);
            let part: alloc::vec::Vec<u8> = self.serial_out.drain(..n).collect();
            self.host.send_out(engine, SERIAL_OUT, &part)?;
        }
        while !self.midi_out.is_empty() && self.host.can_send(MIDI_OUT) {
            if let Some(packet) = self.midi_out.pop_front() {
                self.host.send_out(engine, MIDI_OUT, &packet.0)?;
            }
        }
        Ok(())
    }
}
