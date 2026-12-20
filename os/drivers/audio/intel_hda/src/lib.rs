//! Intel High Definition Audio controller, codec routing and PCM DMA.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod codec;
pub mod controller;
pub mod eld;
#[cfg(test)]
mod mock_hda;
pub mod regs;
pub mod stream;
pub mod verb;

pub use codec::{AudioEndpoint, EndpointDir, JackKind};
pub use controller::HdaController;
pub use eld::{parse_eld, EldConnType, HdmiEld, ShortAudioDesc};
pub use regs::StreamFormat;
pub use stream::{BdlEntry, HdaStream, DEFAULT_PERIODS, DEFAULT_PERIOD_FRAMES};
pub use verb::{CorbPhase, CorbRirb, UnsolEvent, Verb};

use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::{hal::HalError, pci::ConfigAccess};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdaError {
    ResetTimeout,
    CorbTimeout {
        phase: CorbPhase,
        corbwp: u16,
        corbrp: u16,
        rirbwp: u16,
        corbctl: u8,
        rirbctl: u8,
        corbsts: u8,
        rirbsts: u8,
    },
    CorbMemoryError,
    RirbOverrun,
    NoCodecs,
    NoAudioPath,
    StreamResetTimeout,
    InvalidFormat,
    BadAlignment,
    Dma(HalError),
    EldMalformed,
}

pub fn driver_probe<M: Mmio, A: DmaAlloc>(
    controller_idx: u8,
    mmio: M,
    cfg: &impl ConfigAccess,
    dma: &mut A,
    clock: &impl Clock,
) -> Result<HdaController<M, A>, HdaError> {
    HdaController::probe_and_init(controller_idx, mmio, cfg, dma, clock)
}

fn wait_until(clock: &impl Clock, timeout: u64, mut ready: impl FnMut() -> bool) -> bool {
    let start = clock.now_ns();
    while !ready() {
        let elapsed = clock.now_ns().wrapping_sub(start);
        if elapsed >= timeout {
            return false;
        }
        clock.wait((timeout - elapsed).min(10_000));
    }
    true
}

fn delay(clock: &impl Clock, ns: u64) {
    let start = clock.now_ns();
    loop {
        let elapsed = clock.now_ns().wrapping_sub(start);
        if elapsed >= ns {
            break;
        }
        clock.wait(ns - elapsed);
    }
}

fn alloc_dma<A: DmaAlloc>(dma: &mut A, bytes: usize, below_4g: bool) -> Result<A::Buf, HdaError> {
    let buf = dma.alloc(bytes, below_4g).map_err(HdaError::Dma)?;
    let end = buf.bus().checked_add((bytes - 1) as u64);
    if buf.bus() & 127 != 0
        || buf.len() < bytes
        || !end.is_some_and(|last| !below_4g || last <= u32::MAX as u64)
    {
        dma.free(buf);
        return Err(HdaError::BadAlignment);
    }
    Ok(buf)
}

#[cfg(test)]
mod detached_tests {
    use super::*;
    use regs::*;
    use std::{
        collections::BTreeMap,
        sync::{
            atomic::{AtomicU64, Ordering},
            mpsc, Arc, Mutex,
        },
        time::Duration,
    };

    #[derive(Clone)]
    struct Buffer(u64, Arc<Mutex<Vec<u8>>>);
    impl DmaMem for Buffer {
        fn bus(&self) -> u64 {
            self.0
        }
        fn len(&self) -> usize {
            self.1.lock().unwrap().len()
        }
        fn read(&self, off: usize, dst: &mut [u8]) {
            dst.copy_from_slice(&self.1.lock().unwrap()[off..off + dst.len()]);
        }
        fn write(&self, off: usize, src: &[u8]) {
            self.1.lock().unwrap()[off..off + src.len()].copy_from_slice(src);
        }
        fn r32(&self, off: usize) -> u32 {
            let mut b = [0; 4];
            self.read(off, &mut b);
            u32::from_le_bytes(b)
        }
        fn w32(&self, off: usize, v: u32) {
            self.write(off, &v.to_le_bytes());
        }
        fn r64(&self, off: usize) -> u64 {
            let mut b = [0; 8];
            self.read(off, &mut b);
            u64::from_le_bytes(b)
        }
        fn w64(&self, off: usize, v: u64) {
            self.write(off, &v.to_le_bytes());
        }
    }

    // Unlike the single-threaded codec models, a blocked pin sense here owns
    // neither the register bank nor the DMA map. The link still advances both SDs.
    #[derive(Default)]
    struct Device {
        regs: Mutex<BTreeMap<u32, u32>>,
        buffers: Mutex<BTreeMap<u64, Buffer>>,
        time: AtomicU64,
        sense: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    }
    impl Device {
        fn get(&self, off: u32) -> u32 {
            *self.regs.lock().unwrap().get(&off).unwrap_or(&0)
        }
        fn put(&self, off: u32, v: u32) {
            self.regs.lock().unwrap().insert(off, v);
        }
        fn buffer(&self, addr: u64) -> Buffer {
            self.buffers.lock().unwrap()[&addr].clone()
        }

        fn reply(&self, cmd: u32) -> u32 {
            let nid = (cmd >> 20) & 255;
            match (nid, cmd & 0x000f_ffff) {
                (0, 0xf0004) => 0x1_0001, // one audio function group
                (1, 0xf0005) => 1,
                (1, 0xf0004) => 0x2_0004, // DAC, output pin, ADC, input pin
                (3, 0xf0009) => 0x40_0100,
                (4, 0xf0009) => 0x10_0100,
                (5, 0xf0009) => 0x40_0000,
                (3, 0xf000c) => 0x14, // output and jack detection
                (5, 0xf000c) => 0x20,
                (3 | 4, 0xf000e) => 1,
                (3, 0xf0200) => 2,
                (4, 0xf0200) => 5,
                (3, 0xf0900) => {
                    if let Some((entered, resume)) = self.sense.lock().unwrap().take() {
                        entered.send(()).unwrap();
                        resume.recv_timeout(Duration::from_secs(5)).unwrap();
                        return 0; // unplugged while both rings were pumping
                    }
                    1 << 31
                }
                _ => 0,
            }
        }
    }
    impl Mmio for Device {
        fn r8(&self, o: u32) -> u8 {
            self.get(o) as u8
        }
        fn r16(&self, o: u32) -> u16 {
            self.get(o) as u16
        }
        fn r32(&self, o: u32) -> u32 {
            self.get(o)
        }
        fn w8(&self, o: u32, v: u8) {
            self.put(o, if matches!(o, REG_CORBSTS | REG_RIRBSTS) { 0 } else { v.into() });
        }
        fn w16(&self, o: u32, v: u16) {
            if o == REG_CORBWP && self.get(REG_CORBCTL) & 2 != 0 {
                let cmd = self.buffer(self.r64(REG_CORBLBASE)).r32(usize::from(v) * 4);
                let reply = self.reply(cmd);
                let wp = (self.get(REG_RIRBWP) + 1) & 255;
                self.buffer(self.r64(REG_RIRBLBASE)).w64(wp as usize * 8, u64::from(reply));
                self.put(REG_RIRBWP, wp);
            }
            self.put(o, if matches!(o, REG_RIRBWP | REG_STATESTS) { 0 } else { v.into() });
        }
        fn w32(&self, o: u32, v: u32) {
            self.put(o, v);
            if o == REG_GCTL && v == GCTL_CRST {
                self.put(REG_STATESTS, 1);
            }
        }
    }
    impl Clock for Device {
        fn now_ns(&self) -> u64 {
            self.time.load(Ordering::Relaxed)
        }
        fn wait(&self, ns: u64) {
            self.time.fetch_add(ns, Ordering::Relaxed);
        }
    }
    impl ConfigAccess for Device {
        fn read32(&self, _: u16) -> u32 {
            0
        }
        fn write32(&self, _: u16, _: u32) {}
    }
    struct Allocator<'a> {
        device: &'a Device,
        next: u64,
    }
    impl DmaAlloc for Allocator<'_> {
        type Buf = Buffer;
        fn alloc(&mut self, len: usize, _: bool) -> Result<Buffer, HalError> {
            let buf = Buffer(self.next, Arc::new(Mutex::new(vec![0; len])));
            self.next += len.next_multiple_of(4096) as u64;
            self.device.buffers.lock().unwrap().insert(buf.bus(), buf.clone());
            Ok(buf)
        }
        fn free(&mut self, b: Buffer) {
            assert!(self.device.buffers.lock().unwrap().remove(&b.bus()).is_some());
        }
    }

    #[test]
    fn detached_playback_and_capture_advance_during_blocked_pin_sense() {
        let d = Device::default();
        for r in [REG_CORBSIZE, REG_RIRBSIZE] {
            d.put(r, 0x40);
        }
        d.put(REG_GCAP, 0x1101);
        let mut dma = Allocator { device: &d, next: 4096 };
        let mut h = HdaController::probe_and_init(0, &d, &d, &mut dma, &d).unwrap();
        let spk = h.endpoints().iter().position(|e| e.dir == EndpointDir::Output).unwrap();
        let mic = h.endpoints().iter().position(|e| e.dir == EndpointDir::Input).unwrap();
        let mut out = h.open_output_detached(spk, &mut dma, &d).unwrap();
        let mut input = h.open_input_detached(mic, &mut dma, &d).unwrap();
        assert_ne!(out.0, input.0);
        assert!(h.open_output(spk, &mut dma, &d).is_err(), "detached route is reserved");
        assert!(h.close_stream(input.0, &mut dma, &d).is_err(), "pump still owns the DMA");
        let pcm = |sd| d.buffer(d.buffer(d.r64(sd_base(sd) + SD_BDPL)).r64(0));
        pcm(0).write(0, &(-987i16).to_le_bytes());
        let (entered, pending) = mpsc::channel();
        let (resume, suspended) = mpsc::channel();
        *d.sense.lock().unwrap() = Some((entered, suspended));
        d.wait(250_000_000);
        std::thread::scope(|scope| {
            let poll = scope.spawn(|| h.poll_events(&d));
            pending.recv_timeout(Duration::from_secs(5)).unwrap();
            for sd in [0, 1] {
                d.put(sd_base(sd) + SD_LPIB, 1024);
            }
            assert_eq!(out.1.pump_output(&d, None, |samples| samples.fill(321)), 1);
            assert_eq!(input.1.pump_input(&d, None, |samples| assert_eq!(samples[0], -987)), 1);
            assert_eq!(pcm(1).r32(0), (321 << 16) | 321);
            resume.send(()).unwrap();
            assert_eq!(poll.join().unwrap(), Ok(true));
        });
        let tags = (out.0, input.0);
        h.close_detached_stream(out, &mut dma, &d).unwrap();
        h.close_detached_stream(input, &mut dma, &d).unwrap();
        assert_eq!(h.open_output(spk, &mut dma, &d), Ok(tags.0));
        assert_eq!(h.open_input(mic, &mut dma, &d), Ok(tags.1));
        h.shutdown(&mut dma, &d);
        assert!(d.buffers.lock().unwrap().is_empty(), "all DMA returned after tag and SD reuse");
    }
}
