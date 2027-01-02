//! One PCI audio function. The caller owns the allocator and supplies the clock.
use crate::{
    alloc_dma,
    codec::{discover, AudioEndpoint, CodecIo, EndpointDir, Group, JackKind},
    delay,
    regs::*,
    stream::*,
    verb::CorbRirb,
    wait_until, HdaError,
};
use alloc::vec::Vec;
use core::mem::ManuallyDrop;
use makepad_os_core::{
    drv::{Clock, DmaAlloc, DmaMem, Mmio},
    hal::HalError,
    pci::{find_cap, ConfigAccess, PCI_CAP_ID_EXP, PCI_CMD_BUS_MASTER, PCI_CMD_MEM_SPACE},
};

struct Active<B: DmaMem> {
    tag: u8,
    sd: u8,
    endpoint: usize,
    // A detached descriptor still reserves its tag, SD and codec path.
    stream: Option<HdaStream<B>>,
}

#[must_use = "shut down the controller to release its DMA buffers"]
pub struct HdaController<M: Mmio, A: DmaAlloc> {
    mmio: M,
    rings: CorbRirb<A::Buf>,
    dpl: ManuallyDrop<A::Buf>,
    below_4g: bool,
    iss: u8,
    oss: u8,
    total: u8,
    groups: Vec<Group>,
    endpoints: Vec<AudioEndpoint>,
    group_for: Vec<usize>,
    active: Vec<Active<A::Buf>>,
    last_sense: u64,
}

/// Enter link reset from either a firmware-owned running controller or a cold start.
fn enter_reset(mmio: &impl Mmio, clock: &impl Clock) -> Result<(), HdaError> {
    if mmio.r32(REG_GCTL) & GCTL_CRST != 0 {
        let cap = mmio.r16(REG_GCAP);
        let streams = ((cap >> 8) & 15) + (cap >> 12) + ((cap >> 3) & 31);
        if streams > 30 {
            return Err(HdaError::NoAudioPath);
        }
        mmio.w32(REG_INTCTL, 0);
        mmio.w16(REG_WAKEEN, 0);
        mmio.w8(REG_CORBCTL, 0);
        mmio.w8(REG_RIRBCTL, 0);
        for sd in 0..streams as u8 {
            mmio.w16(sd_base(sd) + SD_CTL, 0);
        }
        let stopped = wait_until(clock, 50_000_000, || {
            (mmio.r8(REG_CORBCTL) | mmio.r8(REG_RIRBCTL)) & 2 == 0
                && (0..streams as u8).all(|sd| mmio.r16(sd_base(sd) + SD_CTL) & SD_RUN == 0)
        });
        if !stopped {
            return Err(HdaError::ResetTimeout);
        }
        mmio.w32(REG_DPLBASE, 0);
    }
    mmio.w32(REG_GCTL, 0);
    if wait_until(clock, 50_000_000, || mmio.r32(REG_GCTL) & GCTL_CRST == 0) {
        Ok(())
    } else {
        Err(HdaError::ResetTimeout)
    }
}

impl<M: Mmio, A: DmaAlloc> HdaController<M, A> {
    pub fn probe_and_init(
        controller_idx: u8,
        mmio: M,
        cfg: &impl ConfigAccess,
        dma: &mut A,
        clock: &impl Clock,
    ) -> Result<Self, HdaError> {
        let cap = u16::from(find_cap(cfg, PCI_CAP_ID_EXP));
        if cap != 0 {
            // The neighboring PCIe Device Status halfword is W1C. Write zeros to it.
            let ctl = cfg.read16(cap + 8) & !(1 << 11);
            cfg.write32(cap + 8, u32::from(ctl));
        }
        let cmd = cfg.read16(4) | PCI_CMD_MEM_SPACE | PCI_CMD_BUS_MASTER;
        cfg.write32(4, u32::from(cmd));

        enter_reset(&mmio, clock)?;
        // STATESTS survives link reset. Discard wake indications from the previous owner.
        mmio.w16(REG_STATESTS, 0x7fff);
        delay(clock, 100_000);
        mmio.w32(REG_GCTL, GCTL_CRST);
        if !wait_until(clock, 50_000_000, || mmio.r32(REG_GCTL) & GCTL_CRST != 0) {
            return Err(HdaError::ResetTimeout);
        }
        delay(clock, 1_000_000);
        let presence = mmio.r16(REG_STATESTS) & 0x7fff;
        if presence == 0 {
            return Err(HdaError::NoCodecs);
        }
        mmio.w16(REG_STATESTS, presence);
        let cap = mmio.r16(REG_GCAP);
        let below_4g = cap & 1 == 0;
        let iss = ((cap >> 8) & 15) as u8;
        let oss = (cap >> 12) as u8;
        let total = iss + oss + ((cap >> 3) & 31) as u8;
        if total == 0 || total > 30 {
            return Err(HdaError::NoAudioPath);
        }
        let rings = CorbRirb::init(&mmio, dma, clock, below_4g)?;
        let dpl = match alloc_dma(dma, (usize::from(total) * 8).max(128), below_4g) {
            Ok(b) => b,
            Err(e) => {
                rings.shutdown(&mmio, dma);
                return Err(e);
            }
        };
        mmio.w32(REG_DPUBASE, (dpl.bus() >> 32) as u32);
        mmio.w32(REG_DPLBASE, dpl.bus() as u32 | 1);
        mmio.w32(REG_GCTL, GCTL_CRST | GCTL_UNSOL);
        let mut this = Self {
            mmio,
            rings,
            dpl: ManuallyDrop::new(dpl),
            below_4g,
            iss,
            oss,
            total,
            groups: Vec::new(),
            endpoints: Vec::new(),
            group_for: Vec::new(),
            active: Vec::new(),
            last_sense: clock.now_ns(),
        };
        for cad in 0..15 {
            if presence & (1 << cad) == 0 {
                continue;
            }
            let mut io = CodecIo { mmio: &this.mmio, rings: &mut this.rings, clock, cad };
            if let Err(e) =
                discover(&mut io, controller_idx, &mut this.groups, &mut this.endpoints, &mut this.group_for)
            {
                this.shutdown(dma, clock);
                return Err(e);
            }
        }
        if this.endpoints.is_empty() {
            this.shutdown(dma, clock);
            return Err(HdaError::NoAudioPath);
        }
        this.mmio.w32(REG_INTCTL, INT_GLOBAL | INT_CONTROLLER);
        Ok(this)
    }

    pub fn endpoints(&self) -> &[AudioEndpoint] {
        &self.endpoints
    }

    /// SD number for acknowledging the detached ring's buffer-completion interrupts.
    pub fn stream_descriptor(&self, tag: u8) -> Option<u8> {
        self.active.iter().find(|a| a.tag == tag).map(|a| a.sd)
    }
    /// HDA link wall clock, ticking at 24 MHz modulo 2^32.
    pub fn wall_clock(&self) -> u32 {
        self.mmio.r32(REG_WALCLK)
    }

    pub fn open_output(
        &mut self,
        endpoint_idx: usize,
        dma: &mut A,
        clock: &impl Clock,
    ) -> Result<u8, HdaError> {
        self.open(endpoint_idx, EndpointDir::Output, dma, clock)
    }
    pub fn open_input(
        &mut self,
        endpoint_idx: usize,
        dma: &mut A,
        clock: &impl Clock,
    ) -> Result<u8, HdaError> {
        self.open(endpoint_idx, EndpointDir::Input, dma, clock)
    }

    /// Transfer the PCM ring to its pump. Return the pair to this controller before shutdown.
    pub fn open_output_detached(
        &mut self, endpoint_idx: usize, dma: &mut A, clock: &impl Clock,
    ) -> Result<(u8, HdaStream<A::Buf>), HdaError> {
        self.open_detached(endpoint_idx, EndpointDir::Output, dma, clock)
    }

    /// Capture counterpart of `open_output_detached`. Pump with this function's MMIO and LPIB.
    pub fn open_input_detached(
        &mut self, endpoint_idx: usize, dma: &mut A, clock: &impl Clock,
    ) -> Result<(u8, HdaStream<A::Buf>), HdaError> {
        self.open_detached(endpoint_idx, EndpointDir::Input, dma, clock)
    }

    fn open_detached(
        &mut self, idx: usize, dir: EndpointDir, dma: &mut A, clock: &impl Clock,
    ) -> Result<(u8, HdaStream<A::Buf>), HdaError> {
        let (tag, sd, stream) = self.open_new(idx, dir, dma, clock)?;
        self.active.push(Active { tag, sd, endpoint: idx, stream: None });
        Ok((tag, stream))
    }

    /// Rejoin the original (tag, stream) pair and stop it through the normal control path.
    /// On a stop timeout the controller retains ownership for retry or reset.
    pub fn close_detached_stream(
        &mut self, (tag, stream): (u8, HdaStream<A::Buf>), dma: &mut A, clock: &impl Clock,
    ) -> Result<(), HdaError> {
        let a = self.active.iter_mut().find(|a| a.tag == tag && a.stream.is_none())
            .ok_or(HdaError::NoAudioPath)?;
        a.stream = Some(stream);
        self.close_stream(tag, dma, clock)
    }

    fn open(
        &mut self,
        idx: usize,
        dir: EndpointDir,
        dma: &mut A,
        clock: &impl Clock,
    ) -> Result<u8, HdaError> {
        if let Some(active) = self.active.iter().find(|a| a.endpoint == idx && self.endpoints[idx].dir == dir && a.stream.is_some()) {
            return Ok(active.tag);
        }
        let (tag, sd, stream) = self.open_new(idx, dir, dma, clock)?;
        self.active.push(Active { tag, sd, endpoint: idx, stream: Some(stream) });
        Ok(tag)
    }

    fn open_new(
        &mut self, idx: usize, dir: EndpointDir, dma: &mut A, clock: &impl Clock,
    ) -> Result<(u8, u8, HdaStream<A::Buf>), HdaError> {
        let ep = self.endpoints.get(idx).filter(|e| e.dir == dir).ok_or(HdaError::NoAudioPath)?;
        if self.active.iter().any(|a| a.endpoint == idx) {
            return Err(HdaError::NoAudioPath);
        }
        let tag = (1..=15).find(|t| self.active.iter().all(|a| a.tag != *t)).ok_or(HdaError::NoAudioPath)?;
        let dedicated = if dir == EndpointDir::Input { 0..self.iss } else { self.iss..self.iss + self.oss };
        let sd = dedicated
            .chain(self.iss + self.oss..self.total)
            .find(|s| self.active.iter().all(|a| a.sd != *s))
            .ok_or(HdaError::NoAudioPath)?;
        let mut busy = [false; 256];
        for a in &self.active {
            let other = &self.endpoints[a.endpoint];
            if other.cad == ep.cad {
                for &n in &other.path_nids {
                    busy[n as usize] = true;
                }
            }
        }
        let group = &self.groups[self.group_for[idx]];
        let path = group.path(ep.pin_nid, dir, &busy).ok_or(HdaError::NoAudioPath)?;
        let mut stream = HdaStream::open(
            &self.mmio,
            dma,
            clock,
            sd,
            tag,
            StreamFormat::PCM_48KHZ_S16_STEREO,
            DEFAULT_PERIOD_FRAMES,
            DEFAULT_PERIODS,
            self.below_4g,
        )?;
        // DIR is writable only on bidirectional descriptors; 1 selects output.
        if sd >= self.iss + self.oss && dir == EndpointDir::Output {
            self.mmio.w8(sd_base(sd) + SD_TAG, (tag << 4) | 8);
        }
        let mut selected = ep.clone();
        selected.converter_nid = if dir == EndpointDir::Output { path[0] } else { *path.last().unwrap() };
        selected.path_nids = path;
        let mut io = CodecIo { mmio: &self.mmio, rings: &mut self.rings, clock, cad: ep.cad };
        if let Err(e) = group.configure(&mut io, &selected, tag) {
            let _ = group.disconnect(&mut io, &selected);
            stream.close(&self.mmio, dma, clock);
            return Err(e);
        }
        self.endpoints[idx] = selected;
        self.dpl.w32(usize::from(sd) * 8, 0);
        self.mmio.w32(REG_INTCTL, self.mmio.r32(REG_INTCTL) | (1 << sd));
        stream.start(&self.mmio);
        Ok((tag, sd, stream))
    }

    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "render callback, Mmio and DmaMem are caller-supplied traits"))]
    pub fn pump_output(&mut self, tag: u8, render: impl FnMut(&mut [i16])) -> usize {
        let active = self.active.as_mut_slice();
        let endpoints = self.endpoints.as_slice();
        let mut i = 0;
        while i < active.len() {
            let ep = active[i].endpoint;
            if active[i].tag == tag && matches!(endpoints[ep].dir, EndpointDir::Output) {
                return match active[i].stream.as_mut() {
                    Some(s) => s.pump_output(&self.mmio, Some(&self.dpl), render),
                    None => 0,
                };
            }
            i += 1;
        }
        0
    }
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "capture callback, Mmio and DmaMem are caller-supplied traits"))]
    pub fn pump_input(&mut self, tag: u8, capture: impl FnMut(&[i16])) -> usize {
        let active = self.active.as_mut_slice();
        let endpoints = self.endpoints.as_slice();
        let mut i = 0;
        while i < active.len() {
            let ep = active[i].endpoint;
            if active[i].tag == tag && matches!(endpoints[ep].dir, EndpointDir::Input) {
                return match active[i].stream.as_mut() {
                    Some(s) => s.pump_input(&self.mmio, Some(&self.dpl), capture),
                    None => 0,
                };
            }
            i += 1;
        }
        0
    }

    pub fn close_stream(&mut self, tag: u8, dma: &mut A, clock: &impl Clock) -> Result<(), HdaError> {
        let i = self.active.iter().position(|a| a.tag == tag).ok_or(HdaError::NoAudioPath)?;
        self.active[i].stream.as_mut().ok_or(HdaError::NoAudioPath)?.stop(&self.mmio, clock)?;
        let a = self.active.swap_remove(i);
        self.mmio.w32(REG_INTCTL, self.mmio.r32(REG_INTCTL) & !(1 << a.sd));
        let ep = &self.endpoints[a.endpoint];
        let mut io = CodecIo { mmio: &self.mmio, rings: &mut self.rings, clock, cad: ep.cad };
        let result = self.groups[self.group_for[a.endpoint]].disconnect(&mut io, ep);
        a.stream.unwrap().close(&self.mmio, dma, clock);
        result
    }

    pub fn poll_events(&mut self, clock: &impl Clock) -> Result<bool, HdaError> {
        let ints = self.mmio.r32(REG_INTSTS);
        let mut failed = false;
        for a in &self.active {
            if ints & (1 << a.sd) != 0 {
                let mask = if a.stream.is_some() { SD_IRQS } else { 0x18 };
                let sts = self.mmio.r8(sd_base(a.sd) + SD_STS) & mask;
                self.mmio.w8(sd_base(a.sd) + SD_STS, sts);
                failed |= sts & 0x18 != 0;
            }
        }
        self.rings.service(&self.mmio)?;
        let mut tags = [0u64; 16];
        while let Some(e) = self.rings.pop_event() {
            tags[e.cad as usize] |= 1 << e.tag;
        }
        // Some analog codecs lack unsolicited reporting. An HDMI sink can also
        // supply ELD after the original presence interrupt.
        let periodic = clock.now_ns().wrapping_sub(self.last_sense) >= 250_000_000;
        if periodic {
            self.last_sense = clock.now_ns();
        }
        let mut changed = false;
        for (i, ep) in self.endpoints.iter_mut().enumerate() {
            let digital = matches!(ep.jack_kind, JackKind::Hdmi | JackKind::DisplayPort);
            if tags[ep.cad as usize] & (1 << ep.unsol_tag) != 0
                || (periodic && (ep.unsol_tag == 0 || (ep.connected && digital && ep.eld.is_none())))
            {
                let mut io = CodecIo { mmio: &self.mmio, rings: &mut self.rings, clock, cad: ep.cad };
                let group = &self.groups[self.group_for[i]];
                if group.refresh(&mut io, ep)? {
                    changed = true;
                    if digital && ep.connected {
                        if let Some(a) = self.active.iter().find(|a| a.endpoint == i) {
                            group.configure(&mut io, ep, a.tag)?;
                        }
                    }
                }
            }
        }
        if failed {
            return Err(HdaError::Dma(HalError::Io));
        }
        Ok(changed)
    }

    pub fn shutdown(mut self, dma: &mut A, clock: &impl Clock) {
        if enter_reset(&self.mmio, clock).is_err() {
            // A failed stop or reset leaves the device with live bus addresses.
            return;
        }
        for a in self.active.drain(..) {
            if let Some(stream) = a.stream {
                stream.release(dma);
            }
        }
        self.rings.release(dma);
        dma.free(ManuallyDrop::into_inner(self.dpl));
    }
}
