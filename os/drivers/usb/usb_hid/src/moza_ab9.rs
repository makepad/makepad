//! MOZA AB9 force feedback flight base. See usb.moza-ab9 r3 in `os/docs/hw/usb/moza-ab9.md`.
//!
//! The base has 12 Nm of peak torque. Its motors stay disabled until the first force command,
//! a force ends when its commands do, and nothing but standard PID 1.0 reports is ever sent.

use crate::{
    pid_ffb::{Condition, ConditionParams, DeviceControl, Duration, EffectBlock, EffectOp, EffectType, PidDeviceState, PidEngine, PidError},
    report_desc::{extract_bits, parse_report_descriptor, FieldKind, HidAppKind, HidField, HidReportMap, MAX_DESC_BYTES},
};
use alloc::{vec, vec::Vec};
use makepad_os_core::{
    safe_hw::{UsbDeviceCap, UsbError},
    usb::{self, ConfigItem, EndpointDesc, InterfaceDesc, SetupPacket},
};

/// The PC mode and the compatibility mode. Attachment also checks the live report descriptor.
pub const fn supports(vendor: u16, product: u16) -> bool {
    vendor == 0x346e && matches!(product, 0x1000 | 0x1080)
}

/// An interface worth reading a report descriptor from.
pub const fn matches_interface(vendor: u16, product: u16, interface: InterfaceDesc) -> bool {
    supports(vendor, product) && interface.alt == 0 && interface.class == usb::CLASS_HID
}

/// The HID usages behind `FlightStickState::aux`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuxAxis {
    /// Only where Rz is the twist axis.
    Z,
    Rx,
    Ry,
    Slider,
    Dial,
}

/// Axes span -1..1 of their declared range as the device reports them, with no dead zone:
/// +x is right, +y toward the pilot. An axis the device lacks stays 0.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlightStickState {
    pub roll: f32,
    pub pitch: f32,
    /// Rz, or Z on a device without Rz.
    pub twist_z: f32,
    /// In `AuxAxis` order.
    pub aux: [f32; 5],
    /// Buttons 1..=64. Bit zero is button 1.
    pub buttons_lo: u64,
    /// Buttons 65..=128.
    pub buttons_hi: u64,
    /// 0..=7 clockwise from up, 0xff centered.
    pub hat: u8,
    pub pid_state: PidDeviceState,
}

impl Default for FlightStickState {
    fn default() -> Self {
        Self {
            roll: 0.0,
            pitch: 0.0,
            twist_z: 0.0,
            aux: [0.0; 5],
            buttons_lo: 0,
            buttons_hi: 0,
            hat: HAT_CENTERED,
            pid_state: PidDeviceState::default(),
        }
    }
}

pub const HAT_CENTERED: u8 = 0xff;
const X: usize = 0;
const Y: usize = 1;
const Z: usize = 2;
const RZ: usize = 5;
const AXES: usize = 8;

/// One input value: its bit offset after the report ID, and its range.
#[derive(Clone, Copy)]
struct Input {
    bit: u16,
    size: u8,
    min: i32,
    max: i32,
}

impl Input {
    fn raw(&self, body: &[u8]) -> Option<i32> {
        extract_bits(body, self.bit, self.size, self.min < 0)
    }

    /// The middle of an even range is the upper of its two, so 0x8000 of 0..0xffff is 0.
    fn signed(&self, body: &[u8]) -> Option<f32> {
        let (min, max) = (i64::from(self.min), i64::from(self.max));
        let v = i64::from(self.raw(body)?).clamp(min, max);
        let mid = (min + max + 1) >> 1;
        let half = if v < mid { mid - min } else { max - mid };
        Some((v - mid) as f32 / half.max(1) as f32)
    }
}

/// A run of one-bit buttons, `first` counted from zero.
struct Buttons {
    bit: u16,
    first: u8,
    count: u8,
}

/// The input report, resolved once so a poll never walks the map.
struct Controls {
    /// Zero when the device uses no report IDs.
    id: u8,
    bytes: usize,
    /// X, Y, Z, Rx, Ry, Rz, Slider, Dial: the order of their usages.
    axes: [Option<Input>; AXES],
    hat: Option<Input>,
    buttons: Vec<Buttons>,
}

fn is_stick_input(map: &HidReportMap, f: &HidField) -> bool {
    f.kind == FieldKind::Input && f.flags & 7 == 2
        && map.collections.get(usize::from(f.collection_idx)).is_some_and(|c| matches!(c.app, HidAppKind::Joystick | HidAppKind::Gamepad))
}

impl Controls {
    fn from_map(map: &HidReportMap) -> Option<Self> {
        let has = |f: &HidField, usage| (0..f.count).any(|i| map.usage(f, usize::from(i), false) == Some(usage));
        let id = map.fields.iter().find(|f| is_stick_input(map, f) && has(f, 0x1_0030))?.report_id;
        let mut c = Self { id, bytes: map.report_bytes(FieldKind::Input, id)?, axes: [None; AXES], hat: None, buttons: Vec::new() };
        for f in map.fields.iter().filter(|f| f.report_id == id && is_stick_input(map, f)) {
            for i in 0..f.count {
                let Some(usage) = map.usage(f, usize::from(i), false) else { break };
                let bit = f.bit_offset + i * u16::from(f.bit_size);
                let input = Input { bit, size: f.bit_size, min: f.logical_min, max: f.logical_max };
                match usage {
                    0x1_0030..=0x1_0037 if f.logical_max > f.logical_min => {
                        c.axes[(usage - 0x1_0030) as usize].get_or_insert(input);
                    }
                    0x1_0039 if f.logical_max > f.logical_min => {
                        c.hat.get_or_insert(input);
                    }
                    0x9_0001..=0x9_0080 if f.bit_size == 1 => {
                        let first = (usage - 0x9_0001) as u8;
                        match c.buttons.last_mut() {
                            Some(run) if run.bit + u16::from(run.count) == bit && run.first + run.count == first => run.count += 1,
                            _ => c.buttons.push(Buttons { bit, first, count: 1 }),
                        }
                    }
                    _ => {}
                }
            }
        }
        (c.axes[X].is_some() && c.axes[Y].is_some()).then_some(c)
    }

    /// Keeps the PID state of `last`, which comes in a report of its own.
    fn decode(&self, packet: &[u8], last: &FlightStickState) -> Option<FlightStickState> {
        if packet.len() < self.bytes || self.id != 0 && packet[0] != self.id {
            return None;
        }
        let body = &packet[usize::from(self.id != 0)..];
        let mut axes = [0.0; AXES];
        for (v, input) in axes.iter_mut().zip(&self.axes) {
            if let Some(input) = input {
                *v = input.signed(body)?;
            }
        }
        let mut buttons = 0u128;
        for run in &self.buttons {
            for at in (0..run.count).step_by(32) {
                let size = (run.count - at).min(32);
                let bits = extract_bits(body, run.bit + u16::from(at), size, false)? as u32;
                buttons |= u128::from(bits) << (run.first + at);
            }
        }
        let hat = match &self.hat {
            Some(hat) => match hat.raw(body)? {
                v if v < hat.min || v > hat.max => HAT_CENTERED,
                v => {
                    let positions = i64::from(hat.max) - i64::from(hat.min) + 1;
                    ((i64::from(v) - i64::from(hat.min)) * 8 / positions) as u8
                }
            },
            None => HAT_CENTERED,
        };
        let [roll, pitch, z, rx, ry, rz, slider, dial] = axes;
        let (twist_z, z) = if self.axes[RZ].is_some() { (rz, z) } else { (z, 0.0) };
        Some(FlightStickState {
            roll,
            pitch,
            twist_z,
            aux: [z, rx, ry, slider, dial],
            buttons_lo: buttons as u64,
            buttons_hi: (buttons >> 64) as u64,
            hat,
            pid_state: last.pid_state,
        })
    }
}

/// The whole force the base should make from now on. `roll` and `pitch` push along the input
/// axes, -1..1. `spring` centers both axes and `damper` resists their motion, 0..1. Full scale
/// is the force limit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FfbCommand {
    pub roll: f32,
    pub pitch: f32,
    pub spring: f32,
    pub damper: f32,
}

/// Part of the base's full torque that is available until a caller raises it.
pub const DEFAULT_FORCE_LIMIT: f32 = 0.25;
/// How long a force outlives its last command.
pub const DEFAULT_HOLD_MS: u64 = 250;
/// The device's own end of each effect, in case the host stops altogether. Longer than the
/// watchdog, and started over well inside it.
const EFFECT_MS: u32 = 500;
const REFRESH_MS: u64 = 100;

/// What may reach the motors, and for how long.
#[derive(Clone, Copy, Debug)]
pub struct SafetyGovernor {
    limit: f32,
    invert: [bool; 2],
    hold_ms: u64,
    /// The last command that asked for a force.
    fed: Option<u64>,
}

impl Default for SafetyGovernor {
    fn default() -> Self {
        Self { limit: DEFAULT_FORCE_LIMIT, invert: [false; 2], hold_ms: DEFAULT_HOLD_MS, fed: None }
    }
}

impl SafetyGovernor {
    /// The command to carry out. One value that is no number voids the whole command: what
    /// computed it cannot be trusted with the rest.
    pub fn admit(&mut self, c: FfbCommand, now_ms: u64) -> FfbCommand {
        let finite = [c.roll, c.pitch, c.spring, c.damper].iter().all(|v| v.is_finite());
        let c = if finite {
            FfbCommand {
                roll: c.roll.clamp(-1.0, 1.0),
                pitch: c.pitch.clamp(-1.0, 1.0),
                spring: c.spring.clamp(0.0, 1.0),
                damper: c.damper.clamp(0.0, 1.0),
            }
        } else {
            FfbCommand::default()
        };
        self.fed = (c != FfbCommand::default()).then_some(now_ms);
        c
    }

    pub fn expired(&self, now_ms: u64) -> bool {
        self.fed.is_some_and(|fed| now_ms.saturating_sub(fed) >= self.hold_ms)
    }
}

struct Force {
    engine: PidEngine,
    governor: SafetyGovernor,
    constant: EffectBlock,
    conditions: [Option<EffectBlock>; 2],
    /// The motors were enabled.
    armed: bool,
    /// An effect may be running on the device.
    live: bool,
    /// What the device was last told.
    current: FfbCommand,
    /// Constant, spring, damper.
    started: [bool; 3],
    refreshed_ms: u64,
}

const CONDITIONS: [Condition; 2] = [Condition::Spring, Condition::Damper];

fn usb_error(e: PidError) -> UsbError {
    match e {
        PidError::Usb(e) => e,
        PidError::Unsupported => UsbError::PermissionDenied,
        PidError::InvalidArg => UsbError::InvalidArg,
        PidError::Full | PidError::LoadFailed => UsbError::Io,
    }
}

impl Force {
    /// Stops whatever ran before, and leaves the motors disabled at the default limit.
    fn bring_up(mut engine: PidEngine, cap: &mut dyn UsbDeviceCap) -> Result<Self, PidError> {
        use DeviceControl::*;
        // A base whose torque cannot be limited or switched off is not driven at all.
        if ![EnableActuators, DisableActuators, DeviceReset].iter().all(|&c| engine.supports_control(c))
            || !engine.has_device_gain() || !engine.supports(EffectType::Constant)
        {
            return Err(PidError::Unsupported);
        }
        let result = Self::prepare(&mut engine, cap);
        if result.is_err() {
            let _ = engine.device_control(cap, StopAllEffects);
            let _ = engine.device_control(cap, DisableActuators);
        }
        let (constant, conditions) = result?;
        Ok(Self {
            engine,
            governor: SafetyGovernor::default(),
            constant,
            conditions,
            armed: false,
            live: false,
            current: FfbCommand::default(),
            started: [false; 3],
            refreshed_ms: 0,
        })
    }

    fn prepare(engine: &mut PidEngine, cap: &mut dyn UsbDeviceCap) -> Result<(EffectBlock, [Option<EffectBlock>; 2]), PidError> {
        engine.device_control(cap, DeviceControl::StopAllEffects)?;
        engine.device_control(cap, DeviceControl::DeviceReset)?;
        // The reset enabled the motors.
        engine.device_control(cap, DeviceControl::DisableActuators)?;
        engine.set_device_gain(cap, DEFAULT_FORCE_LIMIT, DEFAULT_FORCE_LIMIT)?;
        let constant = engine.create_effect(cap, EffectType::Constant)?;
        let mut conditions = [None; 2];
        for (block, kind) in conditions.iter_mut().zip(CONDITIONS) {
            if engine.supports(EffectType::Condition(kind)) {
                *block = Some(engine.create_effect(cap, EffectType::Condition(kind))?);
            }
        }
        Ok((constant, conditions))
    }

    fn command(&mut self, cap: &mut dyn UsbDeviceCap, command: FfbCommand, now_ms: u64) -> Result<(), PidError> {
        let next = self.governor.admit(command, now_ms);
        if next == FfbCommand::default() {
            return self.release(cap);
        }
        // Set before the first write: a command that fails halfway still has to be stopped.
        self.live = true;
        if !self.armed {
            self.engine.device_control(cap, DeviceControl::EnableActuators)?;
            self.armed = true;
        }
        let duration = Duration::Ms(EFFECT_MS);
        let refresh = now_ms.saturating_sub(self.refreshed_ms) >= REFRESH_MS;
        let pushes = next.roll != 0.0 || next.pitch != 0.0;
        if (next.roll, next.pitch) != (self.current.roll, self.current.pitch) {
            let sign = |v: f32, invert| if invert { -v } else { v };
            let [roll, pitch] = self.governor.invert;
            self.engine.upload_constant_force(cap, self.constant, sign(next.roll, roll), sign(next.pitch, pitch), duration, 1.0)?;
        }
        self.start(cap, 0, self.constant, pushes, refresh)?;
        let conditions = [(next.spring, self.current.spring), (next.damper, self.current.damper)];
        for (i, (value, old)) in conditions.into_iter().enumerate() {
            let Some(block) = self.conditions[i] else { continue };
            if value != old {
                let params = ConditionParams {
                    positive_coefficient: value,
                    negative_coefficient: value,
                    positive_saturation: 1.0,
                    negative_saturation: 1.0,
                    ..Default::default()
                };
                for axis in [X, Y] {
                    self.engine.upload_condition(cap, block, CONDITIONS[i], axis, params, duration, 1.0)?;
                }
            }
            self.start(cap, i + 1, block, value != 0.0, refresh)?;
        }
        if refresh {
            self.refreshed_ms = now_ms;
        }
        self.current = next;
        Ok(())
    }

    /// Starts an effect, or starts its time over. One at zero is left to run out.
    fn start(&mut self, cap: &mut dyn UsbDeviceCap, slot: usize, block: EffectBlock, on: bool, refresh: bool) -> Result<(), PidError> {
        if on && (refresh || !self.started[slot]) {
            self.engine.effect_operation(cap, block, EffectOp::Start, 1)?;
        }
        self.started[slot] = on;
        Ok(())
    }

    /// Nobody asks for the running force any more, or an earlier stop did not reach the device.
    fn must_stop(&self, now_ms: u64) -> bool {
        self.live && (self.governor.fed.is_none() || self.governor.expired(now_ms))
    }

    /// Until the device took the stop, every call tries again.
    fn release(&mut self, cap: &mut dyn UsbDeviceCap) -> Result<(), PidError> {
        if !self.live {
            return Ok(());
        }
        let zero = self.engine.upload_constant_force(cap, self.constant, 0.0, 0.0, Duration::Ms(EFFECT_MS), 1.0);
        self.engine.device_control(cap, DeviceControl::StopAllEffects)?;
        self.live = false;
        self.governor.fed = None;
        self.started = [false; 3];
        self.current.roll = 0.0;
        self.current.pitch = 0.0;
        zero
    }

    /// Tries every step whatever became of the ones before.
    fn shutdown(&mut self, cap: &mut dyn UsbDeviceCap) -> Result<(), PidError> {
        let zero = self.engine.upload_constant_force(cap, self.constant, 0.0, 0.0, Duration::Ms(EFFECT_MS), 1.0);
        let stop = self.engine.device_control(cap, DeviceControl::StopAllEffects);
        let disable = self.engine.device_control(cap, DeviceControl::DisableActuators);
        self.live = stop.is_err();
        self.armed = disable.is_err();
        self.governor.fed = None;
        self.started = [false; 3];
        self.current.roll = 0.0;
        self.current.pitch = 0.0;
        stop.and(disable).and(zero)
    }
}

/// An HID interface of the configuration.
struct Candidate {
    number: u8,
    report_len: u16,
    input: Option<EndpointDesc>,
    output: Option<EndpointDesc>,
}

pub struct FlightStick {
    input: u8,
    buf: Vec<u8>,
    controls: Controls,
    state: FlightStickState,
    force: Result<Force, PidError>,
}

impl FlightStick {
    /// Reads the live descriptors, stops the motors and prepares the effects. A base that
    /// refuses the last part still attaches for input: see `force_error`. The caller owns a
    /// device whose active endpoints are configured, and calls `shutdown` before letting go.
    pub fn attach(cap: &mut dyn UsbDeviceCap) -> Result<Self, UsbError> {
        let device = cap.device_desc();
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut selected = false;
        usb::walk_config(cap.config_desc(), |item| match item {
            ConfigItem::Interface(i) => {
                selected = matches_interface(device.vendor, device.product, i);
                if selected {
                    candidates.push(Candidate { number: i.number, report_len: 0, input: None, output: None });
                }
            }
            ConfigItem::Other { kind: usb::DESC_HID, body } if selected && body.len() >= 6 => {
                let report = body[6..].chunks_exact(3).take(usize::from(body[5])).find(|e| e[0] == usb::DESC_HID_REPORT);
                if let (Some(c), Some(e)) = (candidates.last_mut(), report) {
                    c.report_len = u16::from_le_bytes([e[1], e[2]]);
                }
            }
            ConfigItem::Endpoint(ep) if selected => {
                if let Some(c) = candidates.last_mut() {
                    if ep.is_interrupt_in() {
                        c.input.get_or_insert(ep);
                    } else if ep.is_interrupt_out() {
                        c.output.get_or_insert(ep);
                    }
                }
            }
            _ => {}
        });
        for c in candidates {
            let Some(input) = c.input.filter(|_| (1..=MAX_DESC_BYTES).contains(&usize::from(c.report_len))) else { continue };
            let mut bytes = vec![0; usize::from(c.report_len)];
            let setup = SetupPacket::hid_get_report_descriptor(c.number, c.report_len);
            if cap.control_transfer(setup, &mut bytes, 1000)? != bytes.len() {
                return Err(UsbError::Io);
            }
            let Ok(map) = parse_report_descriptor(&bytes) else { continue };
            let packet = usize::from(input.max_packet_size());
            let Some(controls) = Controls::from_map(&map).filter(|v| v.bytes <= packet) else { continue };
            let output = c.output.map(|ep| (ep.address, usize::from(ep.max_packet_size())));
            let force = PidEngine::from_map(&map, c.number, output).ok_or(PidError::Unsupported).and_then(|e| Force::bring_up(e, cap));
            if let Err(PidError::Usb(UsbError::Disconnected)) = force {
                return Err(UsbError::Disconnected);
            }
            return Ok(Self { input: input.address, buf: vec![0; packet], controls, state: FlightStickState::default(), force });
        }
        Err(UsbError::InvalidArg)
    }

    pub fn supports_force(&self) -> bool {
        self.force.is_ok()
    }

    /// Why the base is input only.
    pub fn force_error(&self) -> Option<PidError> {
        self.force.as_ref().err().copied()
    }

    pub fn has_twist(&self) -> bool {
        self.controls.axes[Z].is_some() || self.controls.axes[RZ].is_some()
    }

    pub fn has_aux(&self, axis: AuxAxis) -> bool {
        let axes = &self.controls.axes;
        match axis {
            AuxAxis::Z => axes[Z].is_some() && axes[RZ].is_some(),
            AuxAxis::Rx => axes[3].is_some(),
            AuxAxis::Ry => axes[4].is_some(),
            AuxAxis::Slider => axes[6].is_some(),
            AuxAxis::Dial => axes[7].is_some(),
        }
    }

    /// The watchdog, then one interrupt transaction. `None` when no input or
    /// PID state report came. `now_ms` is monotonic, and the one clock for `command` too.
    pub fn poll(&mut self, cap: &mut dyn UsbDeviceCap, now_ms: u64) -> Result<Option<FlightStickState>, UsbError> {
        if !cap.is_connected() {
            return Err(UsbError::Disconnected);
        }
        if let Ok(force) = &mut self.force {
            if force.must_stop(now_ms) {
                force.release(cap).map_err(usb_error)?;
            }
        }
        let len = match cap.interrupt_in(self.input, &mut self.buf, 1) {
            Ok(len) => len,
            Err(UsbError::Timeout) => return Ok(None),
            Err(e) => return Err(e),
        };
        let packet = self.buf.get(..len).ok_or(UsbError::Overflow)?;
        if let Some(state) = self.controls.decode(packet, &self.state) {
            self.state = state;
        } else if let Some(pid) = self.force.as_ref().ok().and_then(|f| f.engine.decode_pid_state(packet)) {
            self.state.pid_state = pid;
        } else {
            return Ok(None);
        }
        Ok(Some(self.state))
    }

    /// Sets the whole force. Repeat it within the hold time to keep it. After an error the
    /// device's state is unknown: `shutdown`, then attach again.
    pub fn command(&mut self, cap: &mut dyn UsbDeviceCap, command: FfbCommand, now_ms: u64) -> Result<(), UsbError> {
        let force = self.force.as_mut().map_err(|e| usb_error(*e))?;
        force.command(cap, command, now_ms).map_err(usb_error)
    }

    /// The part of full torque that a force of 1 makes, 0..1. Above `DEFAULT_FORCE_LIMIT`
    /// only on the pilot's own request.
    pub fn set_force_limit(&mut self, cap: &mut dyn UsbDeviceCap, limit: f32) -> Result<(), UsbError> {
        let force = self.force.as_mut().map_err(|e| usb_error(*e))?;
        if !(0.0..=1.0).contains(&limit) {
            return Err(UsbError::InvalidArg);
        }
        force.engine.set_device_gain(cap, limit, limit).map_err(usb_error)?;
        force.governor.limit = limit;
        Ok(())
    }

    pub fn force_limit(&self) -> f32 {
        self.force.as_ref().map_or(0.0, |f| f.governor.limit)
    }

    /// Reverses the push along an axis, for firmware with the opposite sign. The input axes
    /// keep theirs. Stops a running force first, so that no push flips under the pilot's hand.
    pub fn set_inversion(&mut self, cap: &mut dyn UsbDeviceCap, roll: bool, pitch: bool) -> Result<(), UsbError> {
        let force = self.force.as_mut().map_err(|e| usb_error(*e))?;
        force.release(cap).map_err(usb_error)?;
        force.governor.invert = [roll, pitch];
        Ok(())
    }

    /// Stops all effects and disables the motors. Tries both even when one fails.
    pub fn shutdown(&mut self, cap: &mut dyn UsbDeviceCap) -> Result<(), UsbError> {
        match &mut self.force {
            Ok(force) => force.shutdown(cap).map_err(usb_error),
            Err(_) => Ok(()),
        }
    }
}

#[cfg(test)]
#[path = "moza_ab9/tests.rs"]
mod tests;
