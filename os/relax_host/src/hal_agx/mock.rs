// SPDX-License-Identifier: MIT OR Apache-2.0
//! Firmware-side test peer. Follow published RAM pointers through the actual
//! page tables and advance completion fields only when directed by the test.
#![forbid(unsafe_code)]
use apple_agx::{fw::*, payload::CONTEXT_BASE, regs::FNDR_GPC_PSTATE_CTL, ring::{TxChannel, EVENT_RING, EVENT_STATE, LANE_CAPACITY}, uat::*, AgxMemError, AgxMmio, UatMemory};
use std::{collections::BTreeMap, sync::{Arc, Mutex}};

pub const TT: u64 = 0x103_0000_0000;
/// The fragment lane's firmware stamp, which kind-1 render dependencies wait on.
pub const FRAGMENT_STAMP: u64 = 0xffff_fc23_0200_c000 + 0x5040;
const ROOT: u64 = TT + UAT_PAGE_SIZE;
const PAGE: usize = UAT_PAGE_SIZE as usize;

#[derive(Default)]
pub struct State {
    pub pages: BTreeMap<u64, Option<Box<[u8;PAGE]>>>,
    regs: BTreeMap<u32,u32>,
    allocated: u64,
    /// Contiguous allocations by address: their page count.
    pub contiguous: BTreeMap<u64,u64>,
    /// Refuse contiguous allocations above this many bytes.
    pub contiguous_limit: Option<u64>,
    /// Refuse single pages once this many are live.
    pub page_limit: Option<usize>,
    writes: Vec<(u32,u32)>,
    pub kicks: u32,
    blocked_kick: Option<u32>,
    failed_kick: Option<u32>,
    drains: u32,
    /// The coprocessor can boot again once it slept.
    pub restarts: bool,
    asleep: bool,
    /// It refuses to sleep.
    pub restless: bool,
}
#[derive(Default,Clone)]
pub struct Peer(pub Arc<Mutex<State>>);

impl Peer {
    pub fn new() -> Self {
        let p = Self::default();
        for pa in [TT,ROOT] { p.0.lock().unwrap().pages.insert(pa,None); }
        p
    }
    pub fn kicks(&self) -> u32 { self.0.lock().unwrap().kicks }
    pub fn block_kick(&self, n: Option<u32>) { self.0.lock().unwrap().blocked_kick = n; }
    /// Fail kick `n` once with a firmware error instead of a busy inbox.
    pub fn fail_kick(&self, n: Option<u32>) { self.0.lock().unwrap().failed_kick = n; }
    /// The firmware's timeout event, with a fault of VM `slot` latched if there is one.
    pub fn time_out(&mut self, slot: Option<u32>) {
        self.w32(FNDR_GPC_PSTATE_CTL, 7);
        self.w32(0xd8c0, slot.map_or(0, |slot| 1 | slot << 17));
        let head = self.word(EVENT_STATE+0x20);
        self.put(EVENT_RING+u64::from(head)*0x48, 4);
        self.put(EVENT_STATE+0x20, (head+1)%256);
    }
    pub fn drains(&self) -> u32 { self.0.lock().unwrap().drains }
    pub fn live_pages(&self) -> usize { self.0.lock().unwrap().pages.len()-2 }
    fn lookup(&self, va: u64) -> Option<u64> {
        let table = if va >> 63 != 0 { ROOT } else { self.read_u64(TT+2*16).unwrap() & UAT_PA_ADDR_MASK };
        let (i,j,k,off) = va_indices(va);
        let mut pa = table;
        for index in [i,j,k] {
            let entry = self.read_u64(pa+8*index as u64).unwrap();
            if entry & 3 != 3 { return None; }
            pa = entry & UAT_PA_ADDR_MASK;
        }
        Some(pa+off)
    }
    fn resolve(&self, va: u64) -> u64 { self.lookup(va).unwrap_or_else(|| panic!("missing mapping for {va:#x}")) }
    /// Whether the render context maps `va`.
    pub fn mapped(&self, va: u64) -> bool { self.lookup(va).is_some() }
    pub fn bytes(&self, va: u64, size: usize) -> Vec<u8> {
        let mut bytes = vec![0;size];
        let mut n = 0;
        while n < size {
            let pa = self.resolve(va+n as u64);
            let take = (size-n).min(PAGE-pa as usize%PAGE);
            self.read_bytes(pa,&mut bytes[n..n+take]).unwrap();
            n += take;
        }
        bytes
    }
    fn quad(&self, va: u64) -> u64 { u64::from_le_bytes(self.bytes(va,8).try_into().unwrap()) }
    fn word(&self, va: u64) -> u32 { u32::from_le_bytes(self.bytes(va,4).try_into().unwrap()) }
    pub fn put(&mut self, va: u64, n: u32) { self.write_u32(self.resolve(va),n).unwrap(); }

    fn decode_literal32(&self, va: u64) -> u32 {
        let b = self.bytes(va, 8);
        assert_eq!(b[0] & 0x0f, 0x0c);
        u32::from(b[1] & 0x7f)
            | (u32::from((b[4] >> 1) & 0x0f) << 7)
            | (u32::from((b[5] >> 2) & 0x03) << 11)
            | (u32::from(b[6]) << 13)
            | (u32::from(b[7] & 0x0f) << 21)
            | (u32::from(b[3] >> 1) << 25)
    }

    fn decode_launch_stub(&self, launch_va: u64) -> (u64, u32) {
        // First 16 bytes materialize resource_table VA into r2..r3.
        let lo = self.decode_literal32(launch_va);
        let hi = self.decode_literal32(launch_va + 8);
        let roots_va = u64::from(lo) | (u64::from(hi) << 32);
        // Graphics launch stub: 16B roots + 3*14B pointer loads + 8B alloc = offset 66 (0x0177 target).
        let target = self.bytes(launch_va + 66, 10);
        assert_eq!(u16::from_le_bytes([target[0], target[1]]), 0x0177);
        let encoded_entry = u32::from(target[2]) | (u32::from(target[3]) << 8) | (u32::from(target[4]) << 16);
        let entry_off = (encoded_entry - 0x2a) / 2;
        (roots_va, entry_off)
    }

    fn follow_entry_branch(&self, exec: u64, entry_off: u32) -> u64 {
        let entry_va = exec + u64::from(entry_off);
        let b = self.bytes(entry_va, 10);
        assert_eq!([b[0], b[1], b[2]], [0x0f, 0x00, 0x54]);
        let mut raw = 0u64;
        for i in 0..6 {
            raw |= u64::from(b[3 + i]) << (8 * i);
        }
        let disp = ((raw << 16) as i64) >> 16;
        entry_va.wrapping_add_signed(disp)
    }

    /// The inner ring items submission `n` published on `stage`, in order, and the lane's queue.
    fn items(&self, n: u32, stage: u8) -> (u64, Vec<u64>) {
        let ch = TxChannel::work(2,stage).unwrap();
        let head = |n: u32| if n == 0 { 0 } else { self.word(ch.ring+24*u64::from((n-1)%256)+20) & 0xffff };
        let queue = self.quad(ch.ring+24*u64::from((n-1)%256)+8);
        let ring = self.quad(queue+8);
        let (start, end) = (head(n-1), head(n));
        let count = (end+LANE_CAPACITY-start)%LANE_CAPACITY;
        (queue, (0..count).map(|i| self.quad(ring+8*u64::from((start+i)%LANE_CAPACITY))).collect())
    }

    /// The tiling and fragment commands of submission `n`.
    pub fn commands(&self, n: u32) -> [u64;2] {
        [0,1].map(|stage| *self.items(n,stage).1.last().unwrap())
    }

    /// The kind-1 firmware waits `(stamp VA, value)` submission `n`'s tiling lane carries.
    pub fn dependencies(&self, n: u32) -> Vec<(u64,u32)> {
        self.items(n,0).1.into_iter().filter(|&i| self.word(i) == 4 && self.word(i+0x30) == 1)
            .map(|i| { assert_eq!(self.quad(i+4),self.quad(i+12)); (self.quad(i+4),self.word(i+0x14)) }).collect()
    }

    /// A 32-bit word of submission `n`'s 3D command.
    pub fn fragment_word(&self, n: u32, off: u64) -> u32 { self.word(self.commands(n)[1]+off) }

    /// A 64-bit word of submission `n`'s 3D command.
    pub fn fragment_quad(&self, n: u32, off: u64) -> u64 { self.quad(self.commands(n)[1]+off) }

    /// The PPP record of submission `n`'s first draw.
    pub fn first_ppp(&self, n: u32) -> u64 {
        CONTEXT_BASE + u64::from(self.word(self.first_vdm(n) + 32))
    }

    /// Submission `n`'s first draw in the VDM stream.
    pub fn first_vdm(&self, n: u32) -> u64 { CONTEXT_BASE + self.quad(self.commands(n)[0] + 0x44 + 18*12) }

    /// The textures, samplers, geometry, instances and uniforms of submission `n`'s first draw.
    pub fn first_roots(&self, n: u32) -> [u64;5] {
        let fs_launch = (1u64<<40) + u64::from(self.word(self.first_ppp(n) + 0x40 + 0x14)) * 0x40;
        let (roots, _) = self.decode_launch_stub(fs_launch);
        std::array::from_fn(|i| self.quad(roots + 8 * i as u64))
    }

    /// The texture that the descriptor at `va` names.
    pub fn texture(&self, va: u64) -> u64 { (self.quad(va + 8) & ((1u64 << 44) - 1)) << 4 }

    /// The first texture that submission `n`'s first draw samples.
    pub fn first_texture(&self, n: u32) -> u64 { self.texture(self.first_roots(n)[0]) }

    /// The first `len` bytes of the fragment code that submission `n`'s first draw runs.
    pub fn first_fragment(&self, n: u32, len: usize) -> Vec<u8> {
        let exec = 1u64 << 40;
        let fs_launch = exec + u64::from(self.word(self.first_ppp(n) + 0x40 + 0x14)) * 0x40;
        let (_, entry) = self.decode_launch_stub(fs_launch);
        self.bytes(self.follow_entry_branch(exec, entry), len)
    }

    /// Check the published Apple9 work and return the shared completion counter. A window pass
    /// draws scanout buffer `screen`; an offscreen pass records its target in `rtt`.
    pub fn inspect(&self, n: u32, pipelines: &[makepad_os_agx_isa::AgxDrawBinary], screen: Option<u32>, rtt: &mut u64) -> u64 {
        self.inspect_sized(n, pipelines, screen, if screen.is_some() { (1920, 1080) } else { (64, 32) }, rtt)
    }

    /// The same for a target of `width` by `height`.
    pub fn inspect_sized(&self, n: u32, pipelines: &[makepad_os_agx_isa::AgxDrawBinary], screen: Option<u32>, (width, height): (u64, u64),
        rtt: &mut u64) -> u64 {
        let last = (n-1)%256;
        let mut commands = [0;2];
        for (stage,ch) in [TxChannel::work(2,0).unwrap(),TxChannel::work(2,1).unwrap()].into_iter().enumerate() {
            assert!((self.r32(ch.tail)+256-n%256)%256 < 64, "submission {n} not published");
            let msg = ch.ring + 24*u64::from(last);
            assert_eq!(self.quad(msg),u64::from(n));
            assert_eq!(self.word(msg+16),stage as u32);
            let head = self.word(msg+20) & 0xffff;
            assert_eq!(self.word(msg+20),head | (32+stage as u32)<<16 | u32::from(n==1)<<24);
            let (queue, items) = self.items(n,stage as u8);
            let (&cmd, preludes) = items.split_last().unwrap();
            let mut preludes = preludes.iter();
            if stage == 0 && n == 1 { assert_eq!(self.word(*preludes.next().unwrap()),6); }
            if stage == 1 {
                // The 3D lane waits on its own tiling stamp first.
                let item = *preludes.next().unwrap();
                assert_eq!((self.word(item),self.word(item+0x30)),(4,0));
                assert_eq!(self.quad(item+4),self.quad(item+12));
                assert_eq!(self.quad(item+4),queue-0xc000+0x5040);
                assert_eq!(self.word(item+0x14),(n+11)*0x100);
            }
            for &dep in preludes { assert_eq!((self.word(dep),self.word(dep+0x30)),(4,1)); }
            commands[stage] = cmd;
            assert_eq!(self.word(cmd),stage as u32);
        }
        let [ta,frag] = commands;
        let window = screen.is_some();
        assert_eq!(self.quad(frag+0x9c8),(height<<32)|width);
        let exec = 1u64<<40;
        // Verify Apple9 EntryArenaHeader at EXEC + 0.
        assert_eq!(self.word(exec), apple_agx::apple9::APPLE9_ENTRY_HEADER_SIZE as u32);
        // Verify Apple9 EOT launch stub -> roots[0] -> 32-byte linear PBE descriptor.
        let eot_launch = self.quad(frag+0x9fc) & !0x3f;
        let (eot_roots, _) = self.decode_launch_stub(eot_launch);
        let pbe = self.quad(eot_roots);
        let pbe_h0 = self.word(pbe);
        let pbe_h1 = self.word(pbe + 4);
        let pbe_addr = self.quad(pbe + 8);
        let target = (pbe_addr & ((1u64 << 44) - 1)) << 4;
        let pbe_w = 1 + ((pbe_h0 >> 24) | ((pbe_h1 & 0x3f) << 8));
        let pbe_h = 1 + ((pbe_h1 >> 6) & 0x3fff);
        let pbe_stride = (((pbe_addr >> 44) & 0xffff) + 1) << 4;
        assert_eq!(u64::from(pbe_w), width);
        assert_eq!(u64::from(pbe_h), height);
        assert_eq!(pbe_stride, width * 4);
        if let Some(i) = screen {
            assert_eq!(target, 0x3000_0000 + u64::from(i) * 0x800000);
            assert_eq!(self.resolve(target), 0x8000_0000 + u64::from(i) * 0x800000);
        } else {
            assert!(target >= 0x20_0000_0000);
            *rtt = target;
        }
        // Verify Apple9 BG clear launch stub -> BG shader carries packed clear RGBA word.
        let bg_launch = self.quad(frag+0x900) & !0x3f;
        let (_, bg_entry) = self.decode_launch_stub(bg_launch);
        let bg_shader = self.follow_entry_branch(exec, bg_entry);
        // BG shader starts with 2x 6B TILE_ACCESS, then LITERAL32 r0, packed_rgba.
        let expected_clear = apple_agx::apple9::isa::pack_rgba8_unorm_word([0.25, 0.5, 1.0, 1.0]);
        assert_eq!(self.decode_literal32(bg_shader + 12), expected_clear);

        let mut vdm = CONTEXT_BASE + self.quad(ta + 0x44 + 18*12);
        let scissor = self.quad(frag + 0x7b0);
        for (i, p) in pipelines.iter().enumerate() {
            // Apple9 direct vertex state header + PPP updates (25 words = 100 bytes).
            assert_eq!(self.word(vdm), 0x4000_002e);
            assert_eq!(self.word(vdm + 8), 0x0100_0000);
            let vs_launch = exec + u64::from(self.word(vdm + 12)) * 0x40;
            let s_out = u32::from(p.vertex_output_words());
            assert_eq!(self.word(vdm + 16), s_out | (s_out << 8));
            let ppp_ctx = self.word(vdm + 32);
            let ppp = CONTEXT_BASE + u64::from(ppp_ctx);
            assert_eq!(self.word(ppp), 0x1004_0000);
            assert_eq!(self.word(ppp + 0x40 + 0x2c), s_out);
            let g50 = self.word(ppp + 0x40 + 0x50);
            assert_eq!(g50 & (1 << 29), 1 << 29, "ordered_tile_access required for Premultiplied/discard");
            if p.fragment.uses_discard {
                assert_eq!(g50 & 0x4400_0000, 0x4400_0000);
            }
            // Scissor index at PPP + 0xf4 matches pass scissor_array entry.
            assert_eq!(self.word(ppp + 0xf4), i as u32);
            assert_eq!(self.word(scissor + i as u64 * 16), (2 << 16) | 30);
            assert_eq!(self.word(scissor + i as u64 * 16 + 4), (3 << 16) | 23);
            // CF binding table at EXEC + PPP[0x48].
            let cf_va = exec + u64::from(self.word(ppp + 0x40 + 0x08));
            assert_eq!(self.word(cf_va) & 0xff, u32::from(p.vertex_output_words() - 3));
            assert_eq!(self.word(cf_va + 4), 0x0c);
            let fs_launch = exec + u64::from(self.word(ppp + 0x40 + 0x14)) * 0x40;

            for (launch, code, is_fs) in [(vs_launch, &p.vertex.code, false), (fs_launch, &p.fragment.code, true)] {
                let (roots_va, entry_off) = self.decode_launch_stub(launch);
                let body_va = self.follow_entry_branch(exec, entry_off);
                assert_eq!(self.bytes(body_va, code.len()), *code);
                // Check roots[2..4] = geometry, instances, uniforms.
                if p.geometry_words != 0 {
                    assert_eq!(self.bytes(self.quad(roots_va + 16), 32), [0x3f; 32]);
                }
                if p.instance_words != 0 {
                    assert_eq!(self.bytes(self.quad(roots_va + 24), 16), [0x40; 16]);
                }
                if p.uniform_words != 0 {
                    let uni = self.quad(roots_va + 32);
                    for u in &p.uniforms {
                        assert_eq!(self.word(uni + 4 * u64::from(u.field.offset)), 1.0f32.to_bits());
                    }
                }
                if is_fs && !p.textures.is_empty() {
                    let tex_desc = self.quad(roots_va);
                    let w0 = self.word(tex_desc);
                    let w1 = self.word(tex_desc + 4);
                    let addr = self.quad(tex_desc + 8);
                    let sampled = (addr & ((1u64 << 44) - 1)) << 4;
                    let tw = ((w0 >> 28) & 0x0f) | ((w1 & 0x3ff) << 4);
                    if window {
                        assert_eq!(tw, 63);
                        assert_eq!(sampled, *rtt);
                    } else {
                        // The R8 atlas keeps one byte per texel, rows 16 bytes apart.
                        assert_eq!(tw, 7);
                        assert_eq!(self.bytes(sampled, 3), [0, 10, 20]);
                        assert_eq!(self.bytes(sampled + 16, 3), [0, 30, 40]);
                    }
                    let samp_desc = self.quad(roots_va + 8);
                    assert_ne!(self.quad(samp_desc), 0);
                }
            }
            // Indexed VDM draw envelope (9 words = 36 bytes starting at vdm + 100).
            assert_eq!(self.word(vdm + 100), 0x4000_0001);
            assert_eq!(self.word(vdm + 108) & 0xffff_0000, 0x61f2_0000);
            // Indices bind in place: the INDEX heap sits in the executable alias.
            let index_va = exec + u64::from(self.word(vdm + 112));
            assert!((exec+(1<<30)..exec+(2<<30)).contains(&index_va), "{index_va:#x}");
            assert_eq!(self.bytes(index_va, 12), [0, 0, 1, 0, 2, 0, 2, 0, 1, 0, 3, 0]);
            assert_eq!(self.word(vdm + 116), 6);
            assert_eq!(self.word(vdm + 120), 2);
            assert_eq!(self.word(vdm + 132), 1);
            vdm += 136;
        }
        // Single Stream Terminate at the end of the multi-draw VDM stream.
        assert_eq!(self.word(vdm), 0xc000_0000);
        // Return the render work's shared event_ctrl notifier (WORK_BASE + 0x200).
        self.quad(ta + 0x10)
    }

    pub fn aux_written(&mut self) {
        for off in [0x3f3c0,0x3f400,0x3f200,0x3f230,0x3f260,0x3f290,0x3f2c0,0x3f2f0] {
            self.put(FW_BASE+off+0x20,19);
        }
    }

    pub fn assert_aux_drained(&self) {
        for off in [0x3f3c0,0x3f400,0x3f200,0x3f230,0x3f260,0x3f290,0x3f2c0,0x3f2f0] {
            assert_eq!(self.word(FW_BASE+off),19);
        }
    }

    // Visit each device-written retirement field with only that field stale.
    pub fn hold_retirement_fields(&mut self, n: u32, mut check: impl FnMut()) {
        for (stage,ch) in [TxChannel::work(2,0).unwrap(),TxChannel::work(2,1).unwrap()].into_iter().enumerate() {
            let msg = ch.ring+24*u64::from((n-1)%256);
            let ptr = self.quad(self.quad(msg+8));
            let head = self.word(msg+20) & 0xffff;
            let cmd = *self.items(n,stage as u8).1.last().unwrap();
            let addr = if stage==0 {0x878} else {0xbc0};
            let stamp = self.word(cmd+addr+16);
            let notifier = self.quad(cmd + if stage==0 {0x10} else {0x20});
            for (va,value) in [(self.quad(cmd+addr),stamp-0x100),(self.quad(cmd+addr+8),stamp-0x100),
                (ptr,head-1),(ptr+0x30,head-1),(notifier+0x94,1)] {
                let ready = self.word(va);
                self.put(va,value);
                check();
                self.put(va,ready);
            }
            for reg in [ch.read,ch.done,TxChannel::DEVICE_CONTROL.done] {
                let ready = self.r32(reg);
                self.w32(reg,ready-1);
                check();
                self.w32(reg,ready);
            }
        }
    }

    /// Both lanes of submission `n` and its slot's shared notifier.
    pub fn retire(&mut self, n: u32) {
        self.retire_lane(n, 0);
        self.retire_lane(n, 1);
        self.notify(n);
    }

    /// The firmware's final notifier count for submission `n`'s render slot.
    pub fn notify(&mut self, n: u32) {
        let notifier = self.quad(self.commands(n)[0]+0x10);
        self.put(notifier+12,2);
    }

    pub fn retire_lane(&mut self, n: u32, stage: u8) {
        let ch = TxChannel::work(2,stage).unwrap();
        let msg = ch.ring + 24*u64::from((n-1)%256);
        let queue = self.quad(msg+8);
        let ptr = self.quad(queue);
        let head = self.word(msg+20) & 0xffff;
        let cmd = *self.items(n,stage).1.last().unwrap();
        let at = if stage==0 {0x878} else {0xbc0};
        let stamp = self.word(cmd+at+16);
        self.put(self.quad(cmd+at),stamp);
        self.put(self.quad(cmd+at+8),stamp);
        self.put(ptr,head);
        self.put(ptr+0x30,head);
        self.w32(ch.read,n%256);
        self.w32(ch.done,n%256);
    }
}

impl AgxMmio for Peer {
    fn r32(&self, reg: u32) -> u32 { *self.0.lock().unwrap().regs.get(&reg).unwrap_or(&0) }
    fn w32(&self, reg: u32,n:u32) {
        let mut s=self.0.lock().unwrap();
        s.regs.insert(reg,n);
        s.writes.push((reg,n));
    }
    fn r64(&self, reg: u32) -> u64 { u64::from(self.r32(reg))|(u64::from(self.r32(reg+4))<<32) }
    fn w64(&self, reg: u32,n:u64) { self.w32(reg,n as u32); self.w32(reg+4,(n>>32) as u32); }
}

impl UatBarrierOps for Peer {
    fn dc_cvac(&self,_:u64) {}
    fn dsb_oshst(&self) {}
    fn dsb_osh(&self) {}
    fn isb(&self) {}
    fn aside1os(&self,_:u64) {}
    fn vae1os(&self,_:u64) {}
    fn vaae1os(&self,_:u64) {}
}
impl UatMemory for Peer {
    fn alloc_page_16k(&mut self) -> Result<u64,AgxMemError> {
        let mut s=self.0.lock().unwrap();
        if s.page_limit.is_some_and(|limit| s.pages.len()-2>=limit) {return Err(AgxMemError::OutOfMemory);}
        let pa=0x100_0000_0000+s.allocated*UAT_PAGE_SIZE;
        s.allocated+=1;
        s.pages.insert(pa,None);
        Ok(pa)
    }
    fn free_page_16k(&mut self,pa:u64) -> Result<(),AgxMemError> {
        self.0.lock().unwrap().pages.remove(&pa).map(|_| ()).ok_or(AgxMemError::OutOfBounds)
    }
    fn alloc_contiguous(&mut self,bytes:u64) -> Result<u64,AgxMemError> {
        let mut s=self.0.lock().unwrap();
        if s.contiguous_limit.is_some_and(|limit| bytes>limit) {return Err(AgxMemError::OutOfMemory);}
        let (pa,pages)=(0x100_0000_0000+s.allocated*UAT_PAGE_SIZE,bytes.div_ceil(UAT_PAGE_SIZE));
        s.allocated+=pages;
        s.contiguous.insert(pa,pages);
        for i in 0..pages {s.pages.insert(pa+i*UAT_PAGE_SIZE,None);}
        Ok(pa)
    }
    fn free_contiguous(&mut self,pa:u64) -> Result<(),AgxMemError> {
        let mut s=self.0.lock().unwrap();
        let pages=s.contiguous.remove(&pa).ok_or(AgxMemError::InvalidArg)?;
        for i in 0..pages {s.pages.remove(&(pa+i*UAT_PAGE_SIZE)).ok_or(AgxMemError::OutOfBounds)?;}
        Ok(())
    }
    fn read_bytes(&self,pa:u64,dst:&mut [u8]) -> Result<(),AgxMemError> {
        let s=self.0.lock().unwrap();
        let page=s.pages.get(&(pa&!UAT_PAGE_MASK)).ok_or(AgxMemError::OutOfBounds)?;
        let off=pa as usize%PAGE;
        if off+dst.len()>PAGE {return Err(AgxMemError::OutOfBounds);}
        if let Some(page)=page {dst.copy_from_slice(&page[off..off+dst.len()]);} else {dst.fill(0);}
        Ok(())
    }
    fn write_bytes(&mut self,pa:u64,src:&[u8]) -> Result<(),AgxMemError> {
        let mut s=self.0.lock().unwrap();
        let page=s.pages.get_mut(&(pa&!UAT_PAGE_MASK)).ok_or(AgxMemError::OutOfBounds)?;
        let off=pa as usize%PAGE;
        if off+src.len()>PAGE {return Err(AgxMemError::OutOfBounds);}
        page.get_or_insert_with(|| Box::new([0;PAGE]))[off..off+src.len()].copy_from_slice(src);
        Ok(())
    }
    fn clean_invalidate(&mut self,_:u64,_:usize) {}
    fn invalidate_range(&mut self,_:u64,_:usize) {}
    fn dsb_sy(&self) {}
}
impl GfxRtkitTransport for Peer {
    fn start_endpoint(&mut self,_:u8)->Result<(),FwError>{Ok(())}
    fn stop_endpoint(&mut self,_:u8)->Result<(),FwError>{Ok(())}
    fn set_iop_power(&mut self,state:u16)->Result<(),FwError>{
        let mut s=self.0.lock().unwrap();
        if s.restless {return Err(FwError::Timeout);}
        s.asleep = state == IOP_PWR_SLEEP;
        Ok(())
    }
    fn can_restart(&self)->bool{self.0.lock().unwrap().restarts}
    fn restart(&mut self,_:&mut impl UatMemory)->Result<(),FwError>{
        let mut s=self.0.lock().unwrap();
        assert!(std::mem::take(&mut s.asleep),"restarted while the firmware could still reach memory");
        s.kicks=0;
        s.writes.clear();
        Ok(())
    }
    fn set_ap_power(&mut self,_:u16)->Result<(),FwError>{Ok(())}
    fn recv_ep(&mut self,ep:u8)->Result<Option<u64>,FwError>{
        if ep == EP_DOORBELL { self.0.lock().unwrap().drains += 1; }
        Ok(None)
    }
    fn delay_ms(&mut self,_:u32) {}
    fn send_ep(&mut self,ep:u8,msg:u64)->Result<(),FwError> {
        let dc=TxChannel::DEVICE_CONTROL;
        match (ep,msg) {
            (0x20,0x0081_0c20_0010_0000) => {
                assert_eq!(self.quad(ROOT_ADDRESS),0x0c89_c357_8392_04b8);
                self.put(STATUS_A+0x14,1);
                self.w32(dc.read,1); self.w32(dc.done,1);
            }
            (EP_DOORBELL,MSG_DEVICE_CONTROL_KICK) if self.r32(dc.tail) != 3 => {
                let tail = self.r32(dc.tail);
                assert_eq!(self.word(dc.ring + u64::from((tail + 255) % 256)*64), 0x14);
                self.w32(dc.read,tail);
                self.w32(dc.done,tail);
            }
            (EP_DOORBELL,msg) if msg == MSG_DM_KICK_PRIMARY | 12 || msg == MSG_DM_KICK_PRIMARY | 14 => {
                self.0.lock().unwrap().kicks += 1;
            }
            (0x21,0x0084_0000_0000_0011) => {
                assert_eq!(self.r32(dc.tail),3);
                assert_eq!(self.word(dc.ring+128),0x20);
                self.put(CONTROL_DATA+0x48,160); self.put(STATUS_A+0x1c,1);
                self.w32(dc.read,3); self.w32(dc.done,3);
            }
            (0x21,0x0083_0000_0000_0001) => {
                let ch=TxChannel::work(0,1)?;
                assert_eq!(self.quad(ch.ring+8),BOOT_QUEUE);
                self.put(BOOT_POINTERS+0x30,2); self.w32(ch.read,1); self.w32(ch.done,1);
            }
            (0x21,0x0083_0000_0000_0008) => {
                let mut s=self.0.lock().unwrap();
                if s.blocked_kick == Some(s.kicks+1) { return Err(AgxMemError::Busy.into()); }
                if s.failed_kick == Some(s.kicks+1) { s.failed_kick = None; return Err(FwError::InvalidState); }
                s.kicks+=1;
                let n=s.kicks;
                assert!(s.writes.ends_with(&[(0xd60030,n%256),(0xd60010,n%256)]));
            }
            _ => panic!("unexpected endpoint {ep} message {msg:#x}"),
        }
        Ok(())
    }
}
