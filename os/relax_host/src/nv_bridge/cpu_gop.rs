//! CPU execution of the HAL's SASS command stream. The interpreter owns its
//! memory, registers and interrupts. Only the firmware framebuffer is mapped.
use super::*;
use makepad_os_nv::{mock_hw::MockConfig, SimNvTransport};

static VISIBLE: AtomicBool = AtomicBool::new(false);

pub(crate) fn cpu_gop_visible() -> bool {
    VISIBLE.load(Ordering::Acquire)
}

pub(crate) fn cpu_gop_active() -> bool {
    primary_nv().tx.get().is_some_and(|tx| tx.cpu.is_some())
}

pub(crate) fn boot_cpu_gop(pal: &'static KernelPalTable) -> Result<(), String> {
    let (width, height) = (pal.fb.width, pal.fb.height);
    if !fb_rect_ok(pal, 0, 0, width, height)
        || pal.fb.size > isize::MAX as u64 || pal.fb_va.checked_add(pal.fb.size).is_none()
    {
        return Err("software rendering requires a mapped 32-bit boot framebuffer".into());
    }
    let cfg = s3f_cfg();
    // The device heap covers half of its address space. The other half holds
    // the command processors' state and the page tables.
    let vram_size = cfg.vram_heap_bytes * 2;
    let cpu = Box::new(SimNvTransport::new(MockConfig { vram_size, ..MockConfig::default() }));
    let tx = PalNvTransport {
        #[cfg(feature = "gpu-pci")]
        host: None,
        pal,
        desc: cpu.pci_desc(),
        cpu: Some(cpu),
        // No PCI enumeration, BAR mappings or kernel DMA in software mode.
        index: u32::MAX,
        bar0: (0, 0),
        bar1: (0, 0),
        #[cfg(feature = "selftest")]
        doorbell_offset: AtomicU32::new(u32::MAX),
        #[cfg(feature = "selftest")]
        doorbells: AtomicU64::new(0),
        dma_pages: AtomicU64::new(0),
    };
    primary_nv().tx.set(tx).map_err(|_| "a GPU transport already owns this image")?;
    let tx = primary_nv().tx.get().ok_or("software transport unavailable")?;
    let dev = NvDevice::probe_and_boot_with(tx, None, cfg).map_err(e)?;
    *bridge() = Some(GpuBridgeState::new(pal, dev));
    println!("[cpu-gop] software SASS interpreter, {width}x{height} firmware framebuffer");
    Ok(())
}

/// The HAL allocates window swaps in GOP byte order. Scale to fit, preserving
/// the aspect ratio and respecting both pitch values. No transfer or scratch
/// buffer is needed as the rendered image already lives in ordinary RAM.
pub(super) fn present(pal: &'static KernelPalTable, vram: &[u8], base: u64, surface: Surface3d) -> Result<(), NvError> {
    let (sw, sh) = (surface.w as usize, surface.h as usize);
    let (fw, fh) = (pal.fb.width as usize, pal.fb.height as usize);
    let pitch = surface.pitch as usize;
    if sw == 0 || sh == 0 || pitch < sw * 4 || surface.format.bytes_per_texel() != 4 {
        return Err(NvError::InvalidArg("invalid software window"));
    }
    let src = vram.get(base as usize..).and_then(|b| b.get(..pitch * sh))
        .ok_or(NvError::InvalidArg("window outside software memory"))?;
    let (w, h) = if sw * fh >= sh * fw {
        (fw, (sh * fw / sw).max(1))
    } else {
        ((sw * fh / sh).max(1), fh)
    };
    let (left, top) = ((fw - w) / 2, (fh - h) / 2);
    let mut first = false;
    FirmwarePresenter(pal).present(|offset, dst| {
        // The splash checks this flag under the same GOP writer lock.
        if offset == 0 { first = !VISIBLE.swap(true, Ordering::AcqRel); }
        let y = offset / (fw * 4);
        if y < top || y >= top + h {
            dst.fill(0);
            return Ok(());
        }
        let start = ((y - top) * sh / h) * pitch;
        let row = &src[start..start + sw * 4];
        let (before, rest) = dst.split_at_mut(left * 4);
        let (target, after) = rest.split_at_mut(w * 4);
        before.fill(0);
        after.fill(0);
        if w == sw {
            target.copy_from_slice(row);
        } else {
            for (x, pixel) in target.chunks_exact_mut(4).enumerate() {
                let at = (x * sw / w) * 4;
                pixel.copy_from_slice(&row[at..at + 4]);
            }
        }
        Ok(())
    })?;
    crate::gop_desklink::publish(src, pitch, sw, sh, [left, top, w, h]);
    if first {
        println!("[cpu-gop] first window copied {sw}x{sh} -> {w}x{h}");
    }
    Ok(())
}
