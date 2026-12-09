//! MKPSVM02 state fields in wire order. Integers (including lengths) are LE.
use super::*;
use crate::dev::{
    cow_fs::NAME_MAX, fuse_wire::*, pl011::PL011_RING_CAP, virtio_console::*,
    virtio_fs::{FS_QUEUES, MAX_DIR_CURSORS, MAX_OPEN_HANDLES}, ConsoleControl, ConsolePortState, OpenHandle, VirtqueueState,
};
use alloc::string::String;

pub(super) struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (part, rest) = self.0.split_at_checked(n).ok_or(invalid("truncated field"))?;
        self.0 = rest;
        Ok(part)
    }
    fn count(&mut self, max: usize, minimum_width: usize) -> Result<usize> {
        let n = usize::try_from(u64::get(self)?).map_err(|_| invalid("field length"))?;
        if n > max || n > self.0.len() / minimum_width { return Err(invalid("field length")); }
        Ok(n)
    }
    fn bytes(&mut self, max: usize) -> Result<&'a [u8]> {
        let n = self.count(max, 1)?;
        self.take(n)
    }
    fn string(&mut self, max: usize) -> Result<String> {
        core::str::from_utf8(self.bytes(max)?).map(String::from).map_err(|_| invalid("UTF-8"))
    }
}
pub(super) trait Wire: Sized {
    fn put(&self, out: &mut Vec<u8>);
    fn get(input: &mut Reader<'_>) -> Result<Self>;
}

macro_rules! numbers {
    ($($t:ty),*) => { $(impl Wire for $t {
        fn put(&self, out: &mut Vec<u8>) { out.extend_from_slice(&self.to_le_bytes()); }
        fn get(r: &mut Reader<'_>) -> Result<Self> {
            Ok(Self::from_le_bytes(r.take(core::mem::size_of::<Self>())?.try_into().unwrap()))
        }
    })* };
}
numbers!(u8, u16, u32, u64, u128);

impl Wire for bool {
    fn put(&self, out: &mut Vec<u8>) { out.push(u8::from(*self)); }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        match u8::get(r)? { 0 => Ok(false), 1 => Ok(true), _ => Err(invalid("boolean")) }
    }
}
impl Wire for Option<bool> {
    fn put(&self, out: &mut Vec<u8>) { out.push(self.map_or(0, |v| 1 + u8::from(v))); }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        match u8::get(r)? { 0 => Ok(None), 1 => Ok(Some(false)), 2 => Ok(Some(true)), _ => Err(invalid("optional boolean")) }
    }
}
impl<T: Wire + Copy + Default, const N: usize> Wire for [T; N] {
    fn put(&self, out: &mut Vec<u8>) { for value in self { value.put(out); } }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        let mut values = [T::default(); N];
        for v in &mut values { *v = T::get(r)?; }
        Ok(values)
    }
}

macro_rules! fields {
    ($ty:ty, $($f:ident),+ $(,)?) => {
        impl Wire for $ty {
            fn put(&self, out: &mut Vec<u8>) { $(self.$f.put(out);)+ }
            fn get(r: &mut Reader<'_>) -> Result<Self> { Ok(Self { $($f: Wire::get(r)?),+ }) }
        }
    };
}

fields!(ExclusiveMonitor, active, granule_addr, size);
fields!(Cpu, regs, v, pc, nzcv, daif, el, sp_sel, pstate_il, sp_el0, sp_el1, sctlr_el1, tcr_el1,
    ttbr0_el1, ttbr1_el1, mair_el1, vbar_el1, elr_el1, spsr_el1, esr_el1, far_el1, par_el1, tpidr_el0,
    tpidr_el1, tpidrro_el0, cpacr_el1, cntkctl_el1, fpcr, fpsr, exclusive, tlb_gen, csselr_el1, contextidr_el1,
    cntv_ctl_el0, cntv_cval_el0, cntp_ctl_el0, cntp_cval_el0, cur_asid, retired_insns, virtual_ticks,
    insn_tick_rem, halted, wfi);
fields!(GenericTimerState, virtual_ticks, insn_tick_rem, cntv_ctl_el0, cntv_cval_el0, cntp_ctl_el0, cntp_cval_el0,
    cntkctl_el1, wall_epoch_ns, wall_anchor_ticks);
fields!(GicV2State, gicd_ctlr, gicc_ctlr, pmr, bpr, enabled, sw_pending, line_level, active, priority, targets, icfgr);
fields!(VirtqueueState, size, ready, desc, avail, used, next_avail, next_used);
fields!(ConsoleControl, id, event, value);

fn bytes(out: &mut Vec<u8>, data: &[u8]) {
    (data.len() as u64).put(out);
    out.extend_from_slice(data);
}

impl Wire for SoftVmConfig {
    fn put(&self, out: &mut Vec<u8>) {
        self.ram_bytes.put(out);
        (self.code_cache_pages as u64).put(out);
        out.extend_from_slice(&[0; 32]);
        bytes(out, self.cmdline.as_bytes());
    }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        let config = Self {
            ram_bytes: u64::get(r)?,
            code_cache_pages: usize::try_from(u64::get(r)?).map_err(|_| invalid("code cache size"))?,
            rng_seed: Wire::get(r)?,
            cmdline: r.string(crate::boot::DTB_MAX_BYTES as usize)?,
        };
        config.validate().map_err(|_| invalid("configuration"))?;
        if config.rng_seed != [0; 32] { return Err(invalid("serialized RNG seed")); }
        Ok(config)
    }
}

impl Wire for Pl011State {
    fn put(&self, out: &mut Vec<u8>) {
        bytes(out, &self.tx);
        bytes(out, &self.rx);
        [self.ris, self.imsc, self.cr, self.lcr_h, self.ibrd, self.fbrd, self.ifls, self.dmacr].put(out);
    }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        let tx = r.bytes(PL011_RING_CAP)?.to_vec();
        let rx = r.bytes(PL011_RING_CAP)?.to_vec();
        let [ris, imsc, cr, lcr_h, ibrd, fbrd, ifls, dmacr] = Wire::get(r)?;
        Ok(Self { tx, rx, ris, imsc, cr, lcr_h, ibrd, fbrd, ifls, dmacr })
    }
}

impl VirtioTransportState {
    pub(super) fn put_transport(&self, out: &mut Vec<u8>) {
        [self.status, self.device_features_sel, self.driver_features_sel].put(out);
        self.driver_features.put(out);
        [self.queue_sel, self.interrupt_status, self.shm_sel].put(out);
        self.notify_pending.put(out);
        (self.queues.len() as u64).put(out);
        for queue in &self.queues { queue.put(out); }
    }

    pub(super) fn get_transport(r: &mut Reader<'_>, expected: usize) -> Result<Self> {
        let [status, device_features_sel, driver_features_sel] = Wire::get(r)?;
        let driver_features = u64::get(r)?;
        let [queue_sel, interrupt_status, shm_sel] = Wire::get(r)?;
        let notify_pending = bool::get(r)?;
        if r.count(expected, 31)? != expected { return Err(invalid("queue count")); }
        let queues = (0..expected).map(|_| VirtqueueState::get(r)).collect::<Result<_>>()?;
        Ok(Self { status, device_features_sel, driver_features_sel, driver_features, queue_sel, interrupt_status,
            shm_sel, notify_pending, queues })
    }
}

impl Wire for ConsolePortState {
    fn put(&self, out: &mut Vec<u8>) {
        bytes(out, &self.rx);
        bytes(out, &self.tx);
        [self.guest_open, self.host_open, self.guest_ready].put(out);
        self.truncated.put(out);
    }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        let rx = r.bytes(CONSOLE_PORT_BUFFER)?.to_vec();
        let tx = r.bytes(CONSOLE_PORT_BUFFER)?.to_vec();
        let [guest_open, host_open, guest_ready] = Wire::get(r)?;
        Ok(Self { rx, tx, guest_open, host_open, guest_ready, truncated: u64::get(r)? })
    }
}

impl Wire for VirtioConsoleSnapshot {
    fn put(&self, out: &mut Vec<u8>) {
        self.transport.put_transport(out);
        for p in &self.ports { p.put(out); }
        self.device_ready.put(out);
        self.handshake_sent.put(out);
        self.pending_port_open.put(out);
        self.ctrl_dropped.put(out);
        (self.ctrl_out.len() as u64).put(out);
        for message in &self.ctrl_out { message.put(out); }
    }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        let transport = VirtioTransportState::get_transport(r, CONSOLE_QUEUES)?;
        let ports = [ConsolePortState::get(r)?, ConsolePortState::get(r)?];
        let device_ready = bool::get(r)?;
        let handshake_sent = Wire::get(r)?;
        let pending_port_open = Wire::get(r)?;
        let ctrl_dropped = u64::get(r)?;
        let count = r.count(CONSOLE_CTRL_QUEUE_CAP, 8)?;
        let ctrl_out = (0..count).map(|_| ConsoleControl::get(r)).collect::<Result<_>>()?;
        Ok(Self { transport, ports, device_ready, handshake_sent, pending_port_open, ctrl_dropped, ctrl_out })
    }
}

pub(super) fn put_state(s: &TemplateSnapshot, out: &mut Vec<u8>) {
    s.config.put(out);
    s.cpu.put(out);
    s.timer.put(out);
    s.gic.put(out);
    s.uart.put(out);
    s.virtio_cost_pending.put(out);
    s.virtio_console.put(out);
    s.virtio_fs.put_transport(out);
}

pub(super) fn get_state(r: &mut Reader<'_>, image_binding_hash: [u8; 32], checkpoint_only: bool) -> Result<TemplateSnapshot> {
    let config = SoftVmConfig::get(r)?;
    Ok(TemplateSnapshot {
        valid_pages: (config.ram_bytes / PAGE_SIZE) as usize, ram_base: RAM_BASE, ram_pages: Vec::new(), config,
        image_binding_hash, checkpoint_only, cpu: Wire::get(r)?, timer: Wire::get(r)?, gic: Wire::get(r)?,
        uart: Wire::get(r)?, virtio_cost_pending: Wire::get(r)?, virtio_console: Wire::get(r)?,
        virtio_fs: VirtioTransportState::get_transport(r, FS_QUEUES)?,
    })
}

impl Wire for FuseServerState {
    fn put(&self, out: &mut Vec<u8>) {
        self.mounted.put(out);
        [self.proto_minor, self.flags, self.max_write, self.max_readahead].put(out);
        self.next_fh.put(out);
        (self.open_files.len() as u64).put(out);
        for (fh, h) in &self.open_files {
            fh.put(out);
            h.ino.put(out);
            h.dir.put(out);
            h.access_mode.put(out);
            h.next_cookie.put(out);
            h.last_version.put(out);
            (h.marks.len() as u64).put(out);
            for (cookie, version, name) in &h.marks {
                cookie.put(out);
                version.put(out);
                bytes(out, name.as_bytes());
            }
            (h.batch.len() as u64).put(out);
            for (cookie, name) in &h.batch {
                cookie.put(out);
                bytes(out, name.as_bytes());
            }
        }
    }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        let mounted = bool::get(r)?;
        let [proto_minor, flags, max_write, max_readahead] = Wire::get(r)?;
        let next_fh = u64::get(r)?;
        let n = r.count(MAX_OPEN_HANDLES, 50)?;
        let mut remaining = MAX_DIR_CURSORS;
        let mut open_files = Vec::with_capacity(n);
        for _ in 0..n {
            let fh = u64::get(r)?;
            let ino = u64::get(r)?;
            let dir = bool::get(r)?;
            let access_mode = u8::get(r)?;
            let next_cookie = u64::get(r)?;
            let last_version = u64::get(r)?;
            let n = r.count(remaining, 24)?;
            remaining -= n;
            let marks = (0..n).map(|_| Ok((u64::get(r)?, u64::get(r)?, r.string(NAME_MAX)?))).collect::<Result<_>>()?;
            let n = r.count(remaining, 16)?;
            remaining -= n;
            let batch = (0..n).map(|_| Ok((u64::get(r)?, r.string(NAME_MAX)?))).collect::<Result<_>>()?;
            open_files.push((fh, OpenHandle { ino, dir, access_mode, next_cookie, last_version, marks, batch }));
        }
        Ok(Self { mounted, proto_minor, flags, max_write, max_readahead, next_fh, open_files })
    }
}

pub(super) fn check_fuse(s: &FuseServerState) -> Result<()> {
    if matches!(s.next_fh, 0 | u64::MAX) || !matches!(s.proto_minor, 0 | FUSE_KERNEL_MINOR)
        || (s.mounted && s.proto_minor != FUSE_KERNEL_MINOR) || (!s.mounted && !s.open_files.is_empty())
        || s.flags & !SUPPORTED_INIT_FLAGS != 0 || s.max_write > FS_MAX_IO || s.max_readahead > FS_MAX_IO {
        return Err(invalid("FUSE session"));
    }
    let mut ids = Vec::with_capacity(s.open_files.len());
    for (fh, h) in &s.open_files {
        if *fh == 0 || *fh >= s.next_fh || h.ino == 0 || h.access_mode > 2 || !h.snapshot_cookies_valid() {
            return Err(invalid("FUSE handle"));
        }
        ids.push(*fh);
    }
    ids.sort_unstable();
    if ids.windows(2).any(|p| p[0] == p[1]) { return Err(invalid("duplicate FUSE handle")); }
    Ok(())
}
