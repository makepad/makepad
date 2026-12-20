// SPDX-License-Identifier: MIT OR Apache-2.0
//! NvDisplay cursor plane. See os/docs/hw/nvidia/gb202-display.md.
//! Core changes the image. Pointer motion alone needs four PIO methods.
#![forbid(unsafe_code)]

use super::*;

const CURSOR_BASE: u32 = 48; // + physical head
const SIDE: u32 = 256;
const FREE: u32 = 8;
const CONTROL: u32 = 0x209c;
const ADDRESS_HI: u32 = 0x2170;
const ADDRESS_LO: u32 = 0x2178;
const A8R8G8B8: u32 = 0xcf;

/// A copy of the texture at the command boundary. Padding outside it is transparent.
pub struct CursorImage {
    size: u32,
    hotspot: [u32; 2],
    pixels: Vec<u8>,
}

pub enum CursorUpdate<'a> {
    Image(&'a CursorImage),
    Clear,
    Move,
}

fn image_bytes(image: &Surface3d) -> Result<usize, NvError> {
    if image.format.is_depth() || image.w > SIDE || image.h > SIDE ||
        *image != Surface3d::image(image.ptr, image.w, image.h, image.format)? {
        return Err(NvError::InvalidArg("invalid cursor image"));
    }
    Ok((image.w * image.h * image.format.bytes_per_texel()) as usize)
}

impl CursorImage {
    fn read<T: NvTransport>(src: &DmaBuf<'_, T>, offset: usize, image: &Surface3d, hotspot: [f32; 2]) -> Result<Self, NvError> {
        src.sync_range(offset, image_bytes(image)?)?;
        let size = image.w.max(image.h).max(32).next_power_of_two();
        let stride = (size * 4) as usize;
        let hotspot = hotspot.map(|v| (v.round() as u32).min(size - 1));
        let bpp = image.format.bytes_per_texel() as usize;
        let mut pixels = vec![0; stride * size as usize];
        let mut scratch = [0; SIDE as usize * 16];
        let row = &mut scratch[..image.w as usize * bpp];
        for (y, dst) in pixels.chunks_exact_mut(stride).take(image.h as usize).enumerate() {
            src.read(offset + y * row.len(), row)?;
            if image.format == SurfaceFormat::Bgra8 {
                dst[..row.len()].copy_from_slice(row);
                continue;
            }
            for (p, out) in row.chunks_exact(bpp).zip(dst.chunks_exact_mut(4)) {
                let byte = |v: f32| (v * 255.0 + 0.5) as u8;
                let channel = |i: usize| match image.format {
                    SurfaceFormat::Rgba16F => byte(makepad_os_nv_sass::lower::half_float(u16::from_le_bytes([p[i * 2], p[i * 2 + 1]]))),
                    SurfaceFormat::Rgba32F => byte(f32::from_bits(le32(p, i * 4))),
                    _ => p[i],
                };
                out.copy_from_slice(&[channel(2), channel(1), channel(0), channel(3)]);
            }
        }
        Ok(Self { size, hotspot, pixels })
    }

    fn bind(&self, head: u32, bounds: u32, address: u64, notifier: u64) -> Result<DispPushBuf, NvError> {
        let mut pb = DispPushBuf::new();
        let base = head * nvca7d::HEAD_STRIDE;
        let coherent = |address| DispAddress { address, target: AddressTarget::PhysicalPciCoherent }.words();
        let [hi, lo] = coherent(address)?;
        let [x, y] = self.hotspot;
        let size = self.size.ilog2() - 5;
        let control = (1 << 31) | y << 20 | x << 12 | size << 8 | A8R8G8B8;
        // Premultiplied pixels: source + (1 - source alpha) * viewport.
        let composition = 255 | 2 << 8 | 7 << 12;
        pb.method(nvca7d::SET_SURFACE_ADDRESS_HI_NOTIFIER, &coherent(notifier)?)?;
        pb.method(nvca7d::SET_NOTIFIER_CONTROL, &[nvca7d::NOTIFY_ENABLE | 1])?;
        pb.method(base + nvca7d::HEAD_SET_HEAD_USAGE_BOUNDS, &[bounds])?;
        pb.method(base + 0x2098, &[0, control, composition])?;
        pb.method(base + ADDRESS_HI, &[hi])?;
        pb.method(base + ADDRESS_LO, &[lo])?;
        pb.method(base + 0x2440, &[1])?;
        pb.method(nvca7d::SET_INTERLOCK_FLAGS, &[1 << head, 0])?;
        pb.method(nvca7d::UPDATE, &[0])?;
        Ok(pb)
    }
}

fn pio(base: u32, position: [i32; 2], visible: bool, core: bool) -> [(u32, u32); 4] {
    // All supported viewports fit below 0x7fff. Move the entire image off screen when hidden.
    let [x, y] = if visible { position.map(|v| v.clamp(0, 0x7fff) as u32) } else { [0x7fff; 2] };
    [(base + 0x204, u32::from(core) << 16), (base + 0x210, 0), (base + 0x208, x | y << 16), (base + 0x200, 0)]
}

pub(super) struct CursorPlane<'a, T: NvTransport> {
    base: u32,
    images: [DmaBuf<'a, T>; 2],
    notifier: DmaBuf<'a, T>,
    firmware_bound: u32,
    front: usize,
    pending: bool,
    enabled: bool,
}

impl<'a, T: NvTransport> Gb202Runtime<'a, T> {
    pub(super) fn open_cursor(&mut self) -> Result<CursorPlane<'a, T>, NvError> {
        let channel = DispChannel::CursorImmediate(self.disp.head);
        let base = channel.userd_base()?;
        let handle = CURSOR_BASE + self.disp.head;
        let image = || DmaBuf::new(self.tx, (SIDE * SIDE * 4) as usize, 0);
        let images = [image()?, image()?];
        let notifier = DmaBuf::new(self.tx, PAGE, 0)?;
        let binding = DispChannelPushbuffer {
            channel, address_space: AddrSpace::Fbmem, physical_addr: 0, limit: 0,
            cache_snoop: false, target: PBTargetAperture::PhysNvm, pb_size: ChannelPbSize::KiB4,
        };
        self.rm.with_rpc(self.guard.rpc_mut(), |objs| {
            objs.alloc_display_channel(SUBDEVICE, DISP_ROOT, handle, binding)?;
            if !bar0_checked(self.tx, base + FREE).is_ok_and(|word| word & 63 >= 4) {
                objs.free_handle(handle)?;
                return Err(NvError::FirmwareBad("cursor PIO is unavailable"));
            }
            Ok(())
        })?;
        let firmware_bound = self.disp.snapshot.word(nvca7d::HEAD_SET_HEAD_USAGE_BOUNDS) & 7;
        Ok(CursorPlane { base, images, notifier, firmware_bound, front: 0, pending: false, enabled: false })
    }

    fn update_cursor(&mut self, update: CursorUpdate<'_>, pos: [i32; 2], visible: bool) -> Result<bool, NvError> {
        let Some(cursor) = self.disp.channels.as_mut().and_then(|ch| ch.cursor.as_mut()) else {
            return Err(NvError::InvalidArg("cursor channel not open"));
        };
        let shared = self.disp_core.as_mut().ok_or(NvError::InvalidArg("GB202 display core not open"))?;
        let head = self.disp.head;
        if matches!(update, CursorUpdate::Clear) {
            if cursor.enabled {
                let mut pb = DispPushBuf::new();
                let base = head * nvca7d::HEAD_STRIDE;
                let bounds = self.disp.snapshot.word(nvca7d::HEAD_SET_HEAD_USAGE_BOUNDS) & !7 | cursor.firmware_bound;
                pb.method(base + nvca7d::HEAD_SET_HEAD_USAGE_BOUNDS, &[bounds])?;
                pb.method(base + ADDRESS_LO, &[0])?;
                pb.method(base + CONTROL, &[A8R8G8B8])?;
                pb.method(nvca7d::SET_NOTIFIER_CONTROL, &[0])?;
                pb.method(nvca7d::SET_INTERLOCK_FLAGS, &[0, 0])?;
                pb.method(nvca7d::UPDATE, &[0])?;
                shared.put = write_disp_words_ring(&shared.pb, shared.put, &pb.words)?;
                fence(Ordering::SeqCst);
                self.tx.bar0_write32(shared.put_reg, shared.put);
                self.disp.snapshot.set_word(nvca7d::HEAD_SET_HEAD_USAGE_BOUNDS, bounds);
                cursor.enabled = false;
            }
            return Ok(true);
        }
        let writes = pio(cursor.base, pos, visible, matches!(update, CursorUpdate::Image(_)));
        if (bar0_checked(self.tx, cursor.base + FREE)? & 63) < writes.len() as u32 { return Ok(false); }
        if let CursorUpdate::Image(image) = update {
            if cursor.pending && read_notifier_at(&cursor.notifier, 0)?.status != NotifierStatus::Finished {
                return Ok(false);
            }
            let slot = cursor.front ^ 1;
            let dma = &cursor.images[slot];
            dma.write(0, &image.pixels)?;
            dma.sync_range(0, image.pixels.len())?;
            let old = self.disp.snapshot.word(nvca7d::HEAD_SET_HEAD_USAGE_BOUNDS);
            let bounds = old & !7 | cursor.firmware_bound.max(image.size.ilog2() - 4);
            let pb = image.bind(head, bounds, dma.dma(), cursor.notifier.dma())?;
            let mut idle = [0; 16];
            DispNotifier::arm_not_begun(&mut idle);
            cursor.notifier.write(0, &idle)?;
            cursor.notifier.sync_range(0, 16)?;
            shared.put = write_disp_words_ring(&shared.pb, shared.put, &pb.words)?;
            self.disp.snapshot.set_word(nvca7d::HEAD_SET_HEAD_USAGE_BOUNDS, bounds);
            cursor.front = slot;
            cursor.pending = true;
            cursor.enabled = true;
        }
        fence(Ordering::SeqCst);
        for (reg, value) in writes { self.tx.bar0_write32(reg, value); }
        if matches!(update, CursorUpdate::Image(_)) {
            self.tx.bar0_write32(shared.put_reg, shared.put);
        }
        Ok(true)
    }

    pub(super) fn close_cursor(&mut self) -> Result<(), NvError> {
        let Some(cursor) = self.disp.channels.as_ref().and_then(|ch| ch.cursor.as_ref()) else { return Ok(()) };
        let used = cursor.pending;
        self.update_cursor(CursorUpdate::Clear, [0; 2], false)?;
        let channel = DispChannel::CursorImmediate(self.disp.head);
        let handle = CURSOR_BASE + self.disp.head;
        self.rm.with_rpc(self.guard.rpc_mut(), |objs| {
            if used {
                objs.control(DISP_ROOT, IDLE_CHANNEL, &idle_channel_req(channel, 500))?;
                objs.control(DISP_ROOT, IDLE_CHANNEL, &idle_channel_req(DispChannel::Core, 500))?;
                let armed = nvca7d::ARMED_BASE + self.disp.head * nvca7d::HEAD_STRIDE;
                if bar0_checked(self.tx, armed + ADDRESS_LO)? & 1 != 0 {
                    return Err(NvError::FirmwareBad("cursor still armed at shutdown"));
                }
            }
            objs.free_handle(handle)
        })?;
        self.disp.channels.as_mut().unwrap().cursor = None;
        Ok(())
    }
}

impl<T: NvTransport> crate::NvDevice<'_, T> {
    pub fn cursor_available(&self) -> bool {
        matches!(&self.backend, crate::DeviceBackend::Gb202(rt) if rt.disp.channels.as_ref().is_some_and(|ch| ch.cursor.is_some()))
    }

    /// Take a texture snapshot in the session staging ring, ordered after prior GR work.
    pub fn try_capture_cursor(&mut self, id: DomainChannelId, staging: PinnedId, offset: usize, image: &Surface3d) -> Result<Option<u64>, NvError> {
        let len = image_bytes(image)?;
        let (base, size) = self.domain_pinned_range(id, staging)?;
        if offset.checked_add(len).is_none_or(|end| end as u64 > size) {
            return Err(NvError::InvalidArg("cursor capture outside staging"));
        }
        let copy = BlockLinearCopy::image(image, base + offset as u64, image.w * image.format.bytes_per_texel())?;
        let mut pb = PushBuf::new();
        let crate::DeviceBackend::Gb202(rt) = &mut self.backend else {
            if !self.domain_va_walk(id, base).is_some_and(|(_, _, _, writable)| writable) {
                return Err(NvError::InvalidArg("cursor capture requires writable staging"));
            }
            ce::ce_copy_bl_to_pitch(&mut pb, copy);
            return self.try_submit_runs(id, crate::Ring::Push, &[&pb.words]);
        };
        if rt.faulted.is_some() { return Err(NvError::Mmu("GB202 channel faulted")); }
        if !rt.domains[&id.0].vram_maps.get(&image.ptr.0).is_some_and(|&(n, _)| image.byte_len() <= n) {
            return Err(NvError::InvalidArg("cursor capture outside domain memory"));
        }
        push_sem_wait_64(&mut pb, SUBCH_COPY, VA_GR_SEM, rt.gr.seq);
        ce::ce_copy_bl_to_pitch(&mut pb, copy);
        push_membar(&mut pb, SUBCH_COPY, false);
        let Some(seq) = rt.ce.try_submit(rt.tx, pb)? else { return Ok(None) };
        rt.record_domain_ce(id, seq).map(Some)
    }

    /// Read only after the capture fence. The source rectangle no longer depends on the texture.
    pub fn cursor_image(&self, staging: PinnedId, offset: usize, image: &Surface3d, hotspot: [f32; 2]) -> Result<CursorImage, NvError> {
        let buf = match &self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.pinned.get(&staging.0).ok_or(NvError::InvalidArg("no cursor staging"))?.as_ref(),
            crate::DeviceBackend::Mock(_) => self.pinned_buf(staging)?,
        };
        CursorImage::read(&buf.buf, offset, image, hotspot)
    }

    /// False means the previous Core update or PIO FIFO still owns this slot.
    pub fn try_cursor_update(&mut self, update: CursorUpdate<'_>, pos: [i32; 2], visible: bool) -> Result<bool, NvError> {
        let crate::DeviceBackend::Gb202(rt) = &mut self.backend else { return Err(NvError::NoDevice) };
        rt.update_cursor(update, pos, visible)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disp_gb202::{decode_disp_pushbuf, DispPacket};

    #[test]
    fn cursor_copy_is_ordered_and_survives_source_reuse() -> Result<(), NvError> {
        let tx = crate::SimNvTransport::default();
        let mut dev = crate::NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock())?;
        assert!(!dev.cursor_available());
        let ch = dev.create_domain_channel()?;
        let stage = dev.alloc_pinned(PAGE, 0)?;
        dev.map_domain_pinned(ch, stage.id)?;
        let size = Surface3d::blocklinear_bytes(17, 7, SurfaceFormat::Bgra8).next_multiple_of(PAGE as u64);
        let ptr = dev.alloc_surface_vram(size, PAGE as u64)?;
        dev.map_domain_vram(ch, ptr, size, true)?;
        let image = Surface3d::image(ptr, 17, 7, SurfaceFormat::Bgra8)?;
        assert!(dev.try_capture_cursor(ch, stage.id, 512, &image).is_err());
        dev.unmap_domain_pinned(ch, stage.id)?;
        dev.map_domain_pinned_rw(ch, stage.id, true)?;
        let data: Vec<_> = (0..17 * 7 * 4).map(|i| (i * 13 + 19) as u8).collect();
        dev.pinned_write(stage.id, 0, &data)?;
        let upload = dev.try_upload_image_on(ch, stage.id, 0, &image, [0, 0, 68, 7])?.unwrap();
        assert!(dev.try_capture_cursor(ch, stage.id, PAGE - 64, &image).is_err());
        let copy = dev.try_capture_cursor(ch, stage.id, 512, &image)?.unwrap();
        assert!(copy > upload);
        assert_eq!(dev.domain_completed_fence(ch)?, copy);
        dev.dma_h2d(ptr, &vec![0; size as usize])?;
        let snapshot = dev.cursor_image(stage.id, 512, &image, [0.0; 2])?;
        for (row, want) in snapshot.pixels.chunks_exact(32 * 4).zip(data.chunks_exact(68)) {
            assert_eq!(&row[..68], want);
            assert!(row[68..].iter().all(|&b| b == 0));
        }
        dev.destroy_domain_channel(ch)?;
        dev.free_pinned(stage.id)?;
        dev.free_vram(ptr)?;
        dev.shutdown()
    }

    #[test]
    fn cursor_motion_needs_no_core_submission_and_rebinding_waits_for_retirement() -> Result<(), NvError> {
        use makepad_os_core::pci::{PCI_COMMAND, PCI_CMD_MEM_SPACE};
        let tx = crate::SimNvTransport::default();
        tx.pci_cfg_write32(PCI_COMMAND, u32::from(PCI_CMD_MEM_SPACE))?;
        let mut rt = super::super::tests::bare_runtime(&tx, SparsePageTables::new(&tx)?, 0, 1);
        let dma = |n| DmaBuf::new(&tx, n, 0);
        let base = DispChannel::CursorImmediate(0).userd_base()?;
        let cursor = CursorPlane {
            base, images: [dma(PAGE)?, dma(PAGE)?], notifier: dma(PAGE)?,
            firmware_bound: 0, front: 0, pending: false, enabled: false,
        };
        let (put_reg, _) = DispChannel::Core.dma_registers()?;
        rt.disp_core = Some(DisplayCore { pb: dma(DISP_PB_BYTES)?, put: 0, put_reg });
        rt.disp.channels = Some(ActiveDispChannels {
            cursor: Some(cursor), win_pb: dma(DISP_PB_BYTES)?, core_notif: dma(PAGE)?, win_sync: dma(PAGE)?,
            win_put_reg: DispChannel::Window(0).userd_base()?, win_put: 0, submitted: 0,
            in_flight: None, shown: None, fresh: true,
        });
        let image = CursorImage { size: 32, hotspot: [0; 2], pixels: vec![13; PAGE] };
        tx.bar0_write32(base + FREE, 3);
        assert!(!rt.update_cursor(CursorUpdate::Image(&image), [0; 2], true)?);
        assert_eq!(tx.bar0_read32(put_reg), 0);
        tx.bar0_write32(base + FREE, 4);
        assert!(rt.update_cursor(CursorUpdate::Image(&image), [0; 2], true)?);
        let first = tx.bar0_read32(put_reg);
        assert_ne!(first, 0);
        assert!(!rt.update_cursor(CursorUpdate::Image(&image), [0; 2], true)?);
        assert!(rt.update_cursor(CursorUpdate::Move, [21, 12], true)?);
        assert_eq!(tx.bar0_read32(put_reg), first);
        assert_eq!(tx.bar0_read32(base + 0x208), 12 << 16 | 21);
        let cursor = rt.disp.channels.as_ref().unwrap().cursor.as_ref().unwrap();
        assert_eq!(cursor.front, 1);
        cursor.notifier.write_u32(0, 2 << 30)?;
        assert!(rt.update_cursor(CursorUpdate::Image(&image), [0; 2], true)?);
        assert_eq!(rt.disp.channels.as_ref().unwrap().cursor.as_ref().unwrap().front, 0);
        assert!(rt.update_cursor(CursorUpdate::Clear, [0; 2], false)?);
        assert!(!rt.disp.channels.as_ref().unwrap().cursor.as_ref().unwrap().enabled);
        Ok(())
    }

    #[test]
    fn cursor_snapshot_padding_core_binding_and_pio_motion() -> Result<(), NvError> {
        let tx = crate::SimNvTransport::default();
        let src = DmaBuf::new(&tx, PAGE, 0)?;
        src.write(64, &[1, 2, 3, 4, 5, 6, 7, 8])?;
        let texture = Surface3d::image(GpuPtr(4096), 2, 1, SurfaceFormat::Rgba8)?;
        let image = CursorImage::read(&src, 64, &texture, [1.0, 0.0])?;
        src.fill(64, 8, 0)?;
        assert_eq!(&image.pixels[..8], &[3, 2, 1, 4, 7, 6, 5, 8]);
        assert_eq!(image.pixels.len(), 32 * 32 * 4);
        assert!(image.pixels[8..].iter().all(|&b| b == 0));
        let pb = image.bind(2, 0x101, 0x1_12345000, 0x23456000)?;
        let methods = decode_disp_pushbuf(&pb.words)?;
        assert!(methods.contains(&DispPacket::Method { off: 0x3098, data: &[0, 0x800010cf, 0x72ff] }));
        assert!(methods.contains(&DispPacket::Method { off: 0x3170, data: &[1] }));
        assert!(methods.contains(&DispPacket::Method { off: 0x3178, data: &[0x1234500d] }));
        assert!(methods.contains(&DispPacket::Method { off: 0x218, data: &[4, 0] }));
        let base = DispChannel::CursorImmediate(2).userd_base()?;
        assert_eq!(pio(base, [18, 30], true, true), [
            (0x6da204, 1 << 16), (0x6da210, 0), (0x6da208, 30 << 16 | 18), (0x6da200, 0),
        ]);
        assert_eq!(pio(base, [3, 5], true, false)[0], (0x6da204, 0));
        assert_eq!(pio(base, [3, 5], false, false)[2], (0x6da208, 0x7fff7fff));
        Ok(())
    }
}
