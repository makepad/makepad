//! The display mock's heads and sinks (Slice 2B-NV): up to `MAX_HEADS` heads, each with the
//! raster and window the firmware set up and a monitor on its connector, and the
//! `NV04_DISPLAY_COMMON` controls that see them (`disp_aux` has the [W] layouts).
//!
//! Head 0 is the display's own window channel (`mock_disp`). Every other head carries a
//! display of its own (`MockHead::sub`) that runs its window channel, latches and scans the
//! same way, alone: an `UPDATE` refused there stops that head's channel only. A head latches at
//! a vblank only while a monitor is on it, and a head never gets a core channel.
//!
//! The monitor is an EDID ROM behind E-DDC (`0x50`, segment pointer `0x30`) and a DDC/CI 1.1
//! responder at `0x37` with brightness (VCP 0x10) and contrast (0x12) out of 100, reached by
//! I2C over the DP AUX channel: requests of at most 16 bytes, MOT holding a transaction open.
//! It decides nothing from what a driver should do: a stop resets the segment pointer, a read
//! past the EDID is NACKed, a DDC/CI message with a bad length or checksum is ignored, a
//! scripted DEFER answers before the request is looked at.
#![forbid(unsafe_code)]

use crate::disp::*;
use crate::disp_aux::*;
use crate::disp_multi::MAX_HEADS;
use crate::gsp_rpc::le32;
use crate::mock_disp::{MockDisp, MockDispConfig, MockDispStats};
use crate::mock_hw::MockMem;
use crate::regs::*;
use makepad_os_core::ddc_ci::{DDCCI_ADDR, DDCCI_DISPLAY_SRC, DDCCI_HOST_SRC, DDC_EDID_ADDR, DDC_SEGMENT_ADDR, VCP_BRIGHTNESS, VCP_CONTRAST};

/// One head and the monitor on its connector.
pub struct MockHead {
    pub config: MockDispConfig,
    pub display_id: u32,
    pub connected: bool,
    /// Set when the monitor comes or goes; `GET_HOTPLUG_UNPLUG_STATE` reads and clears them.
    pub plugged_latch: bool,
    pub unplugged_latch: bool,
    pub edid: Vec<u8>,
    /// DDC/CI VCP values (the maximum is 100).
    pub vcp_brightness: u16,
    pub vcp_contrast: u16,
    /// The next N AUX requests are answered DEFER.
    pub aux_defers: u32,
    /// RM holds no EDID for this display: `GET_EDID_V2` is refused.
    pub refuse_edid_v2: bool,
    /// Every AUX request the sink took: `(cmd, addr, size)`.
    pub aux_log: Vec<(u32, u32, u32)>,
    ddc_reply: [u8; 11],
    ddc_write: Vec<u8>,
    ddc_read_at: usize,
    edid_at: usize,
    segment: u8,
    /// The transaction MOT holds open: `(addr, read)`.
    open: Option<(u32, bool)>,
    /// Heads 1..: their own window channel, latches and scans (head 0's are the display's).
    pub(crate) sub: Option<Box<MockDisp>>,
}

impl MockHead {
    pub(crate) fn new(config: MockDispConfig, display_id: u32, edid: Vec<u8>, sub: Option<Box<MockDisp>>) -> MockHead {
        MockHead {
            config, display_id, connected: true, plugged_latch: false, unplugged_latch: false, edid, vcp_brightness: 100, vcp_contrast: 50,
            aux_defers: 0, refuse_edid_v2: false, aux_log: Vec::new(), ddc_reply: [0; 11], ddc_write: Vec::new(), ddc_read_at: 0, edid_at: 0, segment: 0, open: None, sub,
        }
    }

    fn vcp(&self, code: u8) -> Option<(u16, u16)> {
        match code {
            VCP_BRIGHTNESS => Some((self.vcp_brightness, 100)),
            VCP_CONTRAST => Some((self.vcp_contrast, 100)),
            _ => None,
        }
    }

    /// A whole DDC/CI message written to `0x37` (the transaction ended).
    fn ddcci(&mut self, m: &[u8]) {
        let n = m.len();
        if n < 4 || m[0] != DDCCI_HOST_SRC || usize::from(m[1] & 0x7F) + 3 != n || DDCCI_DISPLAY_SRC ^ xor(&m[..n - 1]) != m[n - 1] {
            return;
        }
        match (m[2], n) {
            (0x01, 5) => {
                let (result, cur, max) = self.vcp(m[3]).map_or((1, 0, 0), |(c, x)| (0, c, x));
                let ([mh, ml], [ch, cl]) = (max.to_be_bytes(), cur.to_be_bytes());
                let mut r = [DDCCI_DISPLAY_SRC, 0x88, 0x02, result, m[3], 0, mh, ml, ch, cl, 0];
                r[10] = 0x50 ^ xor(&r[..10]);
                self.ddc_reply = r;
            }
            (0x03, 7) if m[3] == VCP_BRIGHTNESS => self.vcp_brightness = u16::from_be_bytes([m[4], m[5]]).min(100),
            (0x03, 7) if m[3] == VCP_CONTRAST => self.vcp_contrast = u16::from_be_bytes([m[4], m[5]]).min(100),
            _ => {}
        }
    }

    /// One I2C-over-AUX request on the sink's bus; its AUX reply code.
    fn i2c(&mut self, cmd: u32, addr: u8, data: &mut [u8]) -> u32 {
        let (read, mot) = (cmd & AUX_I2C_READ != 0, cmd & AUX_I2C_MOT != 0);
        let start = self.open != Some((u32::from(addr), read));
        let ok = match (addr, read) {
            (DDC_SEGMENT_ADDR, false) => {
                self.segment = data.first().copied().unwrap_or(self.segment);
                true
            }
            (DDC_EDID_ADDR, false) => {
                let offset = data.first().filter(|_| start).map(|&o| usize::from(self.segment) * 256 + usize::from(o));
                self.edid_at = offset.unwrap_or(self.edid_at);
                true
            }
            (DDC_EDID_ADDR, true) => match self.edid.get(self.edid_at..self.edid_at + data.len()) {
                Some(src) => {
                    data.copy_from_slice(src);
                    self.edid_at += data.len();
                    true
                }
                None => false,
            },
            (DDCCI_ADDR, false) => {
                if start {
                    self.ddc_write.clear();
                }
                self.ddc_write.extend_from_slice(data);
                if !mot {
                    let m = std::mem::take(&mut self.ddc_write);
                    self.ddcci(&m);
                }
                true
            }
            (DDCCI_ADDR, true) => {
                let at = if start { 0 } else { self.ddc_read_at };
                data.iter_mut().enumerate().for_each(|(i, b)| *b = self.ddc_reply.get(at + i).copied().unwrap_or(0));
                self.ddc_read_at = at + data.len();
                true
            }
            _ => false,
        };
        // A stop ends the transaction and the segment pointer with it.
        self.open = mot.then_some((u32::from(addr), read));
        if !mot {
            self.segment = 0;
        }
        if ok { AUX_REPLY_ACK } else { AUX_REPLY_I2C_NACK }
    }

    /// `DP_AUXCH_CTRL` on this head's display.
    fn aux(&mut self, p: &[u8]) -> (u32, Option<Vec<u8>>) {
        let (cmd, addr, size) = (le32(p, 8), le32(p, 12), le32(p, 32) as usize);
        if size > AUX_MAX_BYTES || cmd & !(AUX_I2C_MOT | AUX_I2C_READ) != 0 || addr > 0x7F {
            return (NV_ERR_INVALID_ARGUMENT, None);
        }
        let mut r = p.to_vec();
        let reply = if self.aux_defers > 0 {
            self.aux_defers -= 1;
            AUX_REPLY_DEFER
        } else if !self.connected {
            AUX_REPLY_NACK
        } else {
            self.aux_log.push((cmd, addr, size as u32));
            self.i2c(cmd, addr as u8, &mut r[16..16 + size])
        };
        r[36..40].copy_from_slice(&reply.to_le_bytes());
        (NV_OK, Some(r))
    }
}

/// The head of display `id` (0 is no display).
fn sink(heads: &mut [MockHead], id: u32) -> Option<&mut MockHead> {
    heads.iter_mut().find(|h| h.display_id == id && id != 0)
}

fn xor(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0, |x, b| x ^ b)
}

/// A one-block EDID 1.4 for a head's raster: "MKP", a DisplayPort input of 10 bpc, 600 x 340
/// mm, the raster as the preferred timing (fixed blanking) and the monitor's `name`.
pub fn mock_edid(c: &MockDispConfig, name: &[u8]) -> Vec<u8> {
    let (hb, vb) = (32u32, 8u32);
    let pclk = ((u64::from(c.w + hb) * u64::from(c.h + vb) * u64::from(c.refresh_hz) + 5_000) / 10_000).max(1) as u16;
    let mut b = vec![0u8; 128];
    b[..8].copy_from_slice(&[0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0]);
    b[8..10].copy_from_slice(&((13u16 << 10) | (11 << 5) | 16).to_be_bytes());
    b[10..12].copy_from_slice(&0x2B85u16.to_le_bytes());
    (b[18], b[19], b[20], b[21], b[22], b[24]) = (1, 4, 0x80 | 3 << 4 | 5, 60, 34, 0x03);
    let d = &mut b[0x36..0x48];
    d[..2].copy_from_slice(&pclk.to_le_bytes());
    (d[2], d[3], d[4]) = (c.w as u8, hb as u8, ((c.w >> 8) << 4 | hb >> 8) as u8);
    (d[5], d[6], d[7]) = (c.h as u8, vb as u8, ((c.h >> 8) << 4 | vb >> 8) as u8);
    (d[8], d[9], d[10], d[11]) = (8, 8, 0x22, 0); // front porch and sync: 8 and 8 texels, 2 and 2 lines
    (d[12], d[13], d[14], d[17]) = (0x58, 0x54, 0x21, 0x1E); // 600 x 340 mm, digital separate sync
    let name_d = &mut b[0x48..0x5A];
    name_d[3] = 0xFC;
    name_d[5..].fill(b' ');
    let n = name.len().min(13);
    name_d[5..5 + n].copy_from_slice(&name[..n]);
    if n < 13 {
        name_d[5 + n] = b'\n';
    }
    b[0x5A + 3] = 0x10;
    b[0x6C + 3] = 0x10;
    b[127] = 0u8.wrapping_sub(b[..127].iter().fold(0u8, |s, &x| s.wrapping_add(x)));
    b
}

impl MockDisp {
    /// A head with its own firmware raster (`config`, shown through window `config.fw_window`)
    /// and a monitor with `edid` on display `display_id`. Its index.
    pub fn add_head(&mut self, config: MockDispConfig, display_id: u32, edid: &[u8]) -> usize {
        assert!(self.heads.len() < MAX_HEADS && self.heads.iter().all(|h| h.config.fw_window != config.fw_window && h.display_id != display_id), "mock display: a new window and display id");
        let mut head = MockHead::new(config, display_id, edid.to_vec(), Some(Box::new(MockDisp::new(config))));
        head.plugged_latch = true;
        self.heads.push(head);
        self.heads.len() - 1
    }

    /// The monitor on `head` comes or goes (`edid`: a different monitor).
    pub fn set_head_connected(&mut self, head: usize, connected: bool, edid: Option<&[u8]>) {
        let h = &mut self.heads[head];
        if h.connected != connected {
            *if connected { &mut h.plugged_latch } else { &mut h.unplugged_latch } = true;
        }
        h.connected = connected;
        if let Some(e) = edid {
            h.edid = e.to_vec();
        }
    }

    /// The picture `head` scans now (`scanout` for head 0).
    pub fn scanout_head(&self, head: usize, mem: &dyn MockMem) -> Option<Vec<u8>> {
        if head == 0 { self.scanout(mem) } else { self.heads.get(head)?.sub.as_ref()?.scanout(mem) }
    }

    pub fn head_stats(&self, head: usize) -> Option<MockDispStats> {
        if head == 0 { Some(self.stats) } else { Some(self.heads.get(head)?.sub.as_ref()?.stats) }
    }

    pub fn head_vcp_brightness(&self, head: usize) -> Option<u16> {
        self.heads.get(head).map(|h| h.vcp_brightness)
    }

    /// An `NV04_DISPLAY_COMMON` control on an object of class `class`.
    pub fn rm_control(&mut self, class: Option<u32>, cmd: u32, params: &[u8]) -> (u32, Option<Vec<u8>>) {
        if class != Some(NV04_DISPLAY_COMMON) {
            return (NV_ERR_INVALID_OBJECT_HANDLE, None);
        }
        let mask = |heads: &[MockHead], f: &dyn Fn(&MockHead) -> bool| heads.iter().filter(|h| f(h)).fold(0, |m, h| m | h.display_id);
        let reply = |mut r: Vec<u8>, at: usize, w: u32| {
            r[at..at + 4].copy_from_slice(&w.to_le_bytes());
            (NV_OK, Some(r))
        };
        let id = if params.len() >= 8 { le32(params, 4) } else { 0 };
        match (cmd, params.len()) {
            (MOCK_DISP_CTRL_FW_SCANOUT, _) => self.rm_fw_scanout(class, params),
            (NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE, CONNECT_STATE_LEN) => reply(params.to_vec(), 8, le32(params, 8) & mask(&self.heads, &|h| h.connected)),
            (NV0073_CTRL_CMD_SYSTEM_GET_HOTPLUG_UNPLUG_STATE, HOTPLUG_STATE_LEN) => {
                let (plugged, unplugged) = (mask(&self.heads, &|h| h.plugged_latch), mask(&self.heads, &|h| h.unplugged_latch));
                self.heads.iter_mut().for_each(|h| (h.plugged_latch, h.unplugged_latch) = (false, false));
                let (_, r) = reply(params.to_vec(), 4, plugged);
                reply(r.unwrap_or_default(), 8, unplugged)
            }
            (NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2, EDID_V2_LEN) => match sink(&mut self.heads, id).filter(|h| h.connected) {
                Some(h) if h.refuse_edid_v2 => (NV_ERR_NOT_SUPPORTED, None),
                Some(h) if h.edid.len() <= le32(params, 8) as usize => {
                    let mut r = params.to_vec();
                    r[16..16 + h.edid.len()].copy_from_slice(&h.edid);
                    reply(r, 8, h.edid.len() as u32)
                }
                _ => (NV_ERR_INVALID_ARGUMENT, None),
            },
            (NV0073_CTRL_CMD_DP_AUXCH_CTRL, AUX_PARAMS_LEN) => sink(&mut self.heads, id).map_or((NV_ERR_INVALID_ARGUMENT, None), |h| h.aux(params)),
            (NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE | NV0073_CTRL_CMD_SYSTEM_GET_HOTPLUG_UNPLUG_STATE | NV0073_CTRL_CMD_SPECIFIC_GET_EDID_V2 | NV0073_CTRL_CMD_DP_AUXCH_CTRL, _) => (NV_ERR_INVALID_ARGUMENT, None),
            _ => (NV_ERR_NOT_SUPPORTED, None),
        }
    }

    // --- The other heads' plumbing (`mock_disp` calls these) ---

    pub(crate) fn subs_mut(&mut self) -> impl Iterator<Item = &mut MockDisp> {
        self.heads.iter_mut().filter_map(|h| h.sub.as_deref_mut())
    }

    /// A window channel or a wake event that belongs to another head goes to that head: the
    /// window to the connected head that shows its surface through it and has no channel yet,
    /// the event to the head whose window raises it. None: head 0's (or no head's).
    pub(crate) fn rm_alloc_extra(&mut self, mem: &dyn MockMem, h: u32, parent_class: u32, class: u32, params: &[u8]) -> Option<Result<Option<Vec<u8>>, u32>> {
        let layout = ABI_PROFILE_MOCK.disp_window_layout;
        let sub = if DISP_CLASS_SETS.iter().any(|s| s.window == class) && params.len() == layout.bytes {
            let window = le32(params, layout.window);
            if window == u32::from(self.config.fw_window) {
                return None;
            }
            self.heads.iter_mut().filter(|h| h.connected).filter_map(|h| h.sub.as_deref_mut()).find(|s| u32::from(s.config.fw_window) == window && s.win.is_none())
        } else if class == NV01_EVENT && params.len() >= EVENT_ALLOC_LEN {
            let window = le32(params, 4);
            self.subs_mut().find(|s| s.win.as_ref().is_some_and(|w| w.handle == window))
        } else {
            None
        };
        sub.map(|s| s.rm_alloc(mem, h, parent_class, class, params))
    }

    /// The head whose window channel's user area holds `off`.
    pub(crate) fn sub_for_user(&mut self, off: u32) -> Option<&mut MockDisp> {
        self.subs_mut().find(|s| s.user_reg(off).is_some())
    }

    /// The wake events the other heads raised, posted with the display's own.
    pub(crate) fn gather_sub_events(&mut self) {
        let events: Vec<Vec<u8>> = self.subs_mut().flat_map(|s| std::mem::take(&mut s.events)).collect();
        self.events.extend(events);
    }

    /// The other heads' vblank: each with a monitor latches its pending image and scans.
    pub(crate) fn vblank_extra_heads(&mut self, mem: &dyn MockMem) {
        self.heads.iter_mut().filter(|h| h.connected).filter_map(|h| h.sub.as_deref_mut()).for_each(|s| s.vblank(mem));
        self.gather_sub_events();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disp_multi::head_display_id;
    use crate::mock_disp::rig::{self, Rig};
    use crate::transport::NvTransport;
    use crate::{NvError, ScanoutState};
    use makepad_os_core::ddc_ci::{read_edid_over_ddc, DdcBus, DdcError};
    use makepad_os_core::edid::MAX_EDID_BLOCKS;

    /// Test 5 of the plan: two heads flip on their own, the sinks are found over HPD and
    /// EDID, brightness goes through DDC/CI over I2C-over-AUX, and head 1's monitor goes and
    /// comes back, with every RM object and DMA buffer accounted for and no core channel.
    #[test]
    fn nv_multi_head_flip_hpd_and_dp_aux_ddcci_brightness() {
        let rig = Rig::new(0);
        // Head 1: its own firmware raster in system memory, shown through window 2.
        let fb1 = rig.tx.dma_alloc((4 * rig::W * rig::H) as usize, 0).unwrap();
        let cfg1 = MockDispConfig { fb_phys: fb1.dma, fb_in_vram: false, w: rig::W, h: rig::H, pitch: 4 * rig::W, format: WINDOW_FORMAT_X8R8G8B8, refresh_hz: rig::REFRESH_HZ, fw_window: 2 };
        let (id0, id1) = (head_display_id(0), head_display_id(1));
        let edid1 = mock_edid(&cfg1, b"MKP HEAD 1");
        assert_eq!(rig.display(|d| d.add_head(cfg1, id1, &edid1)), 1);
        let mut dev = rig.boot();
        let counts = || (rig.tx.with_hw(|hw, _| hw.rm_object_count()), rig.tx.live_dma_allocs());
        let rpcs = || rig.tx.with_hw(|hw, _| hw.stats.rpcs);
        let (objects, dma) = counts();

        // Head 0 is Slice 6D's takeover exactly; head 1 adds its control, window and event.
        let before = rpcs();
        dev.ensure_head_scanout(0, rig.mode(), true).unwrap();
        assert_eq!((rpcs() - before, counts()), (5, (objects + 4, dma + 2)), "head 0: five RPCs, four objects");
        dev.ensure_head_scanout(1, rig.mode(), true).unwrap();
        assert_eq!((rpcs() - before, counts()), (8, (objects + 6, dma + 4)), "head 1 shares the roots");
        assert_eq!(rig.display_classes(), vec![NV01_EVENT, NV01_EVENT, NV04_DISPLAY_COMMON, NVCC70_DISPLAY, NVCC7E_WINDOW_CHANNEL_DMA, NVCC7E_WINDOW_CHANNEL_DMA]);

        // Independent flips: each head has its own fence and its own one-pending limit.
        let (a, b, c) = (rig.surface(&mut dev), rig.surface(&mut dev), rig.surface(&mut dev));
        let screens = |rig: &Rig| rig.tx.with_hw(|hw, mem| { let d = hw.display().unwrap(); (d.scanout_head(0, mem).unwrap(), d.scanout_head(1, mem).unwrap()) });
        assert_eq!((dev.try_flip_head(0, &a).unwrap(), dev.try_flip_head(1, &b).unwrap()), (Some(1), Some(1)));
        assert_eq!(dev.try_flip_head(1, &c).unwrap(), None, "head 1's flip is pending");
        rig.vblank();
        assert_eq!(screens(&rig), (rig.read_surface(&dev, &a), rig.read_surface(&dev, &b)));
        assert_eq!(dev.try_flip_head(1, &c).unwrap(), Some(2));
        rig.vblank();
        assert_eq!(screens(&rig), (rig.read_surface(&dev, &a), rig.read_surface(&dev, &c)));
        assert_eq!((dev.head_flip_completed(0), dev.head_flip_completed(1)), (Ok(1), Ok(2)));
        assert_eq!((dev.head_scanout_state(0), dev.head_scanout_state(1)), (Ok(ScanoutState::Live), Ok(ScanoutState::Live)));
        let stats1 = rig.display(|d| d.head_stats(1).unwrap());
        assert_eq!((stats1.flips_latched, stats1.win_exceptions, rig.stats().flips_latched), (2, 0, 1));

        // Hot-plug state and EDID: both sinks join the layout, side by side.
        assert_eq!(dev.poll_display_hotplug(), Ok(true));
        assert_eq!(dev.poll_display_hotplug(), Ok(false), "nothing changed since");
        let layout = dev.display_layout().clone();
        let (h0, h1) = (layout.head(0).unwrap(), layout.head(1).unwrap());
        assert_eq!((h0.display_id, h1.display_id, h1.mode.hactive, h1.mode.vactive, h1.rect.x), (id0, id1, rig::W, rig::H, rig::W as i32));
        let e1 = dev.read_display_edid(id1).unwrap();
        assert_eq!((e1.name_str(), e1.preferred_mode.hactive, e1.width_mm), ("MKP HEAD 1", rig::W, 600));
        // E-DDC over AUX reads the same block: a one-byte offset write and eight 16-byte reads,
        // MOT held from the write to the last read.
        rig.display(|d| d.heads[1].aux_log.clear());
        let mut blocks = [[0u8; 128]; MAX_EDID_BLOCKS];
        assert_eq!(read_edid_over_ddc(&mut NvAuxDdcBus::new(dev.tx, &mut dev.mock_mut().unwrap().rpc, id1), &mut blocks), Ok(1));
        assert_eq!(&blocks[0][..], &edid1[..]);
        let mut want = vec![(AUX_I2C_WRITE | AUX_I2C_MOT, 0x50, 1)];
        want.extend([(AUX_I2C_READ | AUX_I2C_MOT, 0x50, 16); 7]);
        want.push((AUX_I2C_READ, 0x50, 16));
        assert_eq!(rig.display(|d| d.heads[1].aux_log.clone()), want);
        // RM without an EDID for it: the driver reads the sink itself.
        rig.display(|d| d.heads[1].refuse_edid_v2 = true);
        assert_eq!(dev.read_display_edid(id1).as_ref(), Ok(&e1));
        rig.display(|d| d.heads[1].refuse_edid_v2 = false);

        // DDC/CI brightness over I2C-over-AUX, through seven DEFERs.
        assert_eq!(dev.get_display_brightness(id1), Ok(100));
        rig.display(|d| d.heads[1].aux_defers = 7);
        assert_eq!(dev.set_display_brightness(id1, 75), Ok(75));
        assert_eq!(rig.display(|d| (d.head_vcp_brightness(0), d.head_vcp_brightness(1), d.heads[1].aux_defers)), (Some(100), Some(75), 0));
        assert_eq!((dev.get_display_brightness(id1), dev.display_layout().head(1).unwrap().brightness_pct), (Ok(75), Some(75)));
        // Eight DEFERs in a row are more than one request waits for: seven 1 ms backoffs.
        rig.display(|d| d.heads[1].aux_defers = 8);
        let t = rig.tx.monotonic_ns();
        assert_eq!(NvAuxDdcBus::new(dev.tx, &mut dev.mock_mut().unwrap().rpc, id1).i2c_read(DDCCI_ADDR, &mut [0; 11]), Err(DdcError::Timeout));
        assert!(rig.tx.monotonic_ns() - t >= 7_000_000);
        assert_eq!(dev.get_display_brightness(head_display_id(3)), Err(NvError::Ddc(DdcError::BusIo)), "no such display");

        // Hot-unplug of head 1: it leaves the layout and gives its channel back, one step a
        // poll; its flip back never latches without a monitor. Head 0 flips on throughout.
        rig.display(|d| d.set_head_connected(1, false, None));
        assert_eq!(dev.poll_display_hotplug(), Ok(true));
        assert!(dev.display_layout().head(1).is_none() && dev.display_layout().head(0).is_some());
        assert_eq!(dev.try_flip_head(0, &b).unwrap(), Some(2));
        rig.vblank();
        rig.tx.delay_us(3 * rig::PERIOD_US + 1);
        assert_eq!(dev.poll_display_hotplug(), Ok(false));
        assert_eq!(counts(), (objects + 4, dma + 2), "head 1's window, event and DMA are gone, head 0's stay");
        assert_eq!((dev.head_scanout_state(0), dev.head_scanout_state(1)), (Ok(ScanoutState::Live), Ok(ScanoutState::Degraded)));
        assert_eq!(screens(&rig).0, rig.read_surface(&dev, &b));

        // Hot-replug: the sink is back in the layout, but without a core channel its raster is
        // not, so the head is not taken over again, and the refusal leaves nothing behind.
        rig.display(|d| d.set_head_connected(1, true, None));
        assert_eq!(dev.poll_display_hotplug(), Ok(true));
        assert_eq!(dev.display_layout().head(1).map(|h| (h.display_id, &h.name[..h.name_len as usize] == b"MKP HEAD 1")), Some((id1, true)));
        assert!(dev.ensure_head_scanout(1, rig.mode(), true).is_err());
        assert_eq!(counts(), (objects + 4, dma + 2));

        // Head 0 back to the firmware; every head and the roots go.
        assert_eq!(rig.release(&mut dev), Ok(true));
        assert_eq!(dev.release_all_scanouts(), Ok(false), "head 1's source stayed unknown");
        assert_eq!(counts(), (objects, dma));
        assert_eq!(rig.scanout(), rig.fb_rows());
        assert_eq!(rig.stats().core_allocs, 0, "D1: never a core channel");
        rig.tx.dma_free(fb1);
        rig.finish(dev);
    }

    #[test]
    fn mock_display_controls_refuse_what_they_do_not_know() {
        let rig = Rig::new(0);
        let ctl = |cmd: u32, p: &[u8]| rig.display(|d| d.rm_control(Some(NV04_DISPLAY_COMMON), cmd, p).0);
        assert_eq!(ctl(0x0073_0199, &[0; 12]), NV_ERR_NOT_SUPPORTED);
        assert_eq!(ctl(NV0073_CTRL_CMD_SYSTEM_GET_CONNECT_STATE, &[0; 8]), NV_ERR_INVALID_ARGUMENT);
        let mut aux = vec![0u8; AUX_PARAMS_LEN];
        aux[4..8].copy_from_slice(&1u32.to_le_bytes());
        aux[32..36].copy_from_slice(&17u32.to_le_bytes());
        assert_eq!(ctl(NV0073_CTRL_CMD_DP_AUXCH_CTRL, &aux), NV_ERR_INVALID_ARGUMENT, "more than 16 bytes");
        assert_eq!(rig.display(|d| d.rm_control(Some(NV01_DEVICE_0), NV0073_CTRL_CMD_DP_AUXCH_CTRL, &aux).0), NV_ERR_INVALID_OBJECT_HANDLE);
    }
}
