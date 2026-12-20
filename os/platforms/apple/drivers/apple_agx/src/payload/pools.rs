// SPDX-License-Identifier: MIT OR Apache-2.0
//! Private per-engine operand storage, aliases and TVB pools (§4.1–4.2).
use crate::fw::FwError;
use crate::regs::UatMemory;
use crate::uat::{UatMapFlags as Flags, UatTableManager, UAT_PAGE_SIZE};
use crate::wire::{put32,put64};
use super::{work_alias, COMPUTE_SLOT_BYTES};

pub const CONTEXT_BASE: u64 = 0x10_0000_0000;
pub const COMPUTE_DIRECTORY: u64 = 0x70_02cc_0000;
pub const TVB_PAGE_LIST: u64 = CONTEXT_BASE + 0x258000;
pub const TVB_POOL_BYTES: usize = 0x40000;
pub const RENDER_SLOT_BYTES: usize = 0x1c000;
const TVB_INIT_BLOCKS: u32 = 11;
const TVB_MAX_BLOCKS: u32 = 6579;
const TVB_GROW_BASE: u64 = CONTEXT_BASE + 0x8000_0000;
const TVB_BLOCK_BYTES: u64 = 0x20000;
const TVB_BLOCK_STRIDE: u64 = 0x28000;

#[derive(Clone, Copy, Debug)]
pub enum OperandLayout {
    Compute,
    Render { start: u64, end: u64 },
}

pub struct OperandPool {
    pub support: u64,
    pub shared_state: u64,
    pub id: u32,
    pub buffers: u32,
    step: u32,
}

impl OperandPool {
    pub fn is_compute(&self) -> bool { self.step == 1 }

    pub fn install(uat: &mut UatTableManager, mem: &mut impl UatMemory, asid: u8,
        layout: OperandLayout, index: u32, buffers: u32) -> Result<Self,FwError>
    {
        if !(1..64).contains(&asid) { return Err(FwError::InvalidState); }
        let (directory, cap, table, base, step) = match layout {
            OperandLayout::Compute if (1..=16).contains(&buffers) =>
                (COMPUTE_DIRECTORY,0x3000,0,0x70_0310_8000,1),
            OperandLayout::Render {start,end} if (8..=24).contains(&buffers)
                && start >= CONTEXT_BASE && start & 0x3fff == 0 && end <= CONTEXT_BASE+(1 << 32)
                && end.checked_sub(start).is_some_and(|v| v >= 0x2000_0000) => {
                    let dir = start+0x35d8000;
                    let table = dir+0x408000;
                    (dir,(buffers*1024).next_multiple_of(2048),table,table+0x18000,2)
                }
            _ => return Err(FwError::InvalidState),
        };
        let pool = Self { support: 0xffff_fc20_c300_0000 + u64::from(index)*0x4000,
            shared_state: 0xffff_fc20_0280_0000 + u64::from(index)*0x4000,
            id: index.checked_add(3).ok_or(FwError::InvalidState)?, buffers, step };
        uat.allocate_buffer(mem,None,pool.support,0x4000,Flags::FW_PRIV_RW)?;
        uat.allocate_buffer(mem,None,pool.shared_state,0x4000,Flags::FW_SHARED_RW)?;
        uat.allocate_buffer(mem,Some(asid),directory,u64::from(cap)*8,Flags::GPU_SHARED_RW)?;
        if table != 0 { uat.allocate_buffer(mem,Some(asid),table,0x10000,Flags::GPU_SHARED_RW)?; }
        let mut pages = [0; 4096];
        for i in 0..u64::from(buffers) {
            let buffer = base + i*0x208000;
            uat.allocate_buffer(mem,Some(asid),buffer,0x200000,Flags::GPU_SHARED_RW)?;
            for p in 0..512 { put64(&mut pages,p*8,buffer+p as u64*0x1000); }
            uat.write_virtual(mem,Some(asid),directory+i*4096,&pages)?;
            if table != 0 { uat.write_virtual(mem,Some(asid),table+i*0x40,&(buffer | (1 << 61)).to_le_bytes())?; }
        }
        let mut bytes = [0; 0x100];
        put64(&mut bytes,0,u64::from(pool.id));
        put32(&mut bytes,8,pool.id);
        put64(&mut bytes,0x14,directory);
        put32(&mut bytes,0x1c,cap);
        put32(&mut bytes,0x24,buffers*512 % cap);
        put32(&mut bytes,0x2c,buffers*512);
        if table != 0 {
            put64(&mut bytes,0x30,table);
            put32(&mut bytes,0x48,buffers*8);
        }
        put64(&mut bytes,0x4c,pool.shared_state);
        uat.write_virtual(mem,None,pool.support,&bytes)?;
        Ok(pool)
    }

    pub fn advance(&self, uat: &UatTableManager, mem: &mut impl UatMemory) -> Result<(),FwError> {
        let pa = uat.resolve(mem,None,self.shared_state)?;
        mem.write_u32(pa,mem.read_u32(pa)?.wrapping_add(self.step))?;
        Ok(())
    }
}

pub fn allocate_work_slot(uat: &mut UatTableManager, mem: &mut impl UatMemory, asid: u8, va: u64, render: bool)
    -> Result<(),FwError>
{
    if !(1..64).contains(&asid) { return Err(FwError::InvalidState); }
    let (len, base, private) = if render { (RENDER_SLOT_BYTES,0x72_0000_0000,0x10000) }
        else { (COMPUTE_SLOT_BYTES,0x71_0000_0000,0x4000) };
    let alias = work_alias(va,len,base).map_err(|_| FwError::InvalidGpuVa(va))?;
    uat.allocate_buffer(mem,None,va,private,Flags::FW_PRIV_RW)?;
    uat.allocate_buffer(mem,None,va+private,len as u64-private,Flags::FW_SHARED_RW)?;
    for page in 0..if render { 2 } else { 1 } {
        let pa = uat.resolve(mem,None,va+page*0x8000)?;
        for slot in [0,asid] { uat.map_range(mem,slot,alias+page*0x4000,pa,UAT_PAGE_SIZE,Flags::GPU_SHARED_RW)?; }
    }
    Ok(())
}

pub struct TvbPool {
    pub base: u64,
    pub slot: u32,
    asid: u8,
    blocks: u32,
    next_va: u64,
}

impl TvbPool {
    pub fn install(uat: &mut UatTableManager, mem: &mut impl UatMemory, asid: u8,
        base: u64, support_index: u32) -> Result<Self,FwError>
    {
        let slot = support_index.checked_add(7).filter(|s| *s < 0x4000 / 16).ok_or(FwError::InvalidState)?;
        if !(1..64).contains(&asid) || base & 0x3fff != 0 || base < 0xffff_fc23_0000_0000 ||
            base.checked_add(TVB_POOL_BYTES as u64).is_none() { return Err(FwError::InvalidGpuVa(base)); }
        for (off,len,flags) in [(0,0x10000,Flags::FW_PRIV_RW),(0x10000,0x4000,Flags::FW_SHARED_RW),
            (0x14000,0x2c000,Flags::FW_PRIV_RW)] { uat.allocate_buffer(mem,None,base+off,len,flags)?; }
        for (va,len) in [(CONTEXT_BASE+0x80000,0x4000),(CONTEXT_BASE+0x240000,0x4000)] {
            uat.allocate_buffer(mem,Some(asid),va,len,Flags::GPU_SHARED_RW)?;
        }
        for i in 0..u64::from(TVB_INIT_BLOCKS) {
            uat.allocate_buffer(mem,Some(asid),CONTEXT_BASE+0x88000+i*TVB_BLOCK_STRIDE,TVB_BLOCK_BYTES,Flags::GPU_SHARED_RW)?;
        }
        for i in 0..7 {
            let pa = uat.resolve(mem,None,base+0x24000+i*0x4000)?;
            uat.map_range(mem,asid,TVB_PAGE_LIST+i*0x4000,pa,0x4000,Flags::GPU_SHARED_RW)?;
        }
        let mut bm = [0; 0x88];
        for (off,v) in [(0xc,slot),(0x28,0x258000),(0x2c,0x10),(0x30,0x1c000),(0x34,44),(0x38,TVB_MAX_BLOCKS),
            (0x3c,TVB_INIT_BLOCKS),(0x54,0x2b),(0x58,0x20000),(0x7c,0x66cc),(0x80,0x2244),(0x84,0x248000)] { put32(&mut bm,off,v); }
        for (off,v) in [(0x20,base+0x24000),(0x44,base+0x14000),(0x4c,base+0x8000),(0x64,base+0x10000)] { put64(&mut bm,off,v); }
        uat.write_virtual(mem,None,base,&bm)?;
        for scene in 0..80 {
            let mut thing = [0; 0x80];
            for (off,v) in [(0,CONTEXT_BASE+0x80000+scene*4),(8,base+0xc000+scene*4),
                (0x28,0x240000+scene*0x30),(0x40,base+0x8040),(0x48,1 << 32)] { put64(&mut thing,off,v); }
            uat.write_virtual(mem,None,base+0x4000+scene*0x80,&thing)?;
        }
        for (off,v) in [(0x8000,TVB_INIT_BLOCKS),(0x8004,TVB_INIT_BLOCKS),(0x8060,1),(0x10000,1)] {
            uat.write_virtual(mem,None,base+off,&v.to_le_bytes())?;
        }
        for i in 0..TVB_INIT_BLOCKS {
            let block = 0x11+i*5;
            uat.write_virtual(mem,None,base+0x14000+u64::from(i)*8,&u64::from(block).to_le_bytes())?;
            for j in 0..4 {
                uat.write_virtual(mem,None,base+0x24000+u64::from(i*4+j)*4,&(block+j).to_le_bytes())?;
            }
        }
        let mut pb = [0; 16];
        put32(&mut pb,0,(TVB_PAGE_LIST >> 4) as u32 & !7);
        put32(&mut pb,4,44);
        uat.write_virtual(mem,None,0xffff_fc20_0012_8000+u64::from(slot)*16,&pb)?;
        Ok(Self { base, slot, asid, blocks: TVB_INIT_BLOCKS, next_va: TVB_GROW_BASE })
    }

    pub fn block_count(&self) -> u32 { self.blocks }

    /// Expands the TVB block pool (`3x` per request, capped at `TVB_MAX_BLOCKS = 6579`) in response
    /// to a firmware `G16Event::Grow` request. Returns `Ok(true)` when at least one new block was
    /// mapped and published, or `Ok(false)` if already at the cap or out of GPU memory.
    pub fn grow(&mut self, uat: &mut UatTableManager, mem: &mut impl UatMemory) -> Result<bool, FwError> {
        if self.blocks >= TVB_MAX_BLOCKS {
            return Ok(false);
        }
        let target = self.blocks.saturating_mul(3).min(TVB_MAX_BLOCKS);
        let mut new_count = self.blocks;
        let mut va = self.next_va;
        while new_count < target {
            if va.checked_add(TVB_BLOCK_STRIDE).is_none_or(|end| end > CONTEXT_BASE + (1u64 << 32)) {
                break;
            }
            if uat.allocate_buffer(mem, Some(self.asid), va, TVB_BLOCK_BYTES, Flags::GPU_SHARED_RW).is_err() {
                break;
            }
            let block_id = (va - CONTEXT_BASE) / 0x8000;
            uat.write_virtual(mem, None, self.base + 0x14000 + u64::from(new_count) * 8, &block_id.to_le_bytes())?;
            va += TVB_BLOCK_STRIDE;
            new_count += 1;
        }
        if new_count == self.blocks {
            return Ok(false);
        }
        uat.invalidate_tlb(mem, self.asid)?;
        mem.dsb_sy();
        let counts = u64::from(new_count) | (u64::from(new_count) << 32);
        uat.write_virtual(mem, None, self.base + 0x8000, &counts.to_le_bytes())?;
        mem.dsb_sy();
        self.blocks = new_count;
        self.next_va = va;
        Ok(true)
    }

    pub fn init_bm(&self, asid: u8, stamp: u32) -> [u8; 64] {
        let mut item = [0; 64];
        for (off,v) in [(0,6),(4,u32::from(asid)),(8,self.slot),(0x10,self.blocks),(0x1c,stamp)] { put32(&mut item,off,v); }
        put64(&mut item,0x14,self.base);
        item
    }

    pub fn advance(&self, uat: &UatTableManager, mem: &mut impl UatMemory) -> Result<(),FwError> {
        let pa = uat.resolve(mem,None,self.base+0x10000)?;
        mem.write_u32(pa,mem.read_u32(pa)?.wrapping_add(1))?;
        Ok(())
    }
}
