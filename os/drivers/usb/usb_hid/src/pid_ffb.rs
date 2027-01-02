//! Force feedback over USB-IF PID 1.0 (HID usage page 0x0F) for devices that manage their
//! own effect memory. Every report ID, field position, range and selector comes from the live
//! report descriptor, resolved once by `PidEngine::from_map`. Sending an update allocates nothing.
//!
//! Forces use the HID axes: +x is right, +y is toward the user.

use crate::report_desc::{extract_bits, insert_bits, FieldKind, HidField, HidReportMap};
use alloc::vec::Vec;
use makepad_os_core::{
    safe_hw::{UsbDeviceCap, UsbError},
    usb::SetupPacket,
};

/// The longest report the engine sends or reads, with its ID byte.
pub const MAX_PID_REPORT: usize = 128;
const IO_MS: u32 = 50;

const fn pid(usage: u16) -> u32 {
    0x0f_0000 | usage as u32
}

const SET_EFFECT: u32 = pid(0x21);
const EFFECT_BLOCK: u32 = pid(0x22);
const BLOCK_OFFSET: u32 = pid(0x23);
const EFFECT_TYPE: u32 = pid(0x25);
const DURATION: u32 = pid(0x50);
const GAIN: u32 = pid(0x52);
const TRIGGER_BUTTON: u32 = pid(0x53);
const TRIGGER_REPEAT: u32 = pid(0x54);
const AXES_ENABLE: u32 = pid(0x55);
const DIRECTION_ENABLE: u32 = pid(0x56);
const DIRECTION: u32 = pid(0x57);
const SET_CONDITION: u32 = pid(0x5f);
const SET_PERIODIC: u32 = pid(0x6e);
const MAGNITUDE: u32 = pid(0x70);
const SET_CONSTANT: u32 = pid(0x73);
const SET_RAMP: u32 = pid(0x74);
const EFFECT_OPERATION_REPORT: u32 = pid(0x77);
const EFFECT_OPERATION: u32 = pid(0x78);
const LOOP_COUNT: u32 = pid(0x7c);
const DEVICE_GAIN_REPORT: u32 = pid(0x7d);
const DEVICE_GAIN: u32 = pid(0x7e);
const BLOCK_LOAD: u32 = pid(0x89);
const LOAD_STATUS: u32 = pid(0x8b);
const LOAD_SUCCESS: u32 = pid(0x8c);
const LOAD_FULL: u32 = pid(0x8d);
const BLOCK_FREE: u32 = pid(0x90);
const STATE: u32 = pid(0x92);
const DEVICE_CONTROL: u32 = pid(0x96);
const CREATE_EFFECT: u32 = pid(0xab);
const AXIS_X: u32 = 0x1_0030;
const AXIS_Y: u32 = 0x1_0031;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PidError {
    /// The descriptor has no report or selector for this.
    Unsupported,
    /// No room in the device's effect memory.
    Full,
    /// The device could not create the effect.
    LoadFailed,
    InvalidArg,
    Usb(UsbError),
}

impl From<UsbError> for PidError {
    fn from(e: UsbError) -> Self {
        Self::Usb(e)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceControl {
    EnableActuators,
    DisableActuators,
    StopAllEffects,
    /// Clears all effects from the device, and enables its actuators.
    DeviceReset,
    Pause,
    Continue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectType {
    Constant,
    Ramp,
    Periodic(Wave),
    Condition(Condition),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wave {
    Square,
    Sine,
    Triangle,
    SawUp,
    SawDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Condition {
    Spring,
    Damper,
    Inertia,
    Friction,
}

impl EffectType {
    const fn usage(self) -> u32 {
        pid(match self {
            Self::Constant => 0x26,
            Self::Ramp => 0x27,
            Self::Periodic(wave) => 0x30 + wave as u16,
            Self::Condition(kind) => 0x40 + kind as u16,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectOp {
    Start,
    /// Stops every other effect first.
    StartSolo,
    Stop,
}

/// Zero milliseconds is no duration at all, and is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Duration {
    Infinite,
    Ms(u32),
}

/// Fractions of full scale: offset -1..1, the rest 0..1 except the coefficients, which may
/// be negative where the device declares a signed range.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ConditionParams {
    pub center: f32,
    pub positive_coefficient: f32,
    pub negative_coefficient: f32,
    pub positive_saturation: f32,
    pub negative_saturation: f32,
    pub dead_band: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeriodicParams {
    /// 0..1
    pub magnitude: f32,
    /// -1..1
    pub offset: f32,
    /// The part of a turn the wave starts at, 0..1.
    pub phase: f32,
    pub period_ms: u32,
    pub duration: Duration,
    pub gain: f32,
}

/// The names a device allocated. Only the engine that created an effect takes its block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectBlock(u8);

impl EffectBlock {
    pub fn index(self) -> u8 {
        self.0
    }
}

/// A flag the device does not report stays false.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PidDeviceState {
    pub paused: bool,
    pub actuators_enabled: bool,
    /// Set while the safety switch lets the motors run.
    pub safety_switch: bool,
    pub actuator_override: bool,
    pub actuator_power: bool,
    pub effect_playing: bool,
    pub effect_block_index: u8,
}

/// One value of a report, relative to the byte after the report ID.
#[derive(Clone, Copy)]
struct Slot {
    bit: u16,
    size: u8,
    field: HidField,
}

/// A fraction as a step count, to the nearest.
fn steps(v: f32) -> i32 {
    (if v < 0.0 { v - 0.5 } else { v + 0.5 }) as i32
}

impl Slot {
    fn put(&self, body: &mut [u8], value: i32) {
        // The slot was checked against the report's length when it was resolved.
        let _ = insert_bits(body, self.bit, self.size, value);
    }

    fn get(&self, body: &[u8]) -> Option<i32> {
        extract_bits(body, self.bit, self.size, self.field.logical_min < 0)
    }

    fn clamped(&self, body: &mut [u8], value: i32) {
        self.put(body, value.clamp(self.field.logical_min, self.field.logical_max));
    }

    /// 0..1 on the positive half of the range.
    fn unsigned(&self, body: &mut [u8], v: f32) {
        self.clamped(body, steps(unit(v) * self.field.logical_max as f32));
    }

    /// -1..1, centered on zero or on the middle of an unsigned range.
    fn signed(&self, body: &mut [u8], v: f32) {
        let (min, max) = (self.field.logical_min, self.field.logical_max);
        let v = if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
        let raw = if min < 0 {
            steps(v * max as f32)
        } else {
            let half = (max - min) as f32 / 2.0;
            min + steps(half + v * half)
        };
        self.clamped(body, raw);
    }

    fn all_ones(&self) -> i32 {
        (u32::MAX >> (32 - u32::from(self.size))) as i32
    }

    /// HID's Null: a value outside the logical range.
    fn null(&self, body: &mut [u8]) {
        self.put(body, if self.field.logical_min > 0 { 0 } else { self.all_ones() });
    }

    /// Milliseconds in the field's declared unit. Without one, milliseconds are assumed.
    fn time(&self, body: &mut [u8], ms: u32) {
        let seconds = self.field.unit >> 12 & 0xf == 1;
        let exponent = if seconds { i32::from(self.field.unit_exponent) } else { -3 };
        let mut v = u64::from(ms);
        for _ in exponent..-3 {
            v = v.saturating_mul(10);
        }
        for _ in -3..exponent {
            v = v.div_ceil(10);
        }
        let (logical, physical) = (self.field.logical_max, self.field.physical_max);
        if physical > 0 && logical > 0 {
            v = v.saturating_mul(logical as u64) / physical as u64;
        }
        // All ones means forever, so a long time stops short of it.
        let top = i64::from(self.field.logical_max).min(i64::from(self.all_ones() as u32) - 1);
        self.put(body, v.clamp(1, top.max(1) as u64) as i32);
    }

    /// A whole turn is the declared physical range where that is one, else the logical range.
    fn angle(&self, body: &mut [u8], degrees: f32) {
        let f = &self.field;
        let mut scale = 1.0;
        for _ in f.unit_exponent..0 {
            scale /= 10.0;
        }
        for _ in 0..f.unit_exponent {
            scale *= 10.0;
        }
        let (lo, hi) = (f.physical_min as f32 * scale, f.physical_max as f32 * scale);
        let (lo, hi) = if f.unit == 0x14 && (300.0..=361.0).contains(&(hi - lo)) { (lo, hi) } else { (0.0, 360.0) };
        let part = (degrees - lo) / (hi - lo);
        self.clamped(body, f.logical_min + steps(part * (f.logical_max as f32 - f.logical_min as f32)));
    }
}

/// NaN and infinities are no force at all.
fn unit(v: f32) -> f32 {
    if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }
}

fn put(slot: &Option<Slot>, body: &mut [u8], write: impl FnOnce(&Slot, &mut [u8])) {
    if let Some(slot) = slot {
        write(slot, body);
    }
}

/// A selector: a position in an array item's usage list, or a bit of its own.
#[derive(Clone, Copy)]
enum Choice {
    Value(Slot, i32),
    Bit(Slot),
}

impl Choice {
    fn put(&self, body: &mut [u8]) {
        match self {
            Self::Value(slot, v) => slot.put(body, *v),
            Self::Bit(slot) => slot.put(body, 1),
        }
    }
}

#[derive(Clone, Copy)]
struct Report {
    kind: FieldKind,
    id: u8,
    /// With the ID byte.
    bytes: usize,
    prefix: usize,
}

/// The data fields of one report collection, during discovery.
struct Scope<'a> {
    map: &'a HidReportMap,
    collection: u32,
    report: Report,
}

impl<'a> Scope<'a> {
    /// The first report of `collection` in one of `kinds`, tried in order.
    fn find(map: &'a HidReportMap, collection: u32, kinds: &[FieldKind]) -> Option<Self> {
        let field = kinds.iter().find_map(|&kind| {
            map.fields.iter().find(|f| f.kind == kind && f.flags & 1 == 0 && map.is_within(f, collection))
        })?;
        let bytes = map.report_bytes(field.kind, field.report_id).filter(|&n| n <= MAX_PID_REPORT)?;
        let report = Report { kind: field.kind, id: field.report_id, bytes, prefix: usize::from(map.uses_report_ids) };
        Some(Self { map, collection, report })
    }

    fn fields(&self) -> impl Iterator<Item = &'a HidField> + '_ {
        let Report { kind, id, .. } = self.report;
        self.map.fields.iter().filter(move |f| {
            f.kind == kind && f.report_id == id && f.flags & 1 == 0 && self.map.is_within(f, self.collection)
        })
    }

    fn slots_in(&self, within: Option<u32>) -> impl Iterator<Item = (u32, Slot)> + '_ {
        self.fields().filter(move |f| f.flags & 2 != 0 && within.is_none_or(|c| self.map.is_within(f, c))).flat_map(move |f| {
            (0..f.count).filter_map(move |i| {
                let bit = f.bit_offset + i * u16::from(f.bit_size);
                Some((self.map.usage(f, usize::from(i), false)?, Slot { bit, size: f.bit_size, field: *f }))
            })
        })
    }

    fn slot(&self, usage: u32) -> Option<Slot> {
        self.slots_in(None).find(|(u, _)| *u == usage).map(|(_, s)| s)
    }

    fn choice(&self, within: u32, usage: u32) -> Option<Choice> {
        let arrays = self.fields().filter(|f| f.flags & 2 == 0 && self.map.is_within(f, within));
        for f in arrays {
            let span = usize::try_from(i64::from(f.logical_max) - i64::from(f.logical_min)).ok()?;
            let known = usize::from(f.usage_len).max(usize::from(f.usage_max - f.usage_min) + 1);
            if let Some(i) = (0..known.min(span + 1)).find(|&i| self.map.usage(f, i, false) == Some(usage)) {
                let slot = Slot { bit: f.bit_offset, size: f.bit_size, field: *f };
                return Some(Choice::Value(slot, f.logical_min + i as i32));
            }
        }
        self.slots_in(Some(within)).find(|(u, _)| *u == usage).map(|(_, s)| Choice::Bit(s))
    }
}

const TYPES: usize = 11;

const EFFECT_TYPES: [EffectType; TYPES] = [
    EffectType::Constant,
    EffectType::Ramp,
    EffectType::Periodic(Wave::Square),
    EffectType::Periodic(Wave::Sine),
    EffectType::Periodic(Wave::Triangle),
    EffectType::Periodic(Wave::SawUp),
    EffectType::Periodic(Wave::SawDown),
    EffectType::Condition(Condition::Spring),
    EffectType::Condition(Condition::Damper),
    EffectType::Condition(Condition::Inertia),
    EffectType::Condition(Condition::Friction),
];

fn type_choices(scope: &Scope<'_>) -> [Option<Choice>; TYPES] {
    EFFECT_TYPES.map(|t| scope.choice(EFFECT_TYPE, t.usage()))
}

fn choice_of(choices: &[Option<Choice>; TYPES], kind: EffectType) -> Result<Choice, PidError> {
    EFFECT_TYPES.iter().position(|t| *t == kind).and_then(|i| choices[i]).ok_or(PidError::Unsupported)
}

#[derive(Clone, Copy)]
enum Direction {
    /// One angle, clockwise from straight ahead (-y).
    Polar(Slot),
    /// A unit vector.
    Cartesian(Slot, Slot),
}

struct SetEffect {
    report: Report,
    block: Slot,
    types: [Option<Choice>; TYPES],
    duration: Slot,
    gain: Option<Slot>,
    trigger_button: Option<Slot>,
    trigger_repeat: Option<Slot>,
    axes: [Option<Slot>; 2],
    direction_enable: Option<Slot>,
    direction: Option<Direction>,
    /// The parameter block offsets that name x and y: their order in Axes Enable.
    axis_index: [i32; 2],
}

struct Magnitude {
    report: Report,
    block: Slot,
    magnitude: Slot,
}

struct Ramp {
    report: Report,
    block: Slot,
    start: Slot,
    end: Slot,
}

struct SetCondition {
    report: Report,
    block: Slot,
    axis: Slot,
    center: Slot,
    coefficients: [Slot; 2],
    saturations: [Option<Slot>; 2],
    dead_band: Option<Slot>,
}

struct Periodic {
    report: Report,
    block: Slot,
    magnitude: Slot,
    offset: Option<Slot>,
    phase: Option<Slot>,
    period: Slot,
}

struct Operation {
    report: Report,
    block: Slot,
    ops: [Choice; 3],
    loops: Option<Slot>,
}

struct Load {
    report: Report,
    block: Slot,
    success: Choice,
    full: Option<Choice>,
}

struct State {
    report: Report,
    flags: [Option<Slot>; 6],
    block: Option<Slot>,
}

/// The parameters of the last Set Effect Report, so an unchanged one is not sent again.
#[derive(Clone, Copy, PartialEq)]
struct Sent {
    duration: Duration,
    gain: f32,
    degrees: Option<f32>,
}

struct Effect {
    block: EffectBlock,
    kind: EffectType,
    sent: Option<Sent>,
}

pub struct PidEngine {
    interface: u8,
    /// The interrupt OUT endpoint and its packet size. Without one, or for a report longer
    /// than a packet, output reports go through SET_REPORT.
    output: Option<(u8, usize)>,
    controls: (Report, [Option<Choice>; 6]),
    gain: Option<(Report, Slot)>,
    create: (Report, [Option<Choice>; TYPES]),
    load: Load,
    free: Option<(Report, Slot)>,
    set_effect: SetEffect,
    operation: Operation,
    constant: Option<Magnitude>,
    ramp: Option<Ramp>,
    condition: Option<SetCondition>,
    periodic: Option<Periodic>,
    state: Option<State>,
    effects: Vec<Effect>,
}

const OUT: &[FieldKind] = &[FieldKind::Output, FieldKind::Feature];

impl PidEngine {
    /// `None` when the descriptor lacks what creating, running and stopping an effect needs.
    /// `output` is the interface's interrupt OUT endpoint and its packet size.
    pub fn from_map(map: &HidReportMap, interface: u8, output: Option<(u8, usize)>) -> Option<Self> {
        let controls = Scope::find(map, DEVICE_CONTROL, OUT)?;
        let control = |usage| controls.choice(DEVICE_CONTROL, pid(usage));
        // Without a way to stop it, a motor is never started.
        let stop = control(0x99)?;
        let gain = Scope::find(map, DEVICE_GAIN_REPORT, OUT).and_then(|s| Some((s.report, s.slot(DEVICE_GAIN)?)));
        let create = Scope::find(map, CREATE_EFFECT, &[FieldKind::Feature, FieldKind::Output])?;
        let load = Scope::find(map, BLOCK_LOAD, &[FieldKind::Feature])?;
        let free = Scope::find(map, BLOCK_FREE, OUT).and_then(|s| Some((s.report, s.slot(EFFECT_BLOCK)?)));
        let effect = Scope::find(map, SET_EFFECT, OUT)?;
        let operation = Scope::find(map, EFFECT_OPERATION_REPORT, OUT)?;
        let op = |usage| operation.choice(EFFECT_OPERATION, pid(usage));

        let axis = |usage| effect.slots_in(Some(AXES_ENABLE)).filter(|(u, _)| u >> 16 == 1).enumerate().find(|(_, (u, _))| *u == usage);
        let axes = [axis(AXIS_X), axis(AXIS_Y)];
        let direction = {
            let find = |usage| effect.slots_in(Some(DIRECTION)).find(|(u, _)| *u == usage).map(|(_, s)| s);
            match (find(AXIS_X), find(AXIS_Y)) {
                (Some(x), Some(y)) if x.field.logical_min < 0 && y.field.logical_min < 0 => Some(Direction::Cartesian(x, y)),
                _ => effect.slots_in(Some(DIRECTION)).next().map(|(_, s)| Direction::Polar(s)),
            }
        };
        Some(Self {
            interface,
            output,
            controls: (controls.report, [control(0x97), control(0x98), Some(stop), control(0x9a), control(0x9b), control(0x9c)]),
            gain,
            create: (create.report, type_choices(&create)),
            load: Load {
                report: load.report,
                block: load.slot(EFFECT_BLOCK)?,
                success: load.choice(LOAD_STATUS, LOAD_SUCCESS)?,
                full: load.choice(LOAD_STATUS, LOAD_FULL),
            },
            free,
            set_effect: SetEffect {
                report: effect.report,
                block: effect.slot(EFFECT_BLOCK)?,
                types: type_choices(&effect),
                duration: effect.slot(DURATION)?,
                gain: effect.slot(GAIN),
                trigger_button: effect.slot(TRIGGER_BUTTON),
                trigger_repeat: effect.slot(TRIGGER_REPEAT),
                axis_index: [axes[0].map_or(0, |(i, _)| i as i32), axes[1].map_or(1, |(i, _)| i as i32)],
                axes: axes.map(|a| a.map(|(_, (_, s))| s)),
                direction_enable: effect.slot(DIRECTION_ENABLE),
                direction,
            },
            operation: Operation {
                report: operation.report,
                block: operation.slot(EFFECT_BLOCK)?,
                ops: [op(0x79)?, op(0x7a).or_else(|| op(0x79))?, op(0x7b)?],
                loops: operation.slot(LOOP_COUNT),
            },
            constant: Scope::find(map, SET_CONSTANT, OUT)
                .and_then(|s| Some(Magnitude { report: s.report, block: s.slot(EFFECT_BLOCK)?, magnitude: s.slot(MAGNITUDE)? })),
            ramp: Scope::find(map, SET_RAMP, OUT).and_then(|s| {
                Some(Ramp { report: s.report, block: s.slot(EFFECT_BLOCK)?, start: s.slot(pid(0x75))?, end: s.slot(pid(0x76))? })
            }),
            condition: Scope::find(map, SET_CONDITION, OUT).and_then(|s| {
                Some(SetCondition {
                    report: s.report,
                    block: s.slot(EFFECT_BLOCK)?,
                    axis: s.slot(BLOCK_OFFSET)?,
                    center: s.slot(pid(0x60))?,
                    coefficients: [s.slot(pid(0x61))?, s.slot(pid(0x62))?],
                    saturations: [s.slot(pid(0x63)), s.slot(pid(0x64))],
                    dead_band: s.slot(pid(0x65)),
                })
            }),
            periodic: Scope::find(map, SET_PERIODIC, OUT).and_then(|s| {
                Some(Periodic {
                    report: s.report,
                    block: s.slot(EFFECT_BLOCK)?,
                    magnitude: s.slot(MAGNITUDE)?,
                    offset: s.slot(pid(0x6f)),
                    phase: s.slot(pid(0x71)),
                    period: s.slot(pid(0x72))?,
                })
            }),
            state: Scope::find(map, STATE, &[FieldKind::Input]).map(|s| State {
                report: s.report,
                flags: [0x9f, 0xa0, 0xa4, 0xa5, 0xa6, 0x94].map(|u| s.slot(pid(u))),
                block: s.slot(EFFECT_BLOCK),
            }),
            effects: Vec::new(),
        })
    }

    pub fn supports(&self, kind: EffectType) -> bool {
        choice_of(&self.create.1, kind).is_ok()
            && choice_of(&self.set_effect.types, kind).is_ok()
            && match kind {
                EffectType::Constant => self.constant.is_some() && self.set_effect.direction.is_some(),
                EffectType::Ramp => self.ramp.is_some(),
                EffectType::Periodic(_) => self.periodic.is_some(),
                EffectType::Condition(_) => self.condition.is_some(),
            }
    }

    pub fn supports_control(&self, op: DeviceControl) -> bool {
        self.controls.1[op as usize].is_some()
    }

    pub fn has_device_gain(&self) -> bool {
        self.gain.is_some()
    }

    /// Fills and sends one report. `fill` gets the bytes after the report ID, all zero.
    fn send(&self, cap: &mut dyn UsbDeviceCap, report: Report, fill: impl FnOnce(&mut [u8])) -> Result<(), PidError> {
        let mut buf = [0; MAX_PID_REPORT];
        let buf = &mut buf[..report.bytes];
        if report.prefix != 0 {
            buf[0] = report.id;
        }
        fill(&mut buf[report.prefix..]);
        let sent = match self.output {
            Some((ep, packet)) if report.kind == FieldKind::Output && report.bytes <= packet => cap.interrupt_out(ep, buf, IO_MS)?,
            _ => {
                // HID report types: 2 is output, 3 is feature.
                let kind = if report.kind == FieldKind::Output { 2 } else { 3 };
                cap.control_transfer(SetupPacket::hid_set_report(self.interface, kind, report.id, report.bytes as u16), buf, IO_MS)?
            }
        };
        if sent == report.bytes { Ok(()) } else { Err(PidError::Usb(UsbError::Io)) }
    }

    pub fn device_control(&mut self, cap: &mut dyn UsbDeviceCap, op: DeviceControl) -> Result<(), PidError> {
        let (report, choices) = &self.controls;
        let choice = choices[op as usize].ok_or(PidError::Unsupported)?;
        self.send(cap, *report, |b| choice.put(b))?;
        if op == DeviceControl::DeviceReset {
            self.effects.clear();
        }
        Ok(())
    }

    /// Scales every effect: 0..1, never more than `ceiling`, so a fraction of a step is dropped.
    pub fn set_device_gain(&self, cap: &mut dyn UsbDeviceCap, gain: f32, ceiling: f32) -> Result<(), PidError> {
        let (report, slot) = self.gain.ok_or(PidError::Unsupported)?;
        let raw = (unit(gain).min(unit(ceiling)) * slot.field.logical_max as f32) as i32;
        self.send(cap, report, |b| slot.clamped(b, raw))
    }

    pub fn create_effect(&mut self, cap: &mut dyn UsbDeviceCap, kind: EffectType) -> Result<EffectBlock, PidError> {
        if !self.supports(kind) {
            return Err(PidError::Unsupported);
        }
        let choice = choice_of(&self.create.1, kind)?;
        self.send(cap, self.create.0, |b| choice.put(b))?;
        let Report { id, bytes, prefix, .. } = self.load.report;
        let mut buf = [0; MAX_PID_REPORT];
        let get = SetupPacket::class_interface_in(1, 0x0300 | u16::from(id), self.interface.into(), bytes as u16);
        if cap.control_transfer(get, &mut buf[..bytes], IO_MS)? != bytes || prefix != 0 && buf[0] != id {
            return Err(PidError::Usb(UsbError::Io));
        }
        let body = &buf[prefix..bytes];
        let is = |choice: &Choice| match choice {
            Choice::Value(slot, v) => slot.get(body) == Some(*v),
            Choice::Bit(slot) => slot.get(body).is_some_and(|v| v != 0),
        };
        if !is(&self.load.success) {
            return Err(if self.load.full.as_ref().is_some_and(is) { PidError::Full } else { PidError::LoadFailed });
        }
        let block = match self.load.block.get(body).map(u8::try_from) {
            Some(Ok(v)) if v != 0 && !self.effects.iter().any(|e| e.block.0 == v) => EffectBlock(v),
            _ => return Err(PidError::LoadFailed),
        };
        self.effects.push(Effect { block, kind, sent: None });
        Ok(block)
    }

    pub fn free_effect(&mut self, cap: &mut dyn UsbDeviceCap, block: EffectBlock) -> Result<(), PidError> {
        let at = self.find(block)?;
        let (report, slot) = self.free.ok_or(PidError::Unsupported)?;
        self.send(cap, report, |b| slot.put(b, block.0.into()))?;
        self.effects.swap_remove(at);
        Ok(())
    }

    fn find(&self, block: EffectBlock) -> Result<usize, PidError> {
        self.effects.iter().position(|e| e.block == block).ok_or(PidError::InvalidArg)
    }

    /// `degrees` is a direction clockwise from straight ahead. Without one the effect acts on
    /// each axis by its own parameter block.
    fn set_effect(&mut self, cap: &mut dyn UsbDeviceCap, at: usize, next: Sent) -> Result<(), PidError> {
        let Effect { block, kind, sent } = self.effects[at];
        if sent == Some(next) {
            return Ok(());
        }
        if next.duration == Duration::Ms(0) {
            return Err(PidError::InvalidArg);
        }
        let s = &self.set_effect;
        let choice = choice_of(&s.types, kind)?;
        self.send(cap, s.report, |b| {
            s.block.put(b, block.0.into());
            choice.put(b);
            match next.duration {
                // 0xFFFF in a 16-bit field. Zero would end the effect at once.
                Duration::Infinite => s.duration.put(b, s.duration.all_ones()),
                Duration::Ms(ms) => s.duration.time(b, ms),
            }
            put(&s.gain, b, |g, b| g.unsigned(b, next.gain));
            put(&s.trigger_button, b, |t, b| t.null(b));
            put(&s.trigger_repeat, b, |t, b| t.null(b));
            for axis in &s.axes {
                put(axis, b, |a, b| a.put(b, 1));
            }
            if let Some(degrees) = next.degrees {
                put(&s.direction_enable, b, |d, b| d.put(b, 1));
                match &s.direction {
                    Some(Direction::Polar(angle)) => angle.angle(b, degrees),
                    Some(Direction::Cartesian(x, y)) => {
                        let (dx, dy) = heading(degrees);
                        x.signed(b, dx);
                        y.signed(b, dy);
                    }
                    None => {}
                }
            }
        })?;
        self.effects[at].sent = Some(next);
        Ok(())
    }

    /// A push along (`fx`, `fy`), each -1..1. The vector's length is limited to 1, its
    /// direction kept.
    pub fn upload_constant_force(
        &mut self, cap: &mut dyn UsbDeviceCap, block: EffectBlock, fx: f32, fy: f32, duration: Duration, gain: f32,
    ) -> Result<(), PidError> {
        let at = self.find(block)?;
        if self.effects[at].kind != EffectType::Constant {
            return Err(PidError::InvalidArg);
        }
        let (magnitude, degrees) = polar(fx, fy);
        // No force has no direction: it keeps the last one, and the effect report is not resent.
        let degrees = degrees.or(self.effects[at].sent.and_then(|s| s.degrees)).unwrap_or(0.0);
        self.set_effect(cap, at, Sent { duration, gain: unit(gain), degrees: Some(degrees) })?;
        let c = self.constant.as_ref().ok_or(PidError::Unsupported)?;
        self.send(cap, c.report, |b| {
            c.block.put(b, block.0.into());
            c.magnitude.unsigned(b, magnitude);
        })
    }

    /// `axis` 0 is x (roll), 1 is y (pitch). An axis never uploaded has no force.
    pub fn upload_condition(
        &mut self, cap: &mut dyn UsbDeviceCap, block: EffectBlock, kind: Condition, axis: usize, params: ConditionParams,
        duration: Duration, gain: f32,
    ) -> Result<(), PidError> {
        let at = self.find(block)?;
        if self.effects[at].kind != EffectType::Condition(kind) || axis > 1 {
            return Err(PidError::InvalidArg);
        }
        let first = self.effects[at].sent.is_none();
        self.set_effect(cap, at, Sent { duration, gain: unit(gain), degrees: None })?;
        if first {
            self.send_condition(cap, block, 1 - axis, ConditionParams::default())?;
        }
        self.send_condition(cap, block, axis, params)
    }

    fn send_condition(&self, cap: &mut dyn UsbDeviceCap, block: EffectBlock, axis: usize, p: ConditionParams) -> Result<(), PidError> {
        let c = self.condition.as_ref().ok_or(PidError::Unsupported)?;
        self.send(cap, c.report, |b| {
            c.block.put(b, block.0.into());
            c.axis.put(b, self.set_effect.axis_index[axis]);
            c.center.signed(b, p.center);
            for (slot, v) in c.coefficients.iter().zip([p.positive_coefficient, p.negative_coefficient]) {
                if slot.field.logical_min < 0 { slot.signed(b, v) } else { slot.unsigned(b, v) }
            }
            for (slot, v) in c.saturations.iter().zip([p.positive_saturation, p.negative_saturation]) {
                put(slot, b, |s, b| s.unsigned(b, v));
            }
            put(&c.dead_band, b, |s, b| s.unsigned(b, p.dead_band));
        })
    }

    /// A wave along `degrees`, clockwise from straight ahead.
    pub fn upload_periodic(
        &mut self, cap: &mut dyn UsbDeviceCap, block: EffectBlock, wave: Wave, degrees: f32, p: PeriodicParams,
    ) -> Result<(), PidError> {
        let at = self.find(block)?;
        if self.effects[at].kind != EffectType::Periodic(wave) || !degrees.is_finite() || p.period_ms == 0 {
            return Err(PidError::InvalidArg);
        }
        self.set_effect(cap, at, Sent { duration: p.duration, gain: unit(p.gain), degrees: Some(turn(degrees)) })?;
        let s = self.periodic.as_ref().ok_or(PidError::Unsupported)?;
        self.send(cap, s.report, |b| {
            s.block.put(b, block.0.into());
            s.magnitude.unsigned(b, p.magnitude);
            put(&s.offset, b, |o, b| o.signed(b, p.offset));
            put(&s.phase, b, |o, b| o.angle(b, unit(p.phase) * 360.0));
            s.period.time(b, p.period_ms);
        })
    }

    /// From `start` to `end` (-1..1) along `degrees`. A ramp has to end: PID 1.0 section 5.7.
    pub fn upload_ramp(
        &mut self, cap: &mut dyn UsbDeviceCap, block: EffectBlock, start: f32, end: f32, degrees: f32, duration_ms: u32, gain: f32,
    ) -> Result<(), PidError> {
        let at = self.find(block)?;
        if self.effects[at].kind != EffectType::Ramp || !degrees.is_finite() || duration_ms == 0 {
            return Err(PidError::InvalidArg);
        }
        self.set_effect(cap, at, Sent { duration: Duration::Ms(duration_ms), gain: unit(gain), degrees: Some(turn(degrees)) })?;
        let r = self.ramp.as_ref().ok_or(PidError::Unsupported)?;
        self.send(cap, r.report, |b| {
            r.block.put(b, block.0.into());
            for (slot, v) in [(&r.start, start), (&r.end, end)] {
                if slot.field.logical_min < 0 { slot.signed(b, v) } else { slot.unsigned(b, v) }
            }
        })
    }

    pub fn effect_operation(&self, cap: &mut dyn UsbDeviceCap, block: EffectBlock, op: EffectOp, loops: u8) -> Result<(), PidError> {
        self.find(block)?;
        let o = &self.operation;
        self.send(cap, o.report, |b| {
            o.block.put(b, block.0.into());
            o.ops[op as usize].put(b);
            put(&o.loops, b, |l, b| l.clamped(b, loops.into()));
        })
    }

    /// `None` when the packet is another report, or a short one.
    pub fn decode_pid_state(&self, packet: &[u8]) -> Option<PidDeviceState> {
        let State { report, flags, block } = self.state.as_ref()?;
        if packet.len() < report.bytes || report.prefix != 0 && packet[0] != report.id {
            return None;
        }
        let body = &packet[report.prefix..report.bytes];
        let on = |i: usize| flags[i].and_then(|s| s.get(body)).is_some_and(|v| v != 0);
        Some(PidDeviceState {
            paused: on(0),
            actuators_enabled: on(1),
            safety_switch: on(2),
            actuator_override: on(3),
            actuator_power: on(4),
            effect_playing: on(5),
            effect_block_index: block.and_then(|s| s.get(body)).map_or(0, |v| v as u8),
        })
    }
}

fn turn(degrees: f32) -> f32 {
    // Whole turns by hand: the float remainder is a library call.
    let rest = degrees - (degrees / 360.0) as i64 as f32 * 360.0;
    if rest < 0.0 { rest + 360.0 } else { rest }
}

/// The length of (`x`, `y`), at most 1, and where it points. `None` for no length. Either
/// value being no number makes it no force.
fn polar(x: f32, y: f32) -> (f32, Option<f32>) {
    if !x.is_finite() || !y.is_finite() {
        return (0.0, None);
    }
    let (x, y) = (x.clamp(-1.0, 1.0), y.clamp(-1.0, 1.0));
    let length = sqrt(x * x + y * y);
    if length == 0.0 { (0.0, None) } else { (length.min(1.0), Some(turn(atan2_degrees(x, -y)))) }
}

/// Float math the core library does not have.
fn sqrt(v: f32) -> f32 {
    if v < f32::MIN_POSITIVE {
        return 0.0;
    }
    // Halving the exponent is within 6 percent. Each step doubles the correct digits.
    let mut r = f32::from_bits((v.to_bits() >> 1) + 0x1fbd_1df5);
    for _ in 0..3 {
        r = 0.5 * (r + v / r);
    }
    r
}

fn atan2_degrees(y: f32, x: f32) -> f32 {
    use core::f32::consts::{FRAC_PI_4, PI};
    let (a, b) = (y.abs(), x.abs());
    let (low, high) = if a < b { (a, b) } else { (b, a) };
    let z = low / high;
    // The series converges fast below tan(22.5 degrees).
    let (z, base) = if z > 0.414_213_57 { ((z - 1.0) / (z + 1.0), FRAC_PI_4) } else { (z, 0.0) };
    let q = z * z;
    let octant = base + z * (1.0 + q * (-1.0 / 3.0 + q * (0.2 + q * (-1.0 / 7.0 + q * (1.0 / 9.0 - q / 11.0)))));
    let quadrant = if a < b { octant } else { PI / 2.0 - octant };
    let half = if x < 0.0 { PI - quadrant } else { quadrant };
    (if y < 0.0 { -half } else { half }) * (180.0 / PI)
}

/// The unit vector (x, y) of an angle clockwise from -y.
fn heading(degrees: f32) -> (f32, f32) {
    // Bhaskara's sine is within 0.2 percent, and exact at every multiple of 30 degrees.
    let sin = |d: f32| {
        let d = turn(d);
        let (d, sign) = if d >= 180.0 { (d - 180.0, -1.0) } else { (d, 1.0) };
        let p = d * (180.0 - d);
        sign * 4.0 * p / (40500.0 - p)
    };
    (sin(degrees), -sin(degrees + 90.0))
}

#[cfg(test)]
#[path = "pid_ffb/tests.rs"]
pub(crate) mod tests;
