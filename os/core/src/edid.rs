//! EDID 1.3/1.4 with CTA-861 (rev 1-3) and DisplayID 1.3/2.0 extensions, parsed into one
//! allocation-free [`ParsedEdid`]: the preferred timing, up to [`MAX_EDID_MODES`] modes, the VRR
//! range, the CTA audio descriptors and speaker allocation, the physical size and an integer
//! HiDPI scale. Shared by every display engine (NVIDIA, RK3399, later AMD and Intel).
//!
//! Wire formats: VESA E-EDID, DMT, CTA-861-G tables 1–3, and the HDMI Forum
//! and DisplayID field layouts in `os/docs/hw/nvidia/gb202-display.md`.
//! All timing calculations use integers. No block data is retained.
#![forbid(unsafe_code)]

pub const MAX_EDID_BLOCKS: usize = 8;
pub const MAX_EDID_MODES: usize = 64;
pub const MAX_EDID_SADS: usize = 16;
pub const EDID_HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];

const EXT_CTA861: u8 = 0x02;
const EXT_DISPLAYID: u8 = 0x70;
const OUI_HDMI_FORUM: u32 = 0xC4_5DD8;
const OUI_AMD_FREESYNC: u32 = 0x00_001A;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayMode {
    pub pixel_hz: u64,
    pub hactive: u32,
    pub hfp: u32,
    pub hsync: u32,
    pub hbp: u32,
    pub vactive: u32,
    pub vfp: u32,
    pub vsync: u32,
    pub vbp: u32,
    pub hsync_high: bool,
    pub vsync_high: bool,
    /// Vertical values are per field when set.
    pub interlaced: bool,
    /// The CTA-861 Video Identification Code; 0 for a timing that is not a CTA one.
    pub vic: u8,
    pub preferred: bool,
}

impl DisplayMode {
    pub const fn htotal(&self) -> u32 {
        self.hactive + self.hfp + self.hsync + self.hbp
    }
    pub const fn vtotal(&self) -> u32 {
        self.vactive + self.vfp + self.vsync + self.vbp
    }
    /// Refresh rate in millihertz (0 if totals are zero); the field rate for an interlaced mode.
    pub const fn refresh_mhz(&self) -> u32 {
        let t = self.htotal() as u64 * self.vtotal() as u64;
        if t == 0 {
            0
        } else {
            let rate = (self.pixel_hz as u128 * 1000 + t as u128 / 2) / t as u128;
            if rate > u32::MAX as u128 { u32::MAX } else { rate as u32 }
        }
    }
    pub const fn refresh_hz_rounded(&self) -> u32 {
        ((self.refresh_mhz() as u64 + 500) / 1000) as u32
    }
    pub fn refresh_hz_f64(&self) -> f64 {
        f64::from(self.refresh_mhz()) / 1000.0
    }
    pub const fn frame_period_ns(&self) -> u64 {
        let mhz = self.refresh_mhz() as u64;
        if mhz == 0 { 16_666_667 } else { (1_000_000_000_000 + mhz / 2) / mhz }
    }
    fn area(&self) -> u64 {
        u64::from(self.hactive) * u64::from(self.vactive)
    }
    /// The same raster and clock (flags `vic` and `preferred` aside).
    pub const fn same_timing(&self, o: &DisplayMode) -> bool {
        self.pixel_hz == o.pixel_hz && self.hactive == o.hactive && self.hfp == o.hfp && self.hsync == o.hsync && self.hbp == o.hbp
            && self.vactive == o.vactive && self.vfp == o.vfp && self.vsync == o.vsync && self.vbp == o.vbp
            && self.hsync_high == o.hsync_high && self.vsync_high == o.vsync_high && self.interlaced == o.interlaced
    }
    const EMPTY: DisplayMode = DisplayMode { pixel_hz: 0, hactive: 0, hfp: 0, hsync: 0, hbp: 0, vactive: 0, vfp: 0, vsync: 0, vbp: 0, hsync_high: false, vsync_high: false, interlaced: false, vic: 0, preferred: false };
}

/// Increasing detail, used to choose the raster for duplicate advertisements.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModeSource {
    #[default]
    EstablishedTiming,
    StandardTiming,
    CtaVic,
    CtaDtd,
    BaseDtd,
    DisplayId,
}

/// Sink capabilities belong to an EDID entry. Drivers can still construct a
/// bare DisplayMode for fixed panels and firmware timings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModeInfo {
    pub source: ModeSource,
    pub ycbcr420_only: bool,
    pub ycbcr420_also: bool,
}

impl ModeInfo {
    const fn new(source: ModeSource) -> Self {
        Self { source, ycbcr420_only: false, ycbcr420_also: false }
    }

    /// Retention order for both the parser and smaller policy inventories.
    pub(crate) fn priority(self, m: &DisplayMode) -> (bool, ModeSource, u64) {
        (m.preferred || self.source == ModeSource::DisplayId, self.source, m.area().saturating_mul(u64::from(m.refresh_mhz())))
    }
}

/// Zero for any numeric limit means unlimited. The framebuffer is packed
/// 32 bpp. Drivers can check pitch, PHY and link constraints separately.
#[derive(Clone, Copy, Debug, Default)]
pub struct ModeFilter {
    pub max_pixel_hz: u64,
    pub max_hactive: u32,
    pub max_vactive: u32,
    pub max_fb_bytes: u64,
    pub allow_interlaced: bool,
    pub allow_ycbcr420_only: bool,
}

impl ModeFilter {
    pub fn allows(&self, m: &DisplayMode, info: ModeInfo) -> bool {
        (self.allow_interlaced || !m.interlaced)
            && (self.allow_ycbcr420_only || !info.ycbcr420_only)
            && (self.max_pixel_hz == 0 || m.pixel_hz <= self.max_pixel_hz)
            && (self.max_hactive == 0 || m.hactive <= self.max_hactive)
            && (self.max_vactive == 0 || m.vactive <= self.max_vactive)
            && (self.max_fb_bytes == 0 || m.area() <= self.max_fb_bytes / 4)
    }
}

/// Match a nominal rate to the closest timing within 1.5 Hz. Without a
/// requested rate the fastest timing wins.
pub fn match_display_mode(modes: &[DisplayMode], width: u32, height: u32, target_hz: Option<u32>) -> Option<DisplayMode> {
    let target = target_hz.map(|hz| u64::from(hz) * 1000);
    modes.iter().filter(|m| (m.hactive, m.vactive) == (width, height)).filter_map(|m| {
        let rate = m.refresh_mhz();
        let delta = target.map_or(0, |t| t.abs_diff(u64::from(rate)));
        let fastest = if target.is_none() { rate } else { 0 };
        (rate > 0 && delta <= 1500).then_some(((core::cmp::Reverse(delta), fastest, m.preferred, rate), m))
    }).max_by_key(|&(key, _)| key).map(|(_, m)| *m)
}

/// FNV-1a of the complete validated blocks, with zero reserved for no EDID.
pub fn edid_fingerprint(raw: &[u8]) -> u64 {
    raw.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)).max(1)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VrrRange {
    pub min_hz: u16,
    pub max_hz: u16,
    pub source: VrrSource,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VrrSource {
    #[default]
    RangeLimits,
    HdmiForum,
    FreeSync,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EdidAudioSad {
    /// CTA audio format code: 1 LPCM, 2 AC-3, ... 15 extended.
    pub format_code: u8,
    pub max_channels: u8,
    /// Bit 0 32 kHz .. bit 6 192 kHz.
    pub sample_rates_mask: u8,
    /// LPCM only: bit 0 16-bit, bit 1 20-bit, bit 2 24-bit; 0 for compressed formats.
    pub bit_depths_mask: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdidError {
    BadHeader,
    BadChecksum { block: u8 },
    NoModes,
    TooShort,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedEdid {
    pub edid_fingerprint: u64,
    pub manufacturer: [u8; 3],
    pub product_code: u16,
    pub serial_number: u32,
    pub version: (u8, u8),
    pub digital: bool,
    /// Bits per colour from the EDID 1.4 video input byte: 6, 8, 10, 12, 14, 16, or 0 if unspecified.
    pub bpc: u8,
    /// Refined from the preferred DTD when it gives a size, else the base block's cm * 10.
    pub width_mm: u16,
    pub height_mm: u16,
    pub name: [u8; 13],
    pub name_len: u8,
    pub preferred_mode: DisplayMode,
    pub modes: [DisplayMode; MAX_EDID_MODES],
    pub mode_info: [ModeInfo; MAX_EDID_MODES],
    pub mode_count: usize,
    pub vrr: Option<VrrRange>,
    pub hdmi_20_max_tmds_mhz: u16,
    pub hdmi_21_max_frl_rate: u8,
    pub hdmi_scdc_present: bool,
    pub hdmi_rr_capable: bool,
    pub hdmi_lte_340mcsc_scramble: bool,
    pub hdmi_dsc_1p2: bool,
    pub hdmi_dsc_max_frl_rate: u8,
    /// HDMI Forum slice count code.
    pub hdmi_dsc_max_slices: u8,
    pub supports_bt2020: bool,
    pub hdr_eotf_mask: u8,
    pub hdr_max_luminance: u8,
    pub basic_audio: bool,
    pub speaker_allocation: u8,
    pub audio_sads: [EdidAudioSad; MAX_EDID_SADS],
    pub audio_sad_count: usize,
}

impl ParsedEdid {
    const EMPTY: ParsedEdid = ParsedEdid {
        edid_fingerprint: 0,
        manufacturer: [0; 3],
        product_code: 0,
        serial_number: 0,
        version: (0, 0),
        digital: false,
        bpc: 0,
        width_mm: 0,
        height_mm: 0,
        name: [0; 13],
        name_len: 0,
        preferred_mode: DisplayMode::EMPTY,
        modes: [DisplayMode::EMPTY; MAX_EDID_MODES],
        mode_info: [ModeInfo::new(ModeSource::EstablishedTiming); MAX_EDID_MODES],
        mode_count: 0,
        vrr: None,
        hdmi_20_max_tmds_mhz: 0,
        hdmi_21_max_frl_rate: 0,
        hdmi_scdc_present: false,
        hdmi_rr_capable: false,
        hdmi_lte_340mcsc_scramble: false,
        hdmi_dsc_1p2: false,
        hdmi_dsc_max_frl_rate: 0,
        hdmi_dsc_max_slices: 0,
        supports_bt2020: false,
        hdr_eotf_mask: 0,
        hdr_max_luminance: 0,
        basic_audio: false,
        speaker_allocation: 0,
        audio_sads: [EdidAudioSad { format_code: 0, max_channels: 0, sample_rates_mask: 0, bit_depths_mask: 0 }; MAX_EDID_SADS],
        audio_sad_count: 0,
    };

    /// A built-in panel that has no EDID (an RK3399 MIPI-DSI LCD): its one mode, size and name,
    /// so it joins a `DisplayLayout` like any other sink.
    pub fn fixed_panel(mode: DisplayMode, width_mm: u16, height_mm: u16, name: &[u8]) -> ParsedEdid {
        let mut e = ParsedEdid::EMPTY;
        e.digital = true;
        e.width_mm = width_mm;
        e.height_mm = height_mm;
        let n = name.len().min(13);
        e.name[..n].copy_from_slice(&name[..n]);
        e.name_len = n as u8;
        let mode = DisplayMode { preferred: true, ..mode };
        e.preferred_mode = mode;
        e.modes[0] = mode;
        e.mode_info[0] = ModeInfo::new(ModeSource::BaseDtd);
        e.mode_count = 1;
        e
    }

    /// Physical DPI in milli-DPI (e.g. 163_200 for 163.2 DPI), or `None` if `width_mm == 0`.
    pub const fn physical_dpi_milli(&self) -> Option<u32> {
        if self.width_mm == 0 {
            return None;
        }
        Some((self.preferred_mode.hactive as u64 * 25_400 / self.width_mm as u64) as u32)
    }

    /// Recommended integer HiDPI scale in percent: `100`, `125`, `150`, `175`, or `200`.
    pub const fn recommended_scale_pct(&self) -> u16 {
        match self.physical_dpi_milli() {
            None => 100,
            Some(d) if d < 125_000 => 100,
            Some(d) if d < 150_000 => 125,
            Some(d) if d < 180_000 => 150,
            Some(d) if d < 220_000 => 175,
            Some(_) => 200,
        }
    }

    pub fn name_str(&self) -> &str {
        let n = &self.name[..(self.name_len as usize).min(13)];
        core::str::from_utf8(n).unwrap_or("")
    }

    pub fn manufacturer_id(&self) -> [u8; 3] {
        self.manufacturer
    }

    /// Use the PNP identifier and product code when there is no product name.
    pub fn display_name(&self) -> &str {
        if self.name_len == 0 && self.edid_fingerprint != 0 {
            core::str::from_utf8(&self.name[..8]).unwrap_or("")
        } else {
            self.name_str()
        }
    }

    pub fn modes(&self) -> &[DisplayMode] {
        &self.modes[..self.mode_count.min(MAX_EDID_MODES)]
    }

    pub fn modes_with_info(&self) -> impl Iterator<Item = (&DisplayMode, ModeInfo)> {
        self.modes().iter().zip(self.mode_info.iter().copied())
    }

    /// Sorted prefix of the advertised modes that pass both filters. A
    /// short destination still gets the largest, fastest modes.
    pub fn filtered_modes(&self, filter: ModeFilter, extra: impl Fn(&DisplayMode) -> bool, out: &mut [DisplayMode]) -> usize {
        let key = |m: &DisplayMode| (m.area(), m.refresh_mhz(), m.preferred);
        let mut n = 0;
        for (m, info) in self.modes_with_info() {
            if !filter.allows(m, info) || !extra(m) { continue; }
            let rank = key(m);
            let at = out[..n].partition_point(|other| key(other) >= rank);
            if at < out.len() {
                n = (n + 1).min(out.len());
                out.copy_within(at..n - 1, at + 1);
                out[at] = *m;
            }
        }
        n
    }

    fn push_mode(&mut self, mut m: DisplayMode, mut info: ModeInfo) {
        let rate = m.refresh_mhz();
        if rate == 0 || m.hactive == 0 || m.vactive == 0 {
            return;
        }
        let n = self.mode_count;
        let same = self.modes[..n].iter().position(|h| {
            h.hactive == m.hactive && h.vactive == m.vactive && h.interlaced == m.interlaced && h.refresh_mhz().abs_diff(rate) <= 500
        });
        let slot = if let Some(i) = same {
            let mut other = self.modes[i];
            let prev = self.mode_info[i];
            // An RGB advertisement permits RGB even when another block only
            // supports 4:2:0. Use the actual RGB raster in that case.
            if (!prev.ycbcr420_only, prev.source, other.preferred) >= (!info.ycbcr420_only, info.source, m.preferred) {
                core::mem::swap(&mut other, &mut m);
                info.source = prev.source;
            }
            m.preferred |= other.preferred;
            if m.vic == 0 { m.vic = other.vic; }
            info.ycbcr420_also |= prev.ycbcr420_also || prev.ycbcr420_only != info.ycbcr420_only;
            info.ycbcr420_only &= prev.ycbcr420_only;
            i
        } else if n < MAX_EDID_MODES {
            self.mode_count += 1;
            n
        } else {
            let priority = |i: usize| self.mode_info[i].priority(&self.modes[i]);
            let Some(i) = (0..n).min_by_key(|&i| priority(i)) else { return };
            if priority(i) >= info.priority(&m) { return; }
            i
        };
        self.modes[slot] = m;
        self.mode_info[slot] = info;
    }

    fn set_vrr(&mut self, v: VrrRange) {
        let rank = |s: VrrSource| match s {
            VrrSource::RangeLimits => 0,
            VrrSource::FreeSync => 1,
            VrrSource::HdmiForum => 2,
        };
        if v.min_hz == 0 || v.max_hz <= v.min_hz {
            return;
        }
        if self.vrr.map_or(true, |old| rank(v.source) > rank(old.source)) {
            self.vrr = Some(v);
        }
    }
}

fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |sum, &x| sum.wrapping_add(x))
}

/// Read block one before finalising a segmented E-DDC read. HDMI Forum
/// sinks can advertise only the first CTA extension in the base block.
pub fn edid_total_blocks(block0: &[u8; 128], block1: Option<&[u8; 128]>) -> usize {
    let mut count = block0[126];
    if let Some(b) = block1.filter(|b| count != 0 && b[0] == EXT_CTA861 && checksum(&b[..]) == 0) {
        for (tag, data) in cta_blocks(b) {
            if let (7, [0x78, n, ..]) = (tag, data) {
                if *n != 0 {
                    count = *n;
                    break;
                }
            }
        }
    }
    (1 + usize::from(count)).min(MAX_EDID_BLOCKS)
}

/// An 18-byte detailed timing descriptor; `None` for a display descriptor (pixel clock 0).
/// Also returns the image size in mm it carries.
fn parse_dtd(d: &[u8]) -> Option<(DisplayMode, u16, u16)> {
    if d.len() < 18 {
        return None;
    }
    let pclk = u16::from_le_bytes([d[0], d[1]]);
    if pclk == 0 {
        return None;
    }
    let hactive = u32::from(d[2]) | u32::from(d[4] >> 4) << 8;
    let hblank = u32::from(d[3]) | u32::from(d[4] & 0xf) << 8;
    let vactive = u32::from(d[5]) | u32::from(d[7] >> 4) << 8;
    let vblank = u32::from(d[6]) | u32::from(d[7] & 0xf) << 8;
    let hfp = u32::from(d[8]) | u32::from(d[11] >> 6) << 8;
    let hsync = u32::from(d[9]) | u32::from((d[11] >> 4) & 3) << 8;
    let vfp = u32::from(d[10] >> 4) | u32::from((d[11] >> 2) & 3) << 4;
    let vsync = u32::from(d[10] & 0xf) | u32::from(d[11] & 3) << 4;
    let w_mm = u16::from(d[12]) | u16::from(d[14] >> 4) << 8;
    let h_mm = u16::from(d[13]) | u16::from(d[14] & 0xf) << 8;
    let flags = d[17];
    let digital_sep = flags & 0x18 == 0x18;
    let m = DisplayMode {
        pixel_hz: u64::from(pclk) * 10_000,
        hactive,
        hfp,
        hsync,
        hbp: hblank.checked_sub(hfp + hsync)?,
        vactive,
        vfp,
        vsync,
        vbp: vblank.checked_sub(vfp + vsync)?,
        hsync_high: digital_sep && flags & 0x02 != 0,
        vsync_high: digital_sep && flags & 0x04 != 0,
        interlaced: flags & 0x80 != 0,
        vic: 0,
        preferred: false,
    };
    Some((m, w_mm, h_mm))
}

/// Parses 1..=MAX_EDID_BLOCKS 128-byte EDID blocks (base + CTA-861 + DisplayID extensions).
/// A block reader may supply a prefix. Bytes beyond the effective count are ignored.
pub fn parse_edid_blocks(blocks: &[[u8; 128]]) -> Result<ParsedEdid, EdidError> {
    let Some(b0) = blocks.first() else { return Err(EdidError::TooShort) };
    if b0[..8] != EDID_HEADER {
        return Err(EdidError::BadHeader);
    }
    let n = blocks.len().min(edid_total_blocks(b0, blocks.get(1)));
    for (i, b) in blocks[..n].iter().enumerate() {
        if checksum(b) != 0 {
            return Err(EdidError::BadChecksum { block: i as u8 });
        }
    }
    let mut e = ParsedEdid::EMPTY;
    e.edid_fingerprint = edid_fingerprint(blocks[..n].as_flattened());
    let id = u16::from_be_bytes([b0[8], b0[9]]);
    let letter = |s: u16| match ((id >> s) & 0x1f) as u8 {
        c @ 1..=26 => b'A' - 1 + c,
        _ => b'?',
    };
    e.manufacturer = [letter(10), letter(5), letter(0)];
    e.product_code = u16::from_le_bytes([b0[10], b0[11]]);
    e.serial_number = u32::from_le_bytes([b0[12], b0[13], b0[14], b0[15]]);
    e.version = (b0[18], b0[19]);
    e.digital = b0[20] & 0x80 != 0;
    if e.digital && e.version >= (1, 4) {
        e.bpc = match (b0[20] >> 4) & 7 {
            1 => 6,
            2 => 8,
            3 => 10,
            4 => 12,
            5 => 14,
            6 => 16,
            _ => 0,
        };
    }
    if b0[21] != 0 && b0[22] != 0 {
        e.width_mm = u16::from(b0[21]) * 10;
        e.height_mm = u16::from(b0[22]) * 10;
    }
    let continuous = e.version >= (1, 4) && b0[24] & 0x01 != 0;

    let mut first_dtd = true;
    for i in 0..4 {
        let d = &b0[0x36 + 18 * i..0x36 + 18 * (i + 1)];
        if let Some((mut m, w_mm, h_mm)) = parse_dtd(d) {
            if first_dtd {
                m.preferred = true;
                e.preferred_mode = m;
                if w_mm != 0 && h_mm != 0 {
                    (e.width_mm, e.height_mm) = (w_mm, h_mm);
                }
                first_dtd = false;
            }
            e.push_mode(m, ModeInfo::new(ModeSource::BaseDtd));
            continue;
        }
        if d[..3] != [0; 3] { continue; }
        match d[3] {
            0xFC => {
                let text = &d[5..18];
                let len = text.iter().position(|&c| !(0x20..=0x7e).contains(&c)).unwrap_or(13);
                let text = text[..len].trim_ascii();
                e.name[..text.len()].copy_from_slice(text);
                e.name_len = text.len() as u8;
            }
            0xFD if continuous => {
                // EDID 1.4 offset flags: byte 4 bit 0 min +255, bit 1 max +255 (vertical).
                let min = u16::from(d[5]) + if d[4] & 0x03 == 0x03 { 255 } else { 0 };
                let max = u16::from(d[6]) + if d[4] & 0x02 != 0 { 255 } else { 0 };
                e.set_vrr(VrrRange { min_hz: min, max_hz: max, source: VrrSource::RangeLimits });
            }
            0xFA => standard_timings(&mut e, &d[5..17]),
            _ => {}
        }
    }
    if e.name_len == 0 {
        e.name[..3].copy_from_slice(&e.manufacturer);
        e.name[3] = b' ';
        for i in 0..4 {
            e.name[4 + i] = b"0123456789ABCDEF"[usize::from(e.product_code >> (12 - 4 * i) & 15)];
        }
    }

    for b in &blocks[1..n] {
        match b[0] {
            EXT_CTA861 => parse_cta(&mut e, b),
            EXT_DISPLAYID => parse_displayid(&mut e, b),
            _ => {}
        }
    }
    standard_timings(&mut e, &b0[0x26..0x36]);
    established_timings(&mut e, &b0[0x23..0x26]);
    // Resolve preference after merging duplicates, including their encoding restrictions.
    let best = e.modes_with_info().max_by_key(|(m, info)| {
        (!info.ycbcr420_only, !m.interlaced, m.preferred, m.same_timing(&e.preferred_mode), m.area(), m.refresh_mhz())
    }).map(|(m, _)| *m).ok_or(EdidError::NoModes)?;
    e.preferred_mode = best;
    Ok(e)
}

/// The same from raw bytes: at least the base block and every extension it announces (up to
/// `MAX_EDID_BLOCKS` in all).
pub fn parse_edid_slice(raw: &[u8]) -> Result<ParsedEdid, EdidError> {
    let blocks = raw.as_chunks::<128>().0;
    let Some(base) = blocks.first() else { return Err(EdidError::TooShort) };
    if blocks.len() < edid_total_blocks(base, blocks.get(1)) {
        return Err(EdidError::TooShort);
    }
    parse_edid_blocks(blocks)
}

/// Every consumer (including the extension count probe) sees the same
/// checked data block collection. A truncated block ends the collection.
fn cta_blocks(b: &[u8; 128]) -> impl Iterator<Item = (u8, &[u8])> {
    let end = usize::from(b[2]);
    let mut bytes = if b[1] >= 3 && (4..=127).contains(&end) { &b[4..end] } else { &[] };
    core::iter::from_fn(move || {
        let (&header, payload) = bytes.split_first()?;
        let (data, rest) = payload.split_at_checked(usize::from(header & 31))?;
        bytes = rest;
        Some((header >> 5, data))
    })
}

fn parse_cta(e: &mut ParsedEdid, b: &[u8; 128]) {
    if b[1] >= 2 {
        e.basic_audio |= b[3] & 0x40 != 0;
    }
    // Bitmap indices count SVDs (including unknown codes), across all Video
    // Data Blocks in this extension. A map with no bytes selects all SVDs.
    let map = cta_blocks(b).find_map(|(tag, p)| match (tag, p) {
        (7, [0x0f, map @ ..]) => Some(map),
        _ => None,
    });
    let mut index = 0;
    for (tag, p) in cta_blocks(b) {
        match (tag, p) {
            (1, _) => {
                for sad in p.chunks_exact(3) {
                    if e.audio_sad_count >= MAX_EDID_SADS { break; }
                    let format_code = (sad[0] >> 3) & 0x0f;
                    e.audio_sads[e.audio_sad_count] = EdidAudioSad {
                        format_code,
                        max_channels: (sad[0] & 7) + 1,
                        sample_rates_mask: sad[1] & 0x7f,
                        bit_depths_mask: if format_code == 1 { sad[2] & 0x07 } else { 0 },
                    };
                    e.audio_sad_count += 1;
                }
            }
            (2, svds) | (7, [0x0e, svds @ ..]) => {
                for &svd in svds {
                    let mut info = ModeInfo::new(ModeSource::CtaVic);
                    if tag == 2 {
                        info.ycbcr420_also = map.is_some_and(|bits| {
                            bits.is_empty() || bits.get(index / 8).is_some_and(|byte| byte & (1 << (index % 8)) != 0)
                        });
                        index += 1;
                    } else {
                        info.ycbcr420_only = true;
                    }
                    let native = tag == 2 && (129..=192).contains(&svd);
                    if let Some(mut m) = cta861_vic_mode(if native { svd & 0x7f } else { svd }) {
                        m.preferred = native;
                        e.push_mode(m, info);
                    }
                }
            }
            (3, [lo, mid, hi, data @ ..]) => {
                let oui = u32::from_le_bytes([*lo, *mid, *hi, 0]);
                match oui {
                    OUI_HDMI_FORUM => hdmi_forum(e, data),
                    OUI_AMD_FREESYNC if data.len() >= 4 => {
                        e.set_vrr(VrrRange { min_hz: u16::from(data[2]), max_hz: u16::from(data[3]), source: VrrSource::FreeSync });
                    }
                    _ => {}
                }
            }
            (4, [allocation, ..]) => e.speaker_allocation |= allocation,
            (7, [0x05, colors, ..]) => e.supports_bt2020 |= colors & 0xe0 != 0,
            (7, [0x06, eotf, _, luminance @ ..]) => {
                e.hdr_eotf_mask |= eotf;
                if let Some(&max) = luminance.first() { e.hdr_max_luminance = max; }
            }
            // HF-SCDB normally pads the OUI position with two reserved bytes.
            (7, [0x79, 0, 0, data @ ..]) | (7, [0x79, data @ ..]) => hdmi_forum(e, data),
            (7, [kind @ (0x22 | 0x2a), rev, data @ ..]) => displayid_timings(e, *kind, *rev, data),
            _ => {}
        }
    }
    let off = usize::from(b[2]);
    if (4..=127).contains(&off) {
        let native = if b[1] >= 2 { usize::from(b[3] & 15) } else { 0 };
        for (i, d) in b[off..127].chunks_exact(18).enumerate() {
            if let Some((mut m, _, _)) = parse_dtd(d) {
                m.preferred = i < native;
                e.push_mode(m, ModeInfo::new(ModeSource::CtaDtd));
            }
        }
    }
}

/// HF-VSDB and HF-SCDB from the version byte onwards.
fn hdmi_forum(e: &mut ParsedEdid, data: &[u8]) {
    let [_, tmds, flags, frl, ..] = data else { return };
    e.hdmi_20_max_tmds_mhz = e.hdmi_20_max_tmds_mhz.max(u16::from(*tmds) * 5);
    e.hdmi_scdc_present |= flags & 0x80 != 0;
    e.hdmi_rr_capable |= flags & 0x40 != 0;
    e.hdmi_lte_340mcsc_scramble |= flags & 0x08 != 0;
    e.hdmi_21_max_frl_rate = e.hdmi_21_max_frl_rate.max(frl >> 4);
    if data.len() >= 7 {
        let min = u16::from(data[5] & 0x3f);
        let max = u16::from(data[5] >> 6) << 8 | u16::from(data[6]);
        e.set_vrr(VrrRange { min_hz: min, max_hz: max, source: VrrSource::HdmiForum });
    }
    if let Some(&dsc) = data.get(7) {
        e.hdmi_dsc_1p2 |= dsc & 0x80 != 0;
    }
    if let Some(&limits) = data.get(8) {
        e.hdmi_dsc_max_frl_rate = limits >> 4;
        e.hdmi_dsc_max_slices = limits & 15;
    }
}

fn parse_displayid(e: &mut ParsedEdid, b: &[u8; 128]) {
    // Includes the section checksum, which precedes the outer EDID checksum.
    let end = 5 + usize::from(b[2]);
    if end >= 127 || checksum(&b[1..=end]) != 0 { return; }
    let mut blocks = &b[5..end];
    while let [tag, rev, len, rest @ ..] = blocks {
        let Some((payload, next)) = rest.split_at_checked(usize::from(*len)) else { break };
        match (b[1] >> 4, *tag) {
            (1, 0x03) | (2, 0x22 | 0x2a) => displayid_timings(e, *tag, *rev, payload),
            _ => {}
        }
        blocks = next;
    }
}

fn displayid_timings(e: &mut ParsedEdid, tag: u8, header: u8, data: &[u8]) {
    let rev = header & 7;
    let extra = usize::from((header >> 4) & 7);
    let stride = match tag {
        0x03 => 20,
        0x22 => 20 + extra,
        0x2a if extra <= 2 => 6 + extra,
        _ => return,
    };
    for d in data.chunks_exact(stride) {
        let mut info = ModeInfo::new(ModeSource::DisplayId);
        let mode = if tag == 0x2a {
            info.ycbcr420_only = d[0] & 0x80 != 0;
            formula_timing(d)
        } else {
            info.ycbcr420_only = tag == 0x22 && rev >= 2 && d[3] & 0x80 != 0;
            let preferred = (tag == 0x03 || rev == 0) && d[3] & 0x80 != 0;
            displayid_timing(d, if tag == 0x03 { 10_000 } else { 1000 }, preferred)
        };
        if let Some(m) = mode { e.push_mode(m, info); }
    }
}

/// Type I and Type VII store each quantity minus one.
fn displayid_timing(d: &[u8], unit_hz: u64, preferred: bool) -> Option<DisplayMode> {
    let le16 = |i: usize| u32::from(u16::from_le_bytes([d[i], d[i + 1]]));
    let clk = u32::from_le_bytes([d[0], d[1], d[2], 0]) + 1;
    let hfp = (le16(8) & 0x7fff) + 1;
    let hsync = le16(10) + 1;
    let vfp = (le16(16) & 0x7fff) + 1;
    let vsync = le16(18) + 1;
    Some(DisplayMode {
        pixel_hz: u64::from(clk) * unit_hz,
        hactive: le16(4) + 1,
        hfp,
        hsync,
        hbp: (le16(6) + 1).checked_sub(hfp + hsync)?,
        vactive: le16(12) + 1,
        vfp,
        vsync,
        vbp: (le16(14) + 1).checked_sub(vfp + vsync)?,
        hsync_high: d[9] & 0x80 != 0,
        vsync_high: d[17] & 0x80 != 0,
        interlaced: d[3] & 0x10 != 0,
        vic: 0,
        preferred,
    })
}

fn formula_timing(d: &[u8]) -> Option<DisplayMode> {
    let w = u32::from(u16::from_le_bytes([d[1], d[2]])) + 1;
    let h = u32::from(u16::from_le_bytes([d[3], d[4]])) + 1;
    let options = d.get(6).copied().unwrap_or(0);
    let hz = u32::from(d[5]) + (u32::from(options & 3) << 8) + 1;
    let selector = d[0] & 0x10 != 0;
    let mut m = DisplayMode { hactive: w, vactive: h, hfp: 8, hsync: 32, vsync: 8, hsync_high: true, ..DisplayMode::EMPTY };
    let vblank;
    match d[0] & 7 {
        1 => return Some(cvt_reduced_blanking_v1(w, h, hz)),
        2 => {
            m.hbp = 40;
            m.vbp = 6;
            vblank = rb_blank_lines(h, hz, 460, false).max(15);
            let pixels = u64::from(m.htotal()) * u64::from(h + vblank);
            m.pixel_hz = pixels * u64::from(hz) / if selector { 1001 } else { 1000 } * 1000;
        }
        3 => {
            let step = u32::from(options >> 2 & 7);
            let blank = match (selector, step) {
                (false, _) => 80 + 8 * step,
                (true, 0..=5) => 160 + 8 * step,
                (true, _) => 160 - 8 * (step - 5),
            };
            m.hbp = blank - m.hfp - m.hsync;
            let short = d.get(7).is_some_and(|byte| byte & 1 != 0);
            let extra = u32::from(options >> 5);
            let micros = if short { 300 + 20 * extra } else { 460 + 35 * extra };
            vblank = rb_blank_lines(h, hz, micros, true).max(15);
            m.vbp = if d[0] & 8 == 0 { 6 } else { (vblank / 2).min(vblank - 9) };
            // Raise refresh by 350 ppm, then ceil to the next kHz.
            let pixels = u64::from(m.htotal()) * u64::from(h + vblank);
            m.pixel_hz = (pixels * u64::from(hz) * 100_035).div_ceil(100_000_000) * 1000;
        }
        _ => return None,
    }
    m.vfp = vblank - m.vsync - m.vbp;
    Some(m)
}

/// Smallest blanking interval meeting the CVT time budget. V1 and v2
/// require strictly more than the minimum, v3 permits equality.
fn rb_blank_lines(height: u32, hz: u32, micros: u32, v3: bool) -> u32 {
    let blank = u64::from(micros) * u64::from(hz) * if v3 { 100_035 } else { 100_000 };
    let active = 100_000_000_000 - blank;
    let lines = blank * u64::from(height);
    if v3 { lines.div_ceil(active) as u32 } else { (lines / active + 1) as u32 }
}

fn cvt_reduced_blanking_v1(w: u32, h: u32, hz: u32) -> DisplayMode {
    let vsync = match () {
        _ if w * 3 == h * 4 => 4,
        _ if w * 9 == h * 16 => 5,
        _ if w * 10 == h * 16 => 6,
        _ if w * 4 == h * 5 || w * 9 == h * 15 => 7,
        _ => 10,
    };
    let blank = rb_blank_lines(h, hz, 460, false).max(3 + vsync + 6);
    let pixels = u64::from(w + 160) * u64::from(h + blank) * u64::from(hz);
    DisplayMode {
        pixel_hz: pixels / 250_000 * 250_000, hactive: w, hfp: 48, hsync: 32, hbp: 80,
        vactive: h, vfp: 3, vsync, vbp: blank - 3 - vsync, hsync_high: true, ..DisplayMode::EMPTY
    }
}

fn established_timings(e: &mut ParsedEdid, bits: &[u8]) {
    // E-EDID Established Timings I, II and the manufacturer timing, in
    // transmission order. Bit 4 in byte 0x24 is the interlaced XGA mode.
    let timings = [
        (720, 400, 70), (720, 400, 88), (640, 480, 60), (640, 480, 67),
        (640, 480, 72), (640, 480, 75), (800, 600, 56), (800, 600, 60),
        (800, 600, 72), (800, 600, 75), (832, 624, 75), (1024, 768, 87),
        (1024, 768, 60), (1024, 768, 70), (1024, 768, 75), (1280, 1024, 75), (1152, 870, 75),
    ];
    for (i, (w, h, hz)) in timings.into_iter().enumerate() {
        if bits[i / 8] & (0x80 >> (i % 8)) == 0 || hz == 87 { continue; }
        e.push_mode(pc_timing(w, h, hz), ModeInfo::new(ModeSource::EstablishedTiming));
    }
}

fn standard_timings(e: &mut ParsedEdid, data: &[u8]) {
    for &[a, b] in data.as_chunks::<2>().0 {
        if a == 0 || a == 1 || (a, b) == (0x20, 0x20) { continue; }
        let w = (u32::from(a) + 31) * 8;
        let h = match b >> 6 {
            0 if e.version < (1, 3) => w,
            0 => w * 10 / 16,
            1 => w * 3 / 4,
            2 => w * 4 / 5,
            _ => w * 9 / 16,
        };
        let hz = u32::from(b & 63) + 60;
        e.push_mode(pc_timing(w, h, hz), ModeInfo::new(ModeSource::StandardTiming));
    }
}

/// Established rasters and common DMT modes. Other standard timings
/// specify only a size and rate, so derive the porches with CVT-RB.
fn pc_timing(w: u32, h: u32, hz: u32) -> DisplayMode {
    let (khz, [hfp, hsync, hbp], [vfp, vsync, vbp], hsync_high, vsync_high) = match (w, h, hz) {
        (720, 400, 70) => (28_322, [18, 108, 54], [12, 2, 35], false, true),
        (720, 400, 88) => (35_500, [18, 108, 54], [12, 2, 35], false, true),
        (640, 480, 60) => (25_175, [16, 96, 48], [10, 2, 33], false, false),
        (640, 480, 67) => (30_240, [64, 64, 96], [3, 3, 39], false, false),
        (640, 480, 72) => (31_500, [24, 40, 128], [9, 3, 28], false, false),
        (640, 480, 75) => (31_500, [16, 64, 120], [1, 3, 16], false, false),
        (800, 600, 56) => (36_000, [24, 72, 128], [1, 2, 22], true, true),
        (800, 600, 60) => (40_000, [40, 128, 88], [1, 4, 23], true, true),
        (800, 600, 72) => (50_000, [56, 120, 64], [37, 6, 23], true, true),
        (800, 600, 75) => (49_500, [16, 80, 160], [1, 3, 21], true, true),
        (832, 624, 75) => (57_284, [32, 64, 224], [1, 3, 39], false, false),
        (1024, 768, 60) => (65_000, [24, 136, 160], [3, 6, 29], false, false),
        (1024, 768, 70) => (75_000, [24, 136, 144], [3, 6, 29], false, false),
        (1024, 768, 75) => (78_750, [16, 96, 176], [1, 3, 28], true, true),
        (1152, 870, 75) => (100_000, [32, 128, 144], [3, 3, 39], false, false),
        (1280, 720, 60) => (74_250, [110, 40, 220], [5, 5, 20], true, true),
        (1280, 800, 60) => (83_500, [72, 128, 200], [3, 6, 22], false, true),
        (1280, 1024, 60) => (108_000, [48, 112, 248], [1, 3, 38], true, true),
        (1280, 1024, 75) => (135_000, [16, 144, 248], [1, 3, 38], true, true),
        (1440, 900, 60) => (106_500, [80, 152, 232], [3, 6, 25], false, true),
        (1600, 900, 60) => (108_000, [24, 80, 96], [1, 3, 96], true, true),
        (1680, 1050, 60) => (146_250, [104, 176, 280], [3, 6, 30], false, true),
        (1920, 1080, 60 | 120) => (2_475 * u64::from(hz), [88, 44, 148], [4, 5, 36], true, true),
        _ => return cvt_reduced_blanking_v1(w, h, hz),
    };
    DisplayMode {
        pixel_hz: khz * 1000, hactive: w, hfp, hsync, hbp, vactive: h, vfp, vsync, vbp, hsync_high, vsync_high,
        ..DisplayMode::EMPTY
    }
}

/// Progressive CTA-861 timings. Aspect-ratio aliases share a raster but
/// retain their signalled VIC for the AVI InfoFrame. The HD and UHD groups
/// have integer frame rates, so derive the clock from their totals.
pub fn cta861_vic_mode(code: u8) -> Option<DisplayMode> {
    let (width, height, rate, hfp, hbp, vbp) = match code {
        1 | 2 | 3 | 17 | 18 | 42 | 43 | 48 | 49 | 52 | 53 | 56 | 57 => {
            let mut mode = match code {
                1 => pc_timing(640, 480, 60),
                2 | 3 | 48 | 49 | 56 | 57 => DisplayMode {
                    pixel_hz: 27_000_000, hactive: 720, hfp: 16, hsync: 62, hbp: 60,
                    vactive: 480, vfp: 9, vsync: 6, vbp: 30, ..DisplayMode::EMPTY
                },
                _ => DisplayMode {
                    pixel_hz: 27_000_000, hactive: 720, hfp: 12, hsync: 64, hbp: 68,
                    vactive: 576, vfp: 5, vsync: 5, vbp: 39, ..DisplayMode::EMPTY
                },
            };
            mode.vic = code;
            mode.pixel_hz *= match code { 42..=49 => 2, 52..=57 => 4, _ => 1 };
            return Some(mode);
        }
        4 | 19 | 41 | 47 | 60..=62 | 65..=71 | 108 | 109 => {
            let (hz, front) = match code {
                60 | 65 => (24, 1760),
                61 | 66 => (25, 2420),
                62 | 67 => (30, 1760),
                108 | 109 => (48, 960),
                19 | 68 => (50, 440),
                4 | 69 => (60, 110),
                41 | 70 => (100, 440),
                _ => (120, 110),
            };
            (1280, 720, hz, front, 220, 20)
        }
        16 | 31..=34 | 63 | 64 | 72..=78 | 111 | 112 => {
            let (hz, front) = match code {
                32 | 72 => (24, 638),
                33 | 73 => (25, 528),
                34 | 74 => (30, 88),
                111 | 112 => (48, 638),
                31 | 75 => (50, 528),
                16 | 76 => (60, 88),
                64 | 77 => (100, 528),
                _ => (120, 88),
            };
            (1920, 1080, hz, front, 148, 36)
        }
        79 => (1680, 720, 24, 1360, 220, 20),
        80 => (1680, 720, 25, 1228, 220, 20),
        81 => (1680, 720, 30, 700, 220, 20),
        110 => (1680, 720, 48, 810, 220, 20),
        82 => (1680, 720, 50, 260, 220, 20),
        83 => (1680, 720, 60, 260, 220, 20),
        84 => (1680, 720, 100, 60, 220, 95),
        85 => (1680, 720, 120, 60, 220, 95),
        86 => (2560, 1080, 24, 998, 148, 11),
        87 => (2560, 1080, 25, 448, 148, 36),
        88 => (2560, 1080, 30, 768, 148, 36),
        113 => (2560, 1080, 48, 998, 148, 11),
        89 => (2560, 1080, 50, 548, 148, 36),
        90 => (2560, 1080, 60, 248, 148, 11),
        91 => (2560, 1080, 100, 218, 148, 161),
        92 => (2560, 1080, 120, 548, 148, 161),
        93 | 103 => (3840, 2160, 24, 1276, 296, 72),
        94 | 104 => (3840, 2160, 25, 1056, 296, 72),
        95 | 105 => (3840, 2160, 30, 176, 296, 72),
        114 | 116 => (3840, 2160, 48, 1276, 296, 72),
        96 | 106 => (3840, 2160, 50, 1056, 296, 72),
        97 | 107 => (3840, 2160, 60, 176, 296, 72),
        117 | 119 => (3840, 2160, 100, 1056, 296, 72),
        118 | 120 => (3840, 2160, 120, 176, 296, 72),
        98 => (4096, 2160, 24, 1020, 296, 72),
        99 => (4096, 2160, 25, 968, 128, 72),
        100 => (4096, 2160, 30, 88, 128, 72),
        115 => (4096, 2160, 48, 1020, 296, 72),
        101 => (4096, 2160, 50, 968, 128, 72),
        102 => (4096, 2160, 60, 88, 128, 72),
        218 => (4096, 2160, 100, 800, 296, 72),
        219 => (4096, 2160, 120, 88, 128, 72),
        121 => (5120, 2160, 24, 1996, 296, 22),
        122 => (5120, 2160, 25, 1696, 296, 22),
        123 => (5120, 2160, 30, 664, 128, 22),
        124 => (5120, 2160, 48, 746, 296, 297),
        125 => (5120, 2160, 50, 1096, 296, 72),
        126 => (5120, 2160, 60, 164, 128, 72),
        127 => (5120, 2160, 100, 1096, 296, 72),
        193 => (5120, 2160, 120, 164, 128, 72),
        194..=217 => {
            let hz = [24, 25, 30, 48, 50, 60, 100, 120][usize::from((code - 194) % 8)];
            if code < 210 {
                let (front, back) = match hz {
                    24 | 48 => (2552, 144),
                    25 | 50 => (2352, 44),
                    30 | 60 => (552, 44),
                    100 => (2112, 144),
                    _ => (352, 144),
                };
                (7680, 4320, hz, front, 592, back)
            } else {
                let (front, back, vertical) = match hz {
                    24 | 48 => (1492, 592, 594),
                    25 | 50 => (2492, 592, 44),
                    100 => (2192, 592, 144),
                    _ => (288, 296, 144),
                };
                (10240, 4320, hz, front, back, vertical)
            }
        }
        _ => return None,
    };
    let (hsync, vfp, vsync) = match height {
        720 => (40, 5, 5),
        1080 => (44, 4, 5),
        2160 => (88, 8, 10),
        _ => (176, 16, 20),
    };
    let mut m = DisplayMode {
        hactive: width, hfp, hsync, hbp, vactive: height, vfp, vsync, vbp,
        hsync_high: true, vsync_high: true, vic: code, ..DisplayMode::EMPTY
    };
    m.pixel_hz = u64::from(m.htotal()) * u64::from(m.vtotal()) * rate;
    Some(m)
}

/// Test vectors shared with the display drivers' host tests: well-formed EDID blocks built
/// from fields, with their checksums.
#[cfg(test)]
pub mod test_vectors {
    use super::EDID_HEADER;

    pub fn seal(b: &mut [u8; 128]) {
        let s = b[..127].iter().fold(0u8, |s, &x| s.wrapping_add(x));
        b[127] = 0u8.wrapping_sub(s);
    }

    /// An 18-byte DTD from its fields (10 kHz clock units).
    pub fn dtd(pclk_10khz: u16, h: [u32; 4], v: [u32; 4], mm: (u16, u16), flags: u8) -> [u8; 18] {
        let (hblank, vblank) = (h[1] + h[2] + h[3], v[1] + v[2] + v[3]);
        let mut d = [0u8; 18];
        d[..2].copy_from_slice(&pclk_10khz.to_le_bytes());
        d[2] = h[0] as u8;
        d[3] = hblank as u8;
        d[4] = ((h[0] >> 8) << 4 | (hblank >> 8)) as u8;
        d[5] = v[0] as u8;
        d[6] = vblank as u8;
        d[7] = ((v[0] >> 8) << 4 | (vblank >> 8)) as u8;
        d[8] = h[1] as u8;
        d[9] = h[2] as u8;
        d[10] = ((v[1] & 0xf) << 4 | (v[2] & 0xf)) as u8;
        d[11] = ((h[1] >> 8) << 6 | (h[2] >> 8) << 4 | (v[1] >> 4) << 2 | (v[2] >> 4)) as u8;
        d[12] = mm.0 as u8;
        d[13] = mm.1 as u8;
        d[14] = ((mm.0 >> 8) << 4 | (mm.1 >> 8)) as u8;
        d[17] = flags;
        d
    }

    /// A base block: manufacturer "MKP", product 0x1234, EDID 1.4 digital 10 bpc, `size_cm`,
    /// the preferred DTD, a name descriptor and an optional range-limits descriptor.
    pub fn base(preferred: [u8; 18], size_cm: (u8, u8), name: &[u8], range_hz: Option<(u8, u8)>, extensions: u8) -> [u8; 128] {
        let mut b = [0u8; 128];
        b[..8].copy_from_slice(&EDID_HEADER);
        let id: u16 = (13 << 10) | (11 << 5) | 16;
        b[8..10].copy_from_slice(&id.to_be_bytes());
        b[10..12].copy_from_slice(&0x1234u16.to_le_bytes());
        b[12..16].copy_from_slice(&0xC0FF_EE01u32.to_le_bytes());
        (b[18], b[19]) = (1, 4);
        b[20] = 0x80 | 3 << 4 | 5; // digital, 10 bpc, DisplayPort
        (b[21], b[22]) = size_cm;
        b[24] = 0x01 | 0x02; // continuous frequency, preferred timing is native
        b[0x36..0x48].copy_from_slice(&preferred);
        let mut name_d = [0u8, 0, 0, 0xFC, 0, b'\n', b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' ', b' '];
        let n = name.len().min(13);
        name_d[5..5 + n].copy_from_slice(&name[..n]);
        if n < 13 {
            name_d[5 + n] = b'\n';
        }
        b[0x48..0x5A].copy_from_slice(&name_d);
        if let Some((min, max)) = range_hz {
            b[0x5A..0x6C].copy_from_slice(&[0, 0, 0, 0xFD, 0, min, max, 30, 255, 120, 0x01, b'\n', b' ', b' ', b' ', b' ', b' ', b' ']);
        } else {
            b[0x5A..0x6C].copy_from_slice(&[0, 0, 0, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        }
        b[0x6C..0x7E].copy_from_slice(&[0, 0, 0, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        b[126] = extensions;
        seal(&mut b);
        b
    }

    /// The CEA 1080p60 DTD (148.5 MHz, +hsync +vsync), 527 x 296 mm.
    pub fn dtd_1080p60() -> [u8; 18] {
        dtd(14_850, [1920, 88, 44, 148], [1080, 4, 5, 36], (527, 296), 0x1E)
    }

    /// A single-block 1080p60 monitor ("MKP HDMI").
    pub fn edid_1080p60() -> [u8; 128] {
        base(dtd_1080p60(), (53, 30), b"MKP HDMI", None, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::test_vectors::*;
    use super::*;

    /// 3840x2160@60 (533.25 MHz CVT-RB) on 600 x 340 mm.
    fn dtd_4k60() -> [u8; 18] {
        dtd(53_325, [3840, 48, 32, 80], [2160, 3, 5, 54], (600, 340), 0x1E)
    }

    fn cta_4k144() -> [u8; 128] {
        let mut b = [0u8; 128];
        b[0] = EXT_CTA861;
        b[1] = 3;
        b[3] = 0x40 | 0x10; // basic audio, 4:2:2
        let mut p = 4;
        let mut put = |b: &mut [u8; 128], bytes: &[u8]| {
            b[p..p + bytes.len()].copy_from_slice(bytes);
            p += bytes.len();
        };
        // Video: VIC 97, VIC 16 (native), VIC 4.
        put(&mut b, &[2 << 5 | 3, 97, 0x80 | 16, 4]);
        // Audio: LPCM 2 ch 32/44.1/48 kHz 16/20/24 bit; AC-3 6 ch 48 kHz, 640 kbps.
        put(&mut b, &[1 << 5 | 6, 1 << 3 | 1, 0x07, 0x07, 2 << 3 | 5, 0x04, 80]);
        // Speaker allocation: FL/FR.
        put(&mut b, &[4 << 5 | 3, 0x01, 0, 0]);
        // HDMI Forum VSDB: 600 MHz TMDS, FRL rate 6, VRR 48..=144 Hz.
        put(&mut b, &[3 << 5 | 10, 0xD8, 0x5D, 0xC4, 1, 120, 0x80, 0x60, 0, 48, 144]);
        b[2] = p as u8;
        // One DTD after the collection: 1080p60.
        b[p..p + 18].copy_from_slice(&dtd_1080p60());
        seal(&mut b);
        b
    }

    #[test]
    fn edid_1_4_and_cta861_4k144_vrr_audio_sads_hidpi() {
        let base_b = base(dtd_4k60(), (60, 34), b"MKP 4K144", Some((48, 144)), 1);
        let e = parse_edid_blocks(&[base_b, cta_4k144()]).unwrap();
        assert_eq!((&e.manufacturer, e.product_code, e.serial_number, e.version), (b"MKP", 0x1234, 0xC0FF_EE01, (1, 4)), "identity");
        assert_eq!((e.digital, e.bpc), (true, 10), "video input");
        assert_eq!(e.name_str(), "MKP 4K144");
        let p = e.preferred_mode;
        assert_eq!((p.hactive, p.vactive, p.pixel_hz, p.preferred, p.hsync_high), (3840, 2160, 533_250_000, true, true), "preferred DTD");
        assert_eq!((p.htotal(), p.vtotal(), p.refresh_mhz()), (4000, 2222, 59_997));
        assert_eq!((e.width_mm, e.height_mm), (600, 340), "size from the DTD");
        assert_eq!(e.physical_dpi_milli(), Some(162_560), "3840 px over 600 mm");
        assert_eq!(e.recommended_scale_pct(), 150);
        assert_eq!(e.vrr, Some(VrrRange { min_hz: 48, max_hz: 144, source: VrrSource::HdmiForum }), "HDMI Forum VRR wins over range limits");
        assert_eq!((e.hdmi_20_max_tmds_mhz, e.hdmi_21_max_frl_rate), (600, 6));
        assert_eq!((e.basic_audio, e.speaker_allocation), (true, 0x01));
        assert_eq!(e.audio_sad_count, 2);
        assert_eq!(e.audio_sads[0], EdidAudioSad { format_code: 1, max_channels: 2, sample_rates_mask: 0x07, bit_depths_mask: 0x07 }, "LPCM");
        assert_eq!(e.audio_sads[1], EdidAudioSad { format_code: 2, max_channels: 6, sample_rates_mask: 0x04, bit_depths_mask: 0 }, "AC-3");
        let vics: [u8; 2] = [16, 4];
        for v in vics {
            let m = e.modes().iter().find(|m| m.vic == v).unwrap_or_else(|| panic!("VIC {v} listed"));
            assert_eq!(*m, DisplayMode { preferred: v == 16, ..cta861_vic_mode(v).unwrap() }, "VIC {v}");
        }
        assert_eq!(e.modes().iter().filter(|m| m.hactive == 1920 && m.vactive == 1080).count(), 1, "the CTA DTD for 1080p60 merges into VIC 16");
        assert_eq!(e.mode_count, 3, "4K DTD merged with VIC 97, VIC 16 (with its DTD), VIC 4");
        assert_eq!(e.modes()[0], DisplayMode { vic: 97, ..p });
        assert_eq!(e.mode_info[0].source, ModeSource::BaseDtd);

        // Without the CTA extension the range limits give the VRR range.
        let mut solo = base(dtd_4k60(), (60, 34), b"MKP 4K144", Some((48, 144)), 0);
        let e1 = parse_edid_blocks(&[solo]).unwrap();
        assert_eq!(e1.vrr, Some(VrrRange { min_hz: 48, max_hz: 144, source: VrrSource::RangeLimits }));
        // ... but only when the sink claims continuous frequency.
        solo[24] &= !1;
        seal(&mut solo);
        assert_eq!(parse_edid_blocks(&[solo]).unwrap().vrr, None);
        // The slice entry point reads the same thing from bytes.
        let mut raw = [0u8; 256];
        raw[..128].copy_from_slice(&base_b);
        raw[128..].copy_from_slice(&cta_4k144());
        assert_eq!(parse_edid_slice(&raw), Ok(e));
    }

    fn cta(blocks: &[(u8, &[u8])]) -> [u8; 128] {
        let mut b = [0; 128];
        b[0] = EXT_CTA861;
        b[1] = 3;
        let mut at = 4;
        for &(tag, data) in blocks {
            assert!(data.len() <= 31);
            b[at] = tag << 5 | data.len() as u8;
            b[at + 1..at + 1 + data.len()].copy_from_slice(data);
            at += data.len() + 1;
        }
        b[2] = at as u8;
        seal(&mut b);
        b
    }

    fn displayid(version: u8, blocks: &[(u8, u8, &[u8])]) -> [u8; 128] {
        let mut b = [0; 128];
        b[0] = EXT_DISPLAYID;
        b[1] = version;
        b[3] = 3;
        let mut at = 5;
        for &(tag, rev, data) in blocks {
            b[at..at + 3].copy_from_slice(&[tag, rev, data.len() as u8]);
            b[at + 3..at + 3 + data.len()].copy_from_slice(data);
            at += data.len() + 3;
        }
        b[2] = (at - 5) as u8;
        b[at] = checksum(&b[1..at]).wrapping_neg();
        seal(&mut b);
        b
    }

    fn detailed(clock: u32, w: u16, h: u16, hblank: u16, vblank: u16, flags: u8) -> [u8; 20] {
        let mut d = [0; 20];
        d[..3].copy_from_slice(&(clock - 1).to_le_bytes()[..3]);
        d[3] = flags;
        for (pair, n) in d[4..].chunks_exact_mut(2).zip([w, hblank, 8, 32, h, vblank, 3, 8]) {
            pair.copy_from_slice(&(n - 1).to_le_bytes());
        }
        d[9] |= 0x80;
        d
    }

    fn displayid_2_4k240() -> [u8; 128] {
        displayid(0x20, &[(0x22, 0, &detailed(2_090_438, 3840, 2160, 80, 62, 0x80))])
    }

    #[test]
    fn late_displayid_survives_a_full_catalog_and_merges_formula_duplicates() {
        let mut b = base(dtd(32_001, [3440, 8, 32, 120], [1440, 13, 8, 20], (795, 332), 0x1a),
            (80, 33), b"UW240   ", Some((48, 240)), 3);
        b[0x26..0x28].copy_from_slice(&[209, 0xc0]);
        seal(&mut b);
        let low: [u8; 127] = core::array::from_fn(|i| (i + 1) as u8);
        let high: [u8; 27] = core::array::from_fn(|i| (i + 193) as u8);
        let first = cta(&[(2, &low[..31]), (2, &low[31..62]), (2, &low[62..93]),
            (3, &[0xd8, 0x5d, 0xc4, 1, 120, 0xc8, 0x60, 0, 48, 240, 0x80, 0x64])]);
        let second = cta(&[(2, &low[93..124]), (2, &low[124..]), (2, &high)]);
        assert_eq!(parse_edid_blocks(&[b, first, second]).unwrap().mode_count, MAX_EDID_MODES);
        let fast = [
            detailed(1_399_310, 3440, 1440, 160, 179, 0),
            detailed(800_170, 3440, 1440, 160, 103, 0),
            detailed(659_030, 3440, 1440, 160, 85, 0),
            detailed(458_500, 3440, 1440, 160, 59, 0),
        ];
        let last = displayid(0x20, &[(0x22, 0, fast.as_flattened()), (0x2a, 0, &[2, 0x6f, 13, 0x9f, 5, 239])]);
        let blocks = [b, first, second, last];
        let e = parse_edid_slice(blocks.as_flattened()).unwrap();
        assert_eq!(e.display_name(), "UW240");
        assert_eq!(e.edid_fingerprint, edid_fingerprint(blocks.as_flattened()));
        assert_eq!((e.width_mm, e.height_mm, e.mode_count), (795, 332, MAX_EDID_MODES));
        assert_eq!((e.hdmi_20_max_tmds_mhz, e.hdmi_21_max_frl_rate), (600, 6));
        assert!(e.hdmi_scdc_present && e.hdmi_rr_capable && e.hdmi_lte_340mcsc_scramble && e.hdmi_dsc_1p2);
        assert_eq!((e.hdmi_dsc_max_frl_rate, e.hdmi_dsc_max_slices), (6, 4));
        assert_eq!(e.vrr.unwrap(), VrrRange { min_hz: 48, max_hz: 240, source: VrrSource::HdmiForum });
        let mut out = [DisplayMode::EMPTY; 6];
        let n = e.filtered_modes(ModeFilter::default(), |m| m.hactive == 3440, &mut out);
        assert_eq!(n, 5);
        assert_eq!(out.map(|m| m.refresh_hz_rounded()), [240, 144, 120, 85, 60, 0]);
        assert_eq!(out[0].pixel_hz, 1_399_310_000);
        assert_eq!(out[3].refresh_mhz(), 84_964);
        assert_eq!(out[3].refresh_hz_f64(), 84.964);
        assert_eq!(out[4], e.preferred_mode);
        assert_eq!(match_display_mode(&out[..n], 3440, 1440, Some(85)), Some(out[3]));
        assert_eq!(match_display_mode(&out[..n], 3440, 1440, None), Some(out[0]));
        assert_eq!(match_display_mode(&out[..n], 3440, 1440, Some(90)), None);
        let output = crate::display_layout::OutputDescriptor::from_edid(Default::default(), crate::display_layout::ConnectorKind::Hdmi, &e, 0);
        assert_eq!(output.preferred_mode().unwrap().refresh_mhz, out[0].refresh_mhz());
        assert_eq!(output.modes().iter().filter(|m| m.width == 3440).count(), 5);
        assert!(core::mem::size_of::<ParsedEdid>() <= 4096);
    }

    #[test]
    fn displayid_type_x_and_cta_encapsulation_share_cvt_rounding() {
        let b = base([0; 18], (0, 0), b"", None, 1);
        for (flags, clock) in [(2, 1_367_731_000), (0x12, 1_366_364_000), (3, 1_368_210_000)] {
            let d = [flags, 0x6f, 13, 0x9f, 5, 239];
            let section = displayid(0x20, &[(0x2a, 0, &d)]);
            let direct = cta(&[(7, &[0x2a, 0, flags, 0x6f, 13, 0x9f, 5, 239])]);
            let m = parse_edid_blocks(&[b, section]).unwrap().modes[0];
            assert_eq!(m, parse_edid_blocks(&[b, direct]).unwrap().modes[0]);
            assert_eq!((m.htotal(), m.vtotal(), m.pixel_hz), (3520, 1619, clock));
            assert_eq!((m.hfp, m.hsync, m.hbp, m.vfp, m.vsync, m.vbp), (8, 32, 40, 165, 8, 6));
            assert!(m.hsync_high && !m.vsync_high);
        }
        // Extra bytes carry refresh bits, horizontal steps, additional
        // blanking time and the short minimum.
        let ext = displayid(0x20, &[(0x2a, 0x11, &[0x1b, 0x6f, 13, 0x9f, 5, 239, 0]),
            (0x2a, 0x21, &[0x1b, 0x6f, 13, 0x9f, 5, 43, 1 | (7 << 2) | (1 << 5), 1])]);
        let e = parse_edid_blocks(&[b, ext]).unwrap();
        let m = e.modes[0];
        assert_eq!((m.htotal(), m.vtotal(), m.pixel_hz, m.vbp), (3600, 1619, 1_399_306_000, 89));
        assert_eq!((e.modes[1].htotal(), e.modes[1].vtotal(), e.modes[1].refresh_hz_rounded()), (3584, 1593, 300));
    }

    #[test]
    fn hdmi_override_extends_a_one_extension_base_and_keeps_encoding_limits() {
        use crate::display_layout::{ConnectorKind, OutputDescriptor, OutputId};
        let b = base(dtd_1080p60(), (0, 0), b"", None, 1);
        let forum = [0x79, 0, 0, 1, 120, 0x88, 0x60, 0, 0x40 | 48, 44, 0x80, 0x65];
        let first = cta(&[(7, &[0x78, 4]), (7, &forum), (7, &[0x0e, 97]),
            (7, &[0x05, 0x20, 0]), (7, &[0x06, 0x0c, 1, 115])]);
        let second = displayid_2_4k240();
        let third = displayid(0x20, &[(0x22, 2, &detailed(1_045_219, 3840, 2160, 80, 62, 0x80))]);
        let last = cta(&[(2, &[0, 16]), (2, &[4, 63]), (7, &[0x0f, 0b110])]);
        let mut blocks = [b, first, second, third, last, [0xff; 128]];
        assert_eq!(edid_total_blocks(&b, None), 2);
        assert_eq!(edid_total_blocks(&b, Some(&first)), 5);
        assert_eq!(edid_total_blocks(&b, Some(&cta(&[(7, &[0x78, 3])]))), 4);
        assert_eq!(edid_total_blocks(&b, Some(&cta(&[(7, &[0x78, 255])]))), MAX_EDID_BLOCKS);
        assert_eq!(parse_edid_slice(blocks[..4].as_flattened()), Err(EdidError::TooShort));
        let e = parse_edid_slice(blocks.as_flattened()).unwrap();
        assert_eq!(e, parse_edid_blocks(&blocks[..5]).unwrap());
        assert_eq!(e.edid_fingerprint, edid_fingerprint(blocks[..5].as_flattened()));
        assert_eq!(e.name_str(), "");
        assert_eq!(e.display_name(), "MKP 1234");
        assert_eq!((e.hdmi_20_max_tmds_mhz, e.hdmi_21_max_frl_rate), (600, 6));
        assert!(e.hdmi_scdc_present && e.hdmi_lte_340mcsc_scramble && !e.hdmi_rr_capable);
        assert_eq!((e.hdmi_dsc_1p2, e.hdmi_dsc_max_frl_rate, e.hdmi_dsc_max_slices), (true, 6, 5));
        assert_eq!((e.supports_bt2020, e.hdr_eotf_mask, e.hdr_max_luminance), (true, 12, 115));
        assert_eq!(e.vrr.unwrap().max_hz, 300);
        for (m, info) in e.modes_with_info() {
            assert_eq!(info.ycbcr420_also, matches!(m.vic, 16 | 4));
            assert_eq!(info.ycbcr420_only, m.hactive == 3840 && m.refresh_hz_rounded() != 240);
            if info.ycbcr420_only { assert!(!m.preferred); }
        }
        let mut out = [DisplayMode::EMPTY; 8];
        let n = e.filtered_modes(ModeFilter::default(), |_| true, &mut out);
        assert_eq!(n, 4);
        assert_eq!((out[0].hactive, out[0].refresh_hz_rounded()), (3840, 240));
        assert_eq!(e.filtered_modes(ModeFilter { allow_ycbcr420_only: true, ..Default::default() }, |_| true, &mut out), 6);
        let output = OutputDescriptor::from_edid(OutputId::default(), ConnectorKind::Hdmi, &e, 0);
        assert_eq!(output.fingerprint, e.edid_fingerprint);
        assert_eq!((output.manufacturer_id, output.scdc_present, output.name_str()), (*b"MKP", true, "MKP 1234"));
        assert_eq!(output.modes().len(), n);
        assert_eq!(output.find_mode(crate::display_layout::OutputMode::new(3840, 2160, 0)).unwrap().refresh_mhz, 239_998);
        blocks[4][3] ^= 1;
        assert_eq!(parse_edid_slice(blocks.as_flattened()), Err(EdidError::BadChecksum { block: 4 }));
        let compact = cta(&[(7, &[0x79, 1, 120, 0x88, 0x60, 0, 0x40 | 48, 44, 0x80, 0x65])]);
        let caps = parse_edid_blocks(&[b, compact]).unwrap();
        assert_eq!((caps.hdmi_dsc_max_frl_rate, caps.vrr), (6, e.vrr));
    }

    #[test]
    fn displayid_type_i_clocks_and_base_pc_timings() {
        let mut b = base([0; 18], (0, 0), b"DP", None, 1);
        b[0x23..0x26].fill(0xff);
        b[0x26..0x36].copy_from_slice(&[1, 1, 0, 0, 0x20, 0x20, 209, 0xc0, 179, 0, 129, 0x80, 97, 0x40, 113, 0x0f]);
        seal(&mut b);
        let timings = [
            detailed(94_026, 2560, 1440, 80, 44, 0x80),
            detailed(64_643, 2560, 1440, 80, 44, 0),
            detailed(23_507, 2560, 1440, 80, 44, 0),
        ];
        let ext = displayid(0x13, &[(3, 0, timings.as_flattened())]);
        let e = parse_edid_blocks(&[b, ext]).unwrap();
        assert_eq!(e.mode_count, 3 + 16 + 4, "1024x768@60 merges with an established mode");
        assert_eq!(e.modes_with_info().filter(|(_, i)| i.source == ModeSource::StandardTiming).count(), 5);
        assert!(e.modes().iter().all(|m| !m.interlaced));
        let p = e.preferred_mode;
        assert_eq!((p.pixel_hz, p.refresh_mhz(), p.refresh_hz_rounded(), p.frame_period_ns()), (940_260_000, 239_999, 240, 4_166_684));
        assert_eq!((e.modes[1].refresh_mhz(), e.modes[2].refresh_mhz()), (165_000, 60_001));
        assert_eq!(match_display_mode(e.modes(), 1920, 1080, Some(60)).unwrap().pixel_hz, 148_500_000);
        assert_eq!(match_display_mode(e.modes(), 1680, 1050, None).unwrap().pixel_hz, 146_250_000);
        assert_eq!(match_display_mode(e.modes(), 1280, 1024, None).unwrap().pixel_hz, 135_000_000);
        assert_eq!(match_display_mode(e.modes(), 1152, 720, None).unwrap().htotal(), 1312);
        b[19] = 2;
        seal(&mut b);
        let old = parse_edid_blocks(&[b]).unwrap();
        assert!(match_display_mode(old.modes(), 1680, 1680, None).is_some());
    }

    #[test]
    fn hdmi_bandwidth_framebuffer_and_driver_limits_select_a_sorted_prefix() {
        let b = base(dtd_1080p60(), (0, 0), b"HDMI", None, 1);
        let e = parse_edid_blocks(&[b, cta(&[(2, &[16, 63, 4, 97, 118])])]).unwrap();
        let mut out = [DisplayMode::EMPTY; 5];
        let limited = ModeFilter {
            max_hactive: 1920, max_vactive: 1080, max_pixel_hz: 297_000_000,
            max_fb_bytes: 8 * 1024 * 1024, ..Default::default()
        };
        assert_eq!(e.filtered_modes(limited, |_| true, &mut out), 3);
        assert_eq!(out.map(|m| m.vic), [63, 16, 4, 0, 0]);
        assert_eq!(out.map(|m| m.pixel_hz), [297_000_000, 148_500_000, 74_250_000, 0, 0]);
        assert_eq!(e.filtered_modes(ModeFilter { max_fb_bytes: 1920 * 1080 * 4 - 1, ..limited }, |_| true, &mut out), 1);
        assert_eq!(out[0].vic, 4);
        let hdmi = ModeFilter { max_pixel_hz: 1_188_000_000, ..Default::default() };
        assert_eq!(e.filtered_modes(hdmi, |_| true, &mut out[..2]), 2);
        assert_eq!((out[0].vic, out[1].vic), (118, 97));
        assert_eq!(e.filtered_modes(hdmi, |m| m.refresh_hz_rounded() <= 60, &mut out), 3);
        assert_eq!((out[0].vic, out[1].vic, out[2].vic), (97, 16, 4));
        assert_eq!(e.filtered_modes(hdmi, |_| true, &mut []), 0);
    }

    #[test]
    fn cta_extended_timing_aliases_and_large_clocks() {
        for code in (60..=127).chain(193..=219) {
            let m = cta861_vic_mode(code).unwrap();
            assert_eq!(m.vic, code);
            assert!(matches!(m.refresh_hz_rounded(), 24 | 25 | 30 | 48 | 50 | 60 | 100 | 120));
            assert!(m.hsync_high && m.vsync_high && !m.interlaced);
        }
        for (code, w, h, hz, khz) in [
            (41, 1280, 720, 100, 148_500), (47, 1280, 720, 120, 148_500),
            (85, 1680, 720, 120, 198_000), (90, 2560, 1080, 60, 198_000),
            (91, 2560, 1080, 100, 371_250), (92, 2560, 1080, 120, 495_000),
            (116, 3840, 2160, 48, 594_000), (119, 3840, 2160, 100, 1_188_000),
            (126, 5120, 2160, 60, 742_500), (193, 5120, 2160, 120, 1_485_000),
            (201, 7680, 4320, 120, 4_752_000), (217, 10240, 4320, 120, 5_940_000),
            (219, 4096, 2160, 120, 1_188_000),
        ] {
            let m = cta861_vic_mode(code).unwrap();
            assert_eq!((m.hactive, m.vactive, m.refresh_mhz(), m.pixel_hz), (w, h, hz * 1000, khz * 1000));
        }
        let b = base([0; 18], (0, 0), b"", None, 1);
        let mut vii = [0; 22];
        vii[..2].copy_from_slice(&[0x22, 2]);
        vii[2..].copy_from_slice(&detailed(1_399_310, 3440, 1440, 160, 179, 0x80));
        let ext = cta(&[(7, &[0x0f]), (7, &vii), (7, &[0x0e, 97]), (2, &[107, 193])]);
        let e = parse_edid_blocks(&[b, ext]).unwrap();
        assert_eq!(e.mode_count, 3);
        assert!(!e.modes[0].preferred && e.mode_info[0].ycbcr420_only);
        assert_eq!(e.modes[0].pixel_hz, 1_399_310_000);
        assert!(e.mode_info[1].ycbcr420_also && !e.mode_info[1].ycbcr420_only);
        assert_eq!(e.modes[1].vic, 107);
        assert!(e.mode_info[2].ycbcr420_also);
        assert_eq!(e.modes[2].vic, 193);
    }

    #[test]
    fn closest_fractional_rate_and_empty_timing() {
        let mode = |mhz: u64| DisplayMode { hactive: 1000, vactive: 1000, pixel_hz: mhz * 1000, ..DisplayMode::EMPTY };
        for (mhz, hz) in [(59_940, 60), (60_020, 60), (84_964, 85), (119_880, 120), (144_050, 144), (239_960, 240), (240_084, 240)] {
            let m = mode(mhz);
            assert_eq!(m.refresh_hz_rounded(), hz);
            assert_eq!(match_display_mode(&[m], 1000, 1000, Some(hz)), Some(m));
        }
        let choices = [mode(60_020), mode(59_940), mode(84_964), mode(84_001)];
        assert_eq!(match_display_mode(&choices, 1000, 1000, Some(60)), Some(choices[0]));
        assert_eq!(match_display_mode(&choices, 1000, 1000, Some(84)), Some(choices[3]));
        assert_eq!(match_display_mode(&choices, 1000, 1000, Some(85)), Some(choices[2]));
        assert_eq!(match_display_mode(&choices, 1920, 1080, None), None);
        assert_eq!(DisplayMode::EMPTY.frame_period_ns(), 16_666_667);
    }

    #[test]
    fn invalid_inner_checksums_and_record_lengths_never_leak_timings() {
        let b = base(dtd_1080p60(), (0, 0), b"", None, 1);
        let mut bad = displayid_2_4k240();
        bad[28] ^= 0x80;
        seal(&mut bad);
        let mut overrun = displayid_2_4k240();
        overrun[2] = 122;
        seal(&mut overrun);
        let bad_blank = detailed(1_399_310, 3440, 1440, 24, 179, 0);
        for ext in [bad, overrun, displayid(0x20, &[(0x22, 0, &bad_blank)]),
            displayid(0x20, &[(0x22, 0, &[0; 19]), (0x2a, 0, &[3; 5])]),
            cta(&[(7, &[0x79]), (7, &[0x06]), (7, &[0x22, 0]), (7, &[0x2a, 0, 3])])] {
            let e = parse_edid_blocks(&[b, ext]).unwrap();
            assert_eq!(e.mode_count, 1);
            assert_eq!(e.modes[0].pixel_hz, 148_500_000);
        }
    }

    #[test]
    fn edid_displayid_2_0_high_pclk_and_malformed_rejection() {
        // A DisplayID-only sink: its base block has no DTD and no size.
        let mut b0 = base(dtd_1080p60(), (0, 0), b"MKP 240", None, 1);
        b0[0x36..0x48].copy_from_slice(&[0, 0, 0, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        seal(&mut b0);
        let e = parse_edid_blocks(&[b0, displayid_2_4k240()]).unwrap();
        let p = e.preferred_mode;
        assert_eq!((p.hactive, p.vactive, p.pixel_hz), (3840, 2160, 2_090_438_000), "a clock above the DTD's 655.35 MHz");
        assert_eq!((p.htotal(), p.vtotal(), p.hbp, p.vbp, p.hsync_high, p.vsync_high), (3920, 2222, 40, 51, true, false));
        assert_eq!(p.refresh_mhz(), 239_998);
        assert!(p.preferred);
        assert_eq!((e.width_mm, e.physical_dpi_milli(), e.recommended_scale_pct()), (0, None, 100), "0 x 0 mm: no DPI, no division by zero");

        // Malformed input.
        let good = edid_1080p60();
        let mut bad = good;
        bad[1] = 0;
        assert_eq!(parse_edid_blocks(&[bad]), Err(EdidError::BadHeader));
        bad = good;
        bad[40] ^= 1;
        assert_eq!(parse_edid_blocks(&[bad]), Err(EdidError::BadChecksum { block: 0 }));
        let mut ext = displayid_2_4k240();
        ext[30] ^= 1;
        assert_eq!(parse_edid_blocks(&[b0, ext]), Err(EdidError::BadChecksum { block: 1 }));
        assert_eq!(parse_edid_blocks(&[]), Err(EdidError::TooShort));
        assert_eq!(parse_edid_slice(&good[..100]), Err(EdidError::TooShort));
        assert_eq!(parse_edid_slice(&b0), Err(EdidError::TooShort), "an announced extension is missing");
        assert_eq!(parse_edid_blocks(&[b0]), Err(EdidError::NoModes), "no DTD and no extension");

        // A CTA data block whose length runs past the DTD offset is skipped, not read.
        let mut cta = [0u8; 128];
        cta[0] = EXT_CTA861;
        cta[1] = 3;
        cta[2] = 8; // the collection ends at byte 8...
        cta[4..8].copy_from_slice(&[1 << 5 | 6, 1 << 3 | 1, 0x07, 0x07]); // ...but this SAD block claims 6 bytes
        seal(&mut cta);
        let mut b1 = good;
        b1[126] = 1;
        seal(&mut b1);
        let e = parse_edid_blocks(&[b1, cta]).unwrap();
        assert_eq!((e.audio_sad_count, e.mode_count), (0, 1), "truncated block ignored, base mode kept");
        // A DTD offset outside 4..=127 skips the collection and the DTDs.
        cta[2] = 200;
        seal(&mut cta);
        assert_eq!(parse_edid_blocks(&[b1, cta]).unwrap().mode_count, 1);
    }
}
