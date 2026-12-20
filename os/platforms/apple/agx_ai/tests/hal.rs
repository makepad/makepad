// SPDX-License-Identifier: MIT OR Apache-2.0
//! Exercise the real HAL against its firmware-side RAM and MMIO peer.
#![cfg(feature = "hal")]
#![forbid(unsafe_code)]


use apple_agx::{apple9::desc::{APPLE9_CDM_CONFIG, APPLE9_CDM_TAIL_BARRIER},
    fw::*, ring::{TxChannel, LANE_CAPACITY}, uat::*, AgxMmio, UatMemory};
use makepad_ai_accel::*;
use makepad_os_agx_ai::{AgxStream, COMPUTE_ASID};
use makepad_os_gpu_exec::qos::{GpuClass, GpuQosArbiter};
use makepad_os_hal_agx::AgxDevice;
use makepad_os_agx_test_peer::{Peer, TT};
use std::{cell::Cell, rc::Rc, sync::Arc};

struct Transport(Peer, Rc<Cell<u32>>);

impl GfxRtkitTransport for Transport {
    fn start_endpoint(&mut self, ep: u8) -> Result<(), FwError> { self.0.start_endpoint(ep) }
    fn stop_endpoint(&mut self, ep: u8) -> Result<(), FwError> { self.0.stop_endpoint(ep) }
    fn set_ap_power(&mut self, state: u16) -> Result<(), FwError> { self.0.set_ap_power(state) }
    fn set_iop_power(&mut self, state: u16) -> Result<(), FwError> { self.0.set_iop_power(state) }
    fn recv_ep(&mut self, ep: u8) -> Result<Option<u64>, FwError> { self.0.recv_ep(ep) }
    fn delay_ms(&mut self, _: u32) {}
    fn send_ep(&mut self, ep: u8, msg: u64) -> Result<(), FwError> {
        if ep == EP_DOORBELL && msg == encode_dm_kick(3, DataMaster::Compute, false) {
            self.1.set(self.1.get() + 1);
            return Ok(())
        }
        self.0.send_ep(ep, msg)
    }
}

fn boot(p: &Peer, kicks: Rc<Cell<u32>>) -> AgxDevice<Peer, Peer, Transport> {
    let levels = [PerfLevel::default(), PerfLevel { freq_a_mhz: 338, freq_b_mhz: 618,
        core_mv: 640, sram_mv: 700, relative_a: 35, relative_b: 60, index_a: 1, index_b: 2 }];
    let cfg = BootConfig { revision: 0x11, period_ms: 4, max_power_mw: 10000, base_pstate: 1,
        levels: &levels, meta_sw_interrupt: 0x3_8101_4248, active_mcc: 3, entropy: 7,
        policy: ThermalPolicy::g16_default(4, None) };
    AgxDevice::boot(p.clone(), p.clone(), Transport(p.clone(), kicks),
        TT, TT + UAT_PAGE_SIZE, &cfg, 2).unwrap()
}

fn physical(p: &Peer, asid: u64, va: u64) -> Option<u64> {
    let (a, b, c, off) = va_indices(va);
    let mut entry = p.read_u64(TT + asid * TTBAT_SLOT_BYTES as u64).unwrap();
    for index in [a, b, c] {
        entry = p.read_u64((entry & UAT_PA_ADDR_MASK) + 8 * index as u64).ok()?;
        if entry & 3 != 3 { return None }
    }
    Some((entry & UAT_PA_ADDR_MASK) + off)
}

fn word(p: &Peer, va: u64) -> u32 { u32::from_le_bytes(p.bytes(va, 4).try_into().unwrap()) }
fn quad(p: &Peer, va: u64) -> u64 { u64::from_le_bytes(p.bytes(va, 8).try_into().unwrap()) }

// Inspect the published work through the firmware ring, independently of
// the driver's pending state. Only the test peer advances the stamps.
fn work(p: &Peer) -> u64 {
    let ch = TxChannel::work(3, 2).unwrap();
    let msg = ch.ring + 24 * u64::from((p.r32(ch.tail) + 255) % 256);
    let queue = quad(p, msg + 8);
    assert_eq!(word(p, queue + 0x30), 3);
    let head = word(p, msg + 20) & 0xffff;
    let last = (head + LANE_CAPACITY - 1) % LANE_CAPACITY;
    let item = quad(p, quad(p, queue + 8) + 8 * u64::from(last));
    assert_eq!(word(p, item + 12), COMPUTE_ASID as u32);
    item
}

fn retire(p: &mut Peer) {
    let item = work(p);
    let ch = TxChannel::work(3, 2).unwrap();
    let ptr = quad(p, quad(p, item + 0x1024));
    let head = word(p, ptr + 0x40);
    let stamp = word(p, item + 0x810);
    for at in [0x800, 0x808] { p.put(quad(p, item + at), stamp); }
    p.put(quad(p, item + 0x10) + 12, 1);
    p.put(ptr, head);
    p.put(ptr + 0x30, head);
    p.w32(ch.read, p.r32(ch.tail));
    p.w32(ch.done, p.r32(ch.tail));
}

#[test]
fn splash_to_compute_vm_barrier_stamps_and_deferred_unmap() {
    let mut peer = Peer::new();
    let kicks = Rc::new(Cell::new(0));
    let mut device = boot(&peer, kicks.clone());
    let qos = Arc::new(GpuQosArbiter::default());
    let slack = Rc::new(Cell::new(u64::MAX));
    let sample = slack.clone();
    let mut stream = AgxStream::new(0, qos.clone(), move || (1, sample.get()), |_, _| 375_000).unwrap();
    let mut cpu = peer.clone();
    let (released_va, retained);
    {
        let mut ai = stream.bind(&mut device, &mut cpu);
        let domain = MemDomain::UnifiedShared;
        assert_eq!(ai.alloc(1 << 40, domain), Err(AccelError::InvalidResource));
        assert_eq!(ai.diagnostic(), Some("AGX VA aperture exhausted"));
        let src = ai.alloc(2 * UAT_PAGE_SIZE as usize, domain).unwrap();
        let dst = ai.alloc(1024, domain).unwrap();
        retained = ai.unified_lease(&dst).unwrap();
        let dst_va = ai.with_unified_pages(&dst, |m| m.agx_va).unwrap();
        assert_eq!(dst_va, retained.agx_va());
        let off = UAT_PAGE_SIZE as usize - 2;
        ai.upload(&src, off, &[3, 4, 5, 6]).unwrap();
        let (va, frame) = ai.with_unified_pages(&src, |m| {
            assert_eq!(m.phys_pages.len(), 2);
            for (i, &pa) in m.phys_pages.iter().enumerate() {
                let v = m.agx_va + i as u64 * UAT_PAGE_SIZE;
                assert_eq!(physical(&peer, 2, v), Some(pa));
                assert_eq!(physical(&peer, COMPUTE_ASID, v), Some(pa));
            }
            let mut first = [0; 2];
            peer.read_bytes(m.phys_pages[0] + off as u64, &mut first).unwrap();
            assert_eq!(first, [3, 4]);
            peer.write_bytes(m.phys_pages[1], &[7, 8]).unwrap();
            (m.agx_va, m.phys_pages[0])
        }).unwrap();
        released_va = va;
        let mut bytes = [0; 4];
        ai.download(&src, off, &mut bytes).unwrap();
        assert_eq!(bytes, [3, 4, 7, 8]);

        let scale = ai.compile_splash_ir(SplashKernelSpec { file: "elementwise.splash",
            source: include_str!("../../../../../libs/ai/vulkan/kernels/elementwise.splash"),
            entry: "scale", constants: &[] }).unwrap();
        let launch = Launch { grid: [1; 3], block: [256, 1, 1], shared_mem: 0 };
        for _ in 0..3 {
            ai.launch_kernel(scale.clone(), launch, Arc::from([
                ("scale".into(), KernelArg::F32(0.5)), ("n".into(), KernelArg::U32(256)),
                ("src".into(), KernelArg::Buffer(src.clone(), 0)),
                ("dst".into(), KernelArg::Buffer(dst.clone(), 0)),
            ])).unwrap();
            ai.record(ComputeCommand::Barrier).unwrap();
        }
        let SubmitOutcome::Accepted(fence) = ai.submit_batch(WorkloadClass::BackgroundAi, CancelToken::default())
            else { panic!("submission: {:?}", ai.diagnostic()) };
        assert_eq!(kicks.get(), 1);
        let item = work(&peer);
        let start = (u64::from(word(&peer, item + 0x1a04) & 0xff) << 32) | u64::from(word(&peer, item + 0x1a08));
        let cdm = |offset| peer.read_u32(physical(&peer, COMPUTE_ASID, start + offset).unwrap()).unwrap();
        assert_eq!(quad(&peer, item + 0x7a0), start + 88);
        assert_eq!([cdm(0), cdm(16), cdm(28)], [APPLE9_CDM_CONFIG, 256, 256]);
        assert_eq!([cdm(40), cdm(44)], [APPLE9_CDM_TAIL_BARRIER, APPLE9_CDM_CONFIG]);
        assert_eq!([cdm(84), cdm(88)], [0x4000_0000, 0]);
        ai.free(src.clone()).unwrap();
        ai.free(dst).unwrap();
        assert_eq!(ai.buffer_len(&src), Err(AccelError::InvalidResource));
        assert_eq!(ai.fence_state(fence), Ok(FenceState::Pending));
        assert_eq!(physical(&peer, COMPUTE_ASID, va), Some(frame));
        slack.set(0);
        retire(&mut peer);
        assert_eq!(ai.fence_state(fence), Ok(FenceState::Pending));
        assert!(!qos.is_active(GpuClass::BackgroundAi));
        assert_eq!(kicks.get(), 1);
        slack.set(u64::MAX);
        assert_eq!(ai.fence_state(fence), Ok(FenceState::Pending));
        assert_eq!(kicks.get(), 2);
        assert_eq!(physical(&peer, COMPUTE_ASID, va), Some(frame));
        retire(&mut peer);
        assert_eq!(ai.fence_state(fence), Ok(FenceState::Completed));
        ai.release_fence(fence).unwrap();
        assert_eq!(ai.fence_state(fence), Err(AccelError::InvalidResource));
    }
    assert!(device.compute_retired(apple_agx::ring::WorkClass::Background).unwrap());
    assert_eq!(physical(&peer, COMPUTE_ASID, released_va), None);
    assert_eq!(physical(&peer, 2, released_va), None);
    let retained_va = retained.agx_va();
    device.with_unified_pages(&retained, |m| {
        assert_eq!(physical(&peer, COMPUTE_ASID, retained_va), Some(m.phys_pages[0]));
    }).unwrap();
    drop(retained);
    assert!(device.compute_retired(apple_agx::ring::WorkClass::Background).unwrap());
    assert_eq!(physical(&peer, COMPUTE_ASID, retained_va), None);
    device.shutdown().unwrap();
    assert_eq!(peer.live_pages(), 0);
}
