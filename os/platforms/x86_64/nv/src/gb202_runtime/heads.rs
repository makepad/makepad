// SPDX-License-Identifier: MIT OR Apache-2.0
//! Snapshot firmware routes before the first Core allocation changes the mirrors.
//! The display API numbers active outputs in order, starting with the GOP output
//! at zero. Each retains its physical head, SOR and window for method addressing.
#![forbid(unsafe_code)]

use super::*;
use makepad_os_core::display_layout::{ConnectorKind, DisplayHead, DisplayLayout, DisplayRect};

pub(super) struct Heads<'a, T: NvTransport> {
    pub primary: Box<DispRuntime<'a, T>>,
    pub others: Vec<Box<DispRuntime<'a, T>>>,
    pub layout: DisplayLayout,
}

impl<'a, T: NvTransport> Heads<'a, T> {
    pub(super) fn discover(
        count: u32, present: u32,
        mut active: impl FnMut(u32) -> Result<Option<(u32, u32)>, NvError>,
        mut read: impl FnMut(u32) -> Result<u32, NvError>,
    ) -> Result<Self, NvError> {
        let mut windows = [None; 8];
        let mut unowned = 0u32;
        for window in 0..8 {
            if present & (1 << window) == 0 { continue; }
            let base = nvca7d::ARMED_BASE + window * nvca7d::WINDOW_STRIDE;
            let owner = read(base + nvca7d::WINDOW_SET_CONTROL)? & 15;
            if owner == 15 {
                unowned |= 1 << window;
                continue;
            }
            let Some(slot) = windows.get_mut(owner as usize) else { continue };
            let armed = DispChannel::Window(window).userd_base()? + 0x800;
            let iso_lo = read(armed + nvca7e::SET_SURFACE_ADDRESS_LO_ISO_0)?;
            // An unused window can also have the firmware head as owner.
            if slot.is_some_and(|w: PreCoreWindow| w.iso_lo & 1 != 0 || iso_lo & 1 == 0) { continue; }
            *slot = Some(PreCoreWindow {
                window,
                fmt_bounds: read(base + nvca7d::WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS)?,
                use_bounds: read(base + nvca7d::WINDOW_SET_WINDOW_USAGE_BOUNDS)?,
                phys_mask: read(base + nvca7d::WINDOW_SET_PHYSICAL)?,
                iso_hi: read(armed + nvca7e::SET_SURFACE_ADDRESS_HI_ISO_0)?,
                iso_lo,
                planar0: read(armed + nvca7e::SET_PLANAR_STORAGE_0)?,
            });
        }
        let mut heads = Vec::new();
        let mut layout = DisplayLayout::empty();
        for head in 0..count.min(8) {
            let Some((display_id, sor)) = active(head)? else { continue };
            let mut snapshot = HeadMirrorSnapshot::read(head, sor, &mut read)?;
            if snapshot.word(nvca7d::HEAD_SET_DISPLAY_ID) == 0 {
                snapshot.set_word(nvca7d::HEAD_SET_DISPLAY_ID, display_id);
            }
            let (vp_w, vp_h, pitch) = viewport_from_mirror(&snapshot)?;
            let restore = match windows[head as usize] {
                Some(w) if w.iso_lo & 1 != 0 => WindowRestore::Surface,
                Some(_) => WindowRestore::Unbound,
                None => WindowRestore::Unowned,
            };
            let window = match windows[head as usize] {
                Some(w) => w,
                None if unowned != 0 => {
                    let window = unowned.trailing_zeros();
                    unowned &= !(1 << window);
                    PreCoreWindow {
                        window, fmt_bounds: nvca7d::RGB_PACKED4BPP, use_bounds: vp_w | nvca7d::INPUT_SCALER_TAPS_2,
                        phys_mask: 0, iso_hi: 0, iso_lo: 0, planar0: 0,
                    }
                }
                None => return Err(NvError::FirmwareBad("GB202 active head has no available window")),
            };
            let (gop_addr, gop_pitch) = window.restore_target(pitch);
            let mut mode = snapshot.timing().display_mode();
            (mode.hactive, mode.vactive) = (vp_w, vp_h);
            let connector = match (snapshot.sor_control >> 8) & 15 {
                1 | 2 | 5 | 12 => ConnectorKind::Hdmi,
                8 | 9 => ConnectorKind::DisplayPort,
                _ => ConnectorKind::Other,
            };
            if let Some(slot) = layout.heads.get_mut(heads.len()) {
                *slot = Some(DisplayHead {
                    head_id: heads.len() as u8, display_id, connector, connected: true, active: true,
                    mode, rect: DisplayRect::default(), scale_pct: 100, vrr: None, brightness_pct: None,
                    name: [0; 13], name_len: 0,
                });
            }
            heads.push(Box::new(DispRuntime {
                head, display_id, sor, window: window.window, vp_w, vp_h, restore, gop_addr, gop_pitch, gop_w: vp_w, gop_h: vp_h,
                scan_format: SurfaceFormat::Bgra8, snapshot, pre_core_fmt: window.fmt_bounds,
                pre_core_use: window.use_bounds, pre_core_phys: window.phys_mask,
                state: ScanoutState::Firmware, completed: 0, channels: None,
                inventory: None, policy: disp_gb202::DisplayPolicy::default(),
            }));
        }
        if heads.is_empty() {
            return Err(NvError::FirmwareBad("GB202 reports no active UEFI GOP head"));
        }
        layout.set_arrange(layout.arrange);
        Ok(Self { primary: heads.remove(0), others: heads, layout })
    }
}

impl<T: NvTransport> Gb202Runtime<'_, T> {
    pub(crate) fn display_layout(&self) -> &DisplayLayout {
        &self.layout
    }

    pub(crate) fn head_progress(&self, head: u8) -> Result<(ScanoutState, u64), NvError> {
        let disp = if head == 0 { &self.disp } else {
            self.other_heads.get(usize::from(head - 1)).ok_or(NvError::InvalidArg("no such display head"))?
        };
        Ok((disp.state, disp.completed))
    }

    /// The caller exclusively owns the device. Select a head for one operation,
    /// restoring the primary even on submission failure. Only pointers move.
    pub(crate) fn with_head<R>(&mut self, head: u8, f: impl FnOnce(&mut Self) -> Result<R, NvError>) -> Result<R, NvError> {
        if head == 0 { return f(self); }
        let index = usize::from(head - 1);
        let other = self.other_heads.get_mut(index).ok_or(NvError::InvalidArg("no such display head"))?;
        std::mem::swap(&mut self.disp, other);
        let result = f(self);
        std::mem::swap(&mut self.disp, &mut self.other_heads[index]);
        result
    }

    pub(crate) fn release_all_scanouts(&mut self) -> Result<bool, NvError> {
        let mut restored = Ok(true);
        for head in (0..=self.other_heads.len() as u8).rev() {
            let result = self.with_head(head, Self::release_scanout);
            restored = restored.and_then(|all| result.map(|one| all && one));
        }
        restored
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SimNvTransport;

    #[test]
    fn firmware_routes_retain_each_head_and_distinct_window() -> Result<(), NvError> {
        let tx = SimNvTransport::default();
        let routes = Heads::<SimNvTransport>::discover(4, 0b11011, |head| Ok(match head {
            1 => Some((0x40, 2)),
            2 => Some((0x80, 3)),
            3 => Some((0x100, 1)),
            _ => None,
        }), |reg| Ok(match reg {
            0x689000 => 1,
            0x689080 => 15,
            0x689180 => 2,
            0x689200 => 1,
            0x694e70 => 0x8105,
            0x693e70 => 0x4105,
            0x68a84c => 1920 | (1080 << 16),
            0x68b04c => 3840 | (2160 << 16),
            0x68b84c => 1280 | (720 << 16),
            0x688340 => 1 << 8,
            0x688360 => 9 << 8,
            _ => 0,
        }))?;
        assert_eq!((routes.primary.head, routes.primary.window, routes.primary.gop_addr), (1, 4, 0x810000));
        assert_eq!(routes.others.len(), 2);
        assert_eq!((routes.others[0].head, routes.others[0].window, routes.others[0].gop_addr), (2, 3, 0x410000));
        assert_eq!((routes.others[1].head, routes.others[1].window), (3, 1));
        assert!(routes.primary.restore == WindowRestore::Surface);
        assert!(routes.others[1].restore == WindowRestore::Unowned);
        assert_eq!(routes.layout.head(0).unwrap().connector, ConnectorKind::Hdmi);
        assert_eq!(routes.layout.head(1).unwrap().connector, ConnectorKind::DisplayPort);
        assert_eq!(routes.layout.head(2).unwrap().rect.x, 5760);
        assert_eq!(routes.layout.virtual_bounds().w, 7040);
        let mut rt = super::super::tests::bare_runtime(&tx, SparsePageTables::new(&tx)?, 0, 1);
        rt.disp = routes.primary;
        rt.other_heads = routes.others;
        rt.layout = routes.layout;
        rt.with_head(1, |rt| {
            assert_eq!(rt.disp.window, 3);
            rt.disp.completed = 7;
            Ok(())
        })?;
        let failed = rt.with_head(2, |rt| rt.ensure_scanout(FirmwareMode { w: 1, h: 1, format: SurfaceFormat::Bgra8 }));
        assert!(failed.is_err());
        assert_eq!(rt.disp.head, 1);
        assert_eq!(rt.head_progress(0)?.1, 0);
        assert_eq!(rt.head_progress(1)?.1, 7);
        assert_eq!(rt.head_progress(2)?.1, 0);
        assert!(rt.head_progress(3).is_err());
        Ok(())
    }
}
