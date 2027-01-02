// SPDX-License-Identifier: MIT OR Apache-2.0
//! Opt-in AGX pass and shader records for the kernel's USB trace.
#![forbid(unsafe_code)]

use super::Pipeline;
use apple_agx::{apple9::isa::apple9_stage_stats, ScissorDesc};
use makepad_hal::types::{clock_ns, Draw, Id};
use makepad_os_agx_isa::AgxStage;
use makepad_os_apple_core::apple_trace::{GpuRow, GpuSink};

fn row<const N: usize>(words: [u64; N]) -> GpuRow {
    let mut result = [0;20];
    result[..N].copy_from_slice(&words);
    result
}

// G16G §4.4.2. This only models register pressure. It never measures live warps.
fn gpr_tier(registers: u8) -> u64 {
    match registers {
        1..=18 => 64, 19..=24 => 52, 25..=28 => 48, 29..=32 => 40,
        33..=36 => 36, 37..=40 => 30, 41..=44 => 28, 45..=96 => 26, _ => 0,
    }
}

fn shader(stage: &AgxStage, kind: u64) -> GpuRow {
    // FNV-1a over the stage tag and the actual code, including its padding.
    let hash = std::iter::once(kind as u8).chain(stage.code.iter().copied())
        .fold(0xcbf29ce484222325u64, |h, byte| (h ^ byte as u64).wrapping_mul(0x100000001b3));
    let Ok(s) = apple9_stage_stats(&stage.code) else {
        // Do not invent counts if a future shader variant cannot be decoded.
        return row([0, hash]);
    };
    row([3, hash, kind, stage.registers as u64, stage.scratch_bytes as u64,
        gpr_tier(stage.registers), s.body_bytes as u64, s.instructions as u64,
        s.waits as u64, s.texture_samples as u64, s.device_loads as u64, s.branches as u64])
}

#[derive(Default)]
struct Stamp {
    after: u64,
    by: u64,
}

pub(super) struct PassTrace {
    sink: GpuSink,
    epoch: u64,
    pass: GpuRow,
    batch: GpuRow,
    details: Vec<GpuRow>,
    stamps: [Stamp; 2],
    last: u64,
}

impl PassTrace {
    pub fn begin(sink: Option<GpuSink>, sid: u32, frame: u64, id: Id, screen: bool) -> Option<Box<Self>> {
        let sink = sink?;
        let epoch = sink(0, &[0;20]);
        if epoch == 0 { return None; }
        Some(Box::new(Self {
            sink, epoch, pass: row([1, 0, sid.into(), frame, id.index.into(), id.gen.into(), screen as u64,
                0, 0, 0, clock_ns()]), batch: row([6]), details: Vec::new(), stamps: Default::default(), last: 0,
        }))
    }

    pub fn draw(&mut self, pipe: &Pipeline, first: bool, d: &Draw, scissor: &ScissorDesc) {
        let stages = pipe.facts.get_or_init(|| Box::new([shader(&pipe.bin.vertex,0), shader(&pipe.bin.fragment,1)]));
        if first {
            self.details.extend(stages.iter().copied().filter(|s| s[0] == 3));
        }
        let index = self.pass[9];
        self.pass[9] += 1;
        self.details.push(row([2, 0, index, d.pipeline.index.into(), d.pipeline.gen.into(), 0, d.index[1].into(),
            scissor.min_x.into(), scissor.min_y.into(), scissor.max_x.into(), scissor.max_y.into(),
            stages[0][1], stages[1][1]]));
    }

    pub fn read(&mut self, slot: u64, sid: u32, id: Id) {
        self.details.push(row([5, 0, self.pass[9] - 1, slot, sid.into(), id.index.into(), id.gen.into()]));
    }

    pub fn instances(&mut self, count: u64) {
        if let Some(draw) = self.details.iter_mut().rev().find(|r| r[0] == 2) { draw[5] = count; }
    }

    pub fn queued(&mut self) { self.pass[11] = clock_ns(); }

    pub fn submitted(&mut self, batch: u64, slot: usize, n: usize, pass: &super::RecordedPass,
        begin: u64, end: u64, deferred: bool)
    {
        self.pass[1] = batch + slot as u64;
        self.pass[7] = pass.render.width.into();
        self.pass[8] = pass.render.height.into();
        self.pass[12] = begin;
        self.pass[13] = end;
        self.batch = row([6, self.pass[1], batch, n as u64, pass.command_bytes(), 0, deferred as u64]);
        self.last = end;
        for stamp in &mut self.stamps { stamp.after = begin; }
    }

    pub fn observe(&mut self, stage: usize, read: impl FnOnce() -> Option<bool>) {
        let stamp = &mut self.stamps[stage];
        if stamp.by != 0 { return; }
        let before = clock_ns();
        match read() {
            Some(false) => stamp.after = before,
            Some(true) => stamp.by = clock_ns(),
            None => self.batch[5] += 1,
        }
    }

    pub fn poll(&mut self, now: u64) {
        self.pass[19] = self.pass[19].max(now.saturating_sub(self.last));
        self.last = now;
    }

    pub fn stats(&self, header: u32) {
        (self.sink)(self.epoch, &row([4, clock_ns(), header.into(), 1]));
    }

    pub fn retired(mut self, now: u64) {
        for (i, stamp) in self.stamps.iter().enumerate() {
            self.pass[14 + i*2] = stamp.after;
            // Retirement independently checked the stamp if it advanced during service.
            self.pass[15 + i*2] = if stamp.by == 0 { now } else { stamp.by };
        }
        self.pass[18] = now;
        (self.sink)(self.epoch, &self.pass);
        (self.sink)(self.epoch, &self.batch);
        for mut detail in self.details {
            if detail[0] != 3 { detail[1] = self.pass[1]; }
            (self.sink)(self.epoch, &detail);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn register_pressure_changes_only_at_documented_boundaries() {
        assert_eq!([0,18,19,24,25,28,29,32,33,36,37,40,41,44,45,96,97].map(gpr_tier),
            [0,64,52,52,48,48,40,40,36,36,30,30,28,28,26,26,0]);
    }
}
