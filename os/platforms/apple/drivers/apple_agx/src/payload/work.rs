// SPDX-License-Identifier: MIT OR Apache-2.0
//! Compute work slot, microsequence and CDM entry (§4.1).
use super::{ComputeFillPayload, PayloadError};
use crate::wire::{put32, put64};

pub const WORK_BASE: u64 = 0xffff_fc22_0000_0000;
pub const COMPUTE_WORK_BYTES: usize = 0x8c0;
pub const COMPUTE_SEQUENCE_BYTES: usize = 0x300;
pub const COMPUTE_SLOT_BYTES: usize = 0x8000;
pub const COMPUTE_STATS: u64 = 0xffff_fc20_c500_8000;

#[derive(Clone, Copy, Debug)]
pub struct WorkLane {
    pub queue: u64,
    pub counter: u32,
    pub stamp: u32,
    pub event: u8,
    pub uuid: u32,
}

impl WorkLane {
    pub fn firmware_stamp(self) -> u64 { self.queue + 0x5040 }
}

#[derive(Clone, Copy, Debug)]
pub struct ComputeWork {
    pub va: u64,
    pub context: u8,
    pub lane: WorkLane,
    pub support: u64,
    pub scratch: u64,
    pub event_gen: u32,
    pub ordinal: u32,
    pub sampler_heap: u64,
    pub sampler_count: u32,
}

pub(super) fn work_alias(va: u64, bytes: usize, base: u64) -> Result<u64, PayloadError> {
    let off = va.checked_sub(WORK_BASE).ok_or(PayloadError::InvalidWork)?;
    if va & 0x3fff != 0 || off > (1u64 << 32) - bytes as u64 { return Err(PayloadError::InvalidWork); }
    Ok(base + off)
}

pub(super) fn registers(dst: &mut [u8], offset: usize, regs: &[(u32,u64)]) {
    for (i,&(id,value)) in regs.iter().enumerate() {
        put32(dst, offset + i*12, id);
        put64(dst, offset + i*12 + 4, value);
    }
}

pub(super) fn timestamps(seq: &mut [u8], off: usize, addr: [u64; 7], id: u32, start: bool) {
    put32(seq, off, if start { 0x8000_0003 } else { 3 });
    for (i, &v) in addr.iter().enumerate() { put64(seq,off+4+i*8,v); }
    put32(seq,off+0x44,id);
}

impl ComputeWork {
    /// Initialize a fresh slot or rewrite a retired slot, preserving firmware notifier links.
    pub fn encode(&self, slot: &mut [u8; COMPUTE_SLOT_BYTES], cdm: &ComputeFillPayload) -> Result<(), PayloadError> {
        let w = self.va;
        let alias = work_alias(w, COMPUTE_SLOT_BYTES, 0x71_0000_0000)?;
        let ctx = u32::from(self.context);
        let lane = self.lane;
        if !(1..64).contains(&ctx) || self.scratch & 0x3fff != 0 || self.scratch > (1 << 42) - 0x24000
            || self.support == 0 || lane.queue.checked_add(0xc000).is_none() || self.sampler_count == u32::MAX
            || cdm.cdm_stream_size < 4 || cdm.cdm_stream_va & 3 != 0 || cdm.cdm_stream_va >= 1 << 42 {
            return Err(PayloadError::InvalidWork);
        }
        let cdm_last = cdm.cdm_stream_va.checked_add(u64::from(cdm.cdm_stream_size)-4)
            .filter(|&v| v < 1 << 42).ok_or(PayloadError::InvalidWork)?;
        slot[..0x1400].fill(0);
        slot[0x1500..].fill(0);
        let save = alias + 0x2000;
        let micro = w + 0x1000;
        let ctx_reg = (u64::from(ctx) << 32) | 1;
        let regs: [(u32,u64); 24] = [(0x1a510,save),(0x1a420,alias+0x1a00),(0x1a4d0,save+0x1480),
            (0x1a4d8,save+0x1488),(0x1a4e0,save+0x1490),(0x1a4e8,save+0x1498),
            (0x1a440,0x1_5402_4201),(0x1a458,0x10c0_8ae0),(0x101d9,0x1c),(0x1a089,0),
            (0x1a091,0),(0x1a059,0),(0x1a061,0),(0x1a0b9,0),(0x1a0c1,0),(0x101d1,0),
            (0x0d479,0),(0x1a0e9,8),(0x107a1,0xff0000),(0x0a599,0x200_0040_0020),
            (0x0d411,0x2_0000_0001),(0x1a540,ctx_reg),(0x014a9,ctx_reg),(0x0a351,ctx_reg)];
        let work = &mut slot[..COMPUTE_WORK_BYTES];
        registers(work,0x20,&regs);
        for (off,v) in [(0,3),(0xc,ctx),(0x728,24 | (288 << 16)),(0x768,0x300),
            (0x7c8,0x5402_4201),(0x7cc,1),(0x7e0,ctx),(0x7f0,self.sampler_count),
            (0x7f4,if self.sampler_count == 0 { 0 } else { self.sampler_count+1 }),
            (0x810,lane.stamp),(0x814,u32::from(lane.event)),(0x81c,1),(0x820,lane.counter),
            (0x828,self.ordinal),(0x874,0x21b00),(0x87c,0x11700)] { put32(work,off,v); }
        for (off,v) in [(4,u64::from(lane.counter)),(0x10,w+0x1400),(0x720,alias+0x20),
            (0x760,micro),(0x798,save),(0x7a0,cdm_last),(0x7e8,if self.sampler_heap == 0 { 0xffff_ffff } else { self.sampler_heap }),
            (0x800,w+0x4000),(0x808,lane.firmware_stamp()),(0x834,w+0x1700),(0x83c,w+0x1708),(0x86a,self.support)] { put64(work,off,v); }
        work[0x872] = 1;
        work[0x88b] = 1;

        let seq = &mut slot[0x1000..0x1000+COMPUTE_SEQUENCE_BYTES];
        for (off,v) in [(0,0xb),(0x2c,ctx),(0x30,1),(0x34,self.event_gen),(0x50,lane.counter),
            (0x1b0,lane.counter),(0x1b8,u32::from(lane.event)),(0x208,1),(0x258,0xc),(0x26c,ctx),
            (0x27c,lane.counter),(0x28c,lane.stamp),(0x2bc,(-0x258i32) as u32),(0x2d4,0x4000_0002)] { put32(seq,off,v); }
        for (off,v) in [(0x14,w+0x20),(0x1c,COMPUTE_STATS),(0x24,lane.queue),(0x44,w+0x76c),
            (0x160,self.support),(0x178,self.scratch+0x20000),(0x188,self.scratch),(0x190,self.scratch+0xf400),
            (0x198,self.scratch+0x1e800),(0x1a0,self.scratch+0x1f000),(0x1a8,w+0x8ac),
            (0x25c,COMPUTE_STATS),(0x264,lane.queue),(0x270,w+0x76c),(0x284,lane.firmware_stamp()),
            (0x2b4,micro+0x160),(0x2c1,w+0x8ac),(0x2c9,w+0x88c)] { put64(seq,off,v); }
        for (off,update,start) in [(0x1bc,0x834,true),(0x20c,0x83c,false)] {
            timestamps(seq,off,[w+0x82c,w+0x834,w+update,lane.queue,w+0x4040,w+0x89c,w+0x7dc],lane.counter,start);
        }

        put64(slot,0x1400,w+0x1800);
        for (off,v) in [(0x1408,self.event_gen),(0x140c,0),(0x1410,0x50),(0x1424,ctx),(0x1800,1),
            (0x1a00,0x600f_ffff),(0x1a04,0x2000_0000 | (cdm.cdm_stream_va >> 32) as u32),
            (0x1a08,cdm.cdm_stream_va as u32),(0x4000,lane.stamp.wrapping_sub(0x100))] { put32(slot,off,v); }
        Ok(())
    }
}

impl ComputeWork {
    /// Upload the two-page slot, preserving firmware-owned links on reuse.
    pub fn upload(&self, uat: &crate::uat::UatTableManager, mem: &mut impl crate::regs::UatMemory,
        pool: &super::OperandPool, cdm: &ComputeFillPayload) -> Result<(), crate::fw::FwError>
    {
        if self.support != pool.support || !pool.is_compute() { return Err(crate::fw::FwError::InvalidState); }
        let mut bytes = alloc::vec![0; COMPUTE_SLOT_BYTES];
        self.encode(bytes.as_mut_slice().try_into().unwrap(), cdm).map_err(|_| crate::fw::FwError::InvalidState)?;
        for (start,end) in [(0,0x1414),(0x1424,0x1428),(0x1500,COMPUTE_SLOT_BYTES)] {
            uat.write_virtual(mem,None,self.va+start as u64,&bytes[start..end])?;
        }
        pool.advance(uat,mem)?;
        mem.dsb_sy();
        Ok(())
    }
}
