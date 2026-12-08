//! EDID 1.3/1.4 with CTA-861 (rev 1-3) and DisplayID 1.3/2.0 extensions, parsed into one
//! allocation-free [`ParsedEdid`]: the preferred timing, up to [`MAX_EDID_MODES`] modes, the VRR
//! range, the CTA audio descriptors and speaker allocation, the physical size and an integer
//! HiDPI scale. Shared by every display engine (NVIDIA, RK3399, later AMD and Intel).
//!
//! Integer only, and bound-checked everywhere: a malformed block is refused by its header or
//! checksum, and a CTA data block or DisplayID block that runs past its section is skipped,
//! never read out of bounds. Standard and established timings (bytes 0x23..0x35) are not
//! listed: they need GTF/CVT/DMT formulas, and every sink also describes its modes in DTDs or
//! CTA video data blocks.
#![forbid(unsafe_code)]

pub const MAX_EDID_BLOCKS: usize = 4;
pub const MAX_EDID_MODES: usize = 32;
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
            (self.pixel_hz * 1000 / t) as u32
        }
    }
    /// The same raster and clock (flags `vic` and `preferred` aside).
    pub const fn same_timing(&self, o: &DisplayMode) -> bool {
        self.pixel_hz == o.pixel_hz && self.hactive == o.hactive && self.hfp == o.hfp && self.hsync == o.hsync && self.hbp == o.hbp
            && self.vactive == o.vactive && self.vfp == o.vfp && self.vsync == o.vsync && self.vbp == o.vbp
            && self.hsync_high == o.hsync_high && self.vsync_high == o.vsync_high && self.interlaced == o.interlaced
    }
    const EMPTY: DisplayMode = DisplayMode { pixel_hz: 0, hactive: 0, hfp: 0, hsync: 0, hbp: 0, vactive: 0, vfp: 0, vsync: 0, vbp: 0, hsync_high: false, vsync_high: false, interlaced: false, vic: 0, preferred: false };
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
    pub mode_count: usize,
    pub vrr: Option<VrrRange>,
    pub hdmi_20_max_tmds_mhz: u16,
    pub hdmi_21_max_frl_rate: u8,
    pub basic_audio: bool,
    pub speaker_allocation: u8,
    pub audio_sads: [EdidAudioSad; MAX_EDID_SADS],
    pub audio_sad_count: usize,
}

impl ParsedEdid {
    const EMPTY: ParsedEdid = ParsedEdid {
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
        mode_count: 0,
        vrr: None,
        hdmi_20_max_tmds_mhz: 0,
        hdmi_21_max_frl_rate: 0,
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

    pub fn modes(&self) -> &[DisplayMode] {
        &self.modes[..self.mode_count.min(MAX_EDID_MODES)]
    }

    /// Adds a mode unless the list already has its timing (then a VIC or preferred flag is
    /// merged in) or is full.
    fn push_mode(&mut self, m: DisplayMode) {
        if m.pixel_hz == 0 || m.hactive == 0 || m.vactive == 0 {
            return;
        }
        let n = self.mode_count;
        if let Some(have) = self.modes[..n].iter_mut().find(|h| h.same_timing(&m)) {
            if have.vic == 0 {
                have.vic = m.vic;
            }
            have.preferred |= m.preferred;
            return;
        }
        if n < MAX_EDID_MODES {
            self.modes[n] = m;
            self.mode_count = n + 1;
        }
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

const fn block_sum_ok(b: &[u8; 128]) -> bool {
    let mut s = 0u8;
    let mut i = 0;
    while i < 128 {
        s = s.wrapping_add(b[i]);
        i += 1;
    }
    s == 0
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
        hbp: hblank.saturating_sub(hfp + hsync),
        vactive,
        vfp,
        vsync,
        vbp: vblank.saturating_sub(vfp + vsync),
        hsync_high: digital_sep && flags & 0x02 != 0,
        vsync_high: digital_sep && flags & 0x04 != 0,
        interlaced: flags & 0x80 != 0,
        vic: 0,
        preferred: false,
    };
    Some((m, w_mm, h_mm))
}

/// Parses 1..=MAX_EDID_BLOCKS 128-byte EDID blocks (base + CTA-861 + DisplayID extensions).
/// Blocks beyond the base block's extension count are ignored.
pub fn parse_edid_blocks(blocks: &[[u8; 128]]) -> Result<ParsedEdid, EdidError> {
    let Some(b0) = blocks.first() else { return Err(EdidError::TooShort) };
    if b0[..8] != EDID_HEADER {
        return Err(EdidError::BadHeader);
    }
    let n = blocks.len().min(MAX_EDID_BLOCKS).min(1 + usize::from(b0[126]));
    for (i, b) in blocks[..n].iter().enumerate() {
        if !block_sum_ok(b) {
            return Err(EdidError::BadChecksum { block: i as u8 });
        }
    }
    let mut e = ParsedEdid::EMPTY;
    let id = u16::from_be_bytes([b0[8], b0[9]]);
    let letter = |s: u16| b'A' - 1 + ((id >> s) & 0x1f) as u8;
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
    e.width_mm = u16::from(b0[21]) * 10;
    e.height_mm = u16::from(b0[22]) * 10;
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
            e.push_mode(m);
            continue;
        }
        match d[3] {
            0xFC => {
                let text = &d[5..18];
                let len = text.iter().position(|&c| c == 0x0A).unwrap_or(13);
                let len = text[..len].iter().rposition(|&c| c != b' ').map_or(0, |p| p + 1);
                e.name[..len].copy_from_slice(&text[..len]);
                e.name_len = len as u8;
            }
            0xFD if continuous => {
                // EDID 1.4 offset flags: byte 4 bit 0 min +255, bit 1 max +255 (vertical).
                let min = u16::from(d[5]) + if d[4] & 0x03 == 0x03 { 255 } else { 0 };
                let max = u16::from(d[6]) + if d[4] & 0x02 != 0 { 255 } else { 0 };
                e.set_vrr(VrrRange { min_hz: min, max_hz: max, source: VrrSource::RangeLimits });
            }
            _ => {}
        }
    }

    for b in &blocks[1..n] {
        match b[0] {
            EXT_CTA861 => parse_cta(&mut e, b),
            EXT_DISPLAYID => parse_displayid(&mut e, b),
            _ => {}
        }
    }
    if e.mode_count == 0 {
        return Err(EdidError::NoModes);
    }
    if e.preferred_mode.pixel_hz == 0 {
        // No base-block DTD: a DisplayID or CTA preferred mode, else the first listed.
        let m = e.modes().iter().find(|m| m.preferred).copied().unwrap_or(e.modes[0]);
        e.preferred_mode = DisplayMode { preferred: true, ..m };
    }
    Ok(e)
}

/// The same from raw bytes: at least the base block and every extension it announces (up to
/// `MAX_EDID_BLOCKS` in all).
pub fn parse_edid_slice(raw: &[u8]) -> Result<ParsedEdid, EdidError> {
    if raw.len() < 128 {
        return Err(EdidError::TooShort);
    }
    let want = (1 + usize::from(raw[126])).min(MAX_EDID_BLOCKS);
    if raw.len() < want * 128 {
        return Err(EdidError::TooShort);
    }
    let mut blocks = [[0u8; 128]; MAX_EDID_BLOCKS];
    for (i, b) in blocks.iter_mut().take(want).enumerate() {
        b.copy_from_slice(&raw[i * 128..(i + 1) * 128]);
    }
    parse_edid_blocks(&blocks[..want])
}

fn parse_cta(e: &mut ParsedEdid, b: &[u8; 128]) {
    let rev = b[1];
    let dtd_off = usize::from(b[2]);
    if rev >= 2 {
        e.basic_audio |= b[3] & 0x40 != 0;
    }
    if rev >= 3 && (4..=127).contains(&dtd_off) {
        let mut pos = 4;
        while pos < dtd_off {
            let hdr = b[pos];
            let len = usize::from(hdr & 0x1f);
            if pos + 1 + len > dtd_off {
                break; // truncated: the rest of the collection is not trusted
            }
            cta_data_block(e, hdr >> 5, &b[pos + 1..pos + 1 + len]);
            pos += 1 + len;
        }
    }
    if (4..=127).contains(&dtd_off) {
        let mut pos = dtd_off;
        while pos + 18 <= 127 {
            match parse_dtd(&b[pos..pos + 18]) {
                Some((m, _, _)) => e.push_mode(m),
                None => break,
            }
            pos += 18;
        }
    }
}

fn cta_data_block(e: &mut ParsedEdid, tag: u8, p: &[u8]) {
    match tag {
        1 => {
            for sad in p.chunks_exact(3) {
                if e.audio_sad_count >= MAX_EDID_SADS {
                    break;
                }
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
        2 => {
            for &svd in p {
                // 129..=192: a native VIC 1..=64 (bit 7 set); everything else is the VIC itself.
                let (vic, native) = if (129..=192).contains(&svd) { (svd & 0x7f, true) } else { (svd, false) };
                if let Some(mut m) = cta861_vic_mode(vic) {
                    m.preferred = native;
                    e.push_mode(m);
                }
            }
        }
        3 if p.len() >= 3 => {
            let oui = u32::from(p[0]) | u32::from(p[1]) << 8 | u32::from(p[2]) << 16;
            match oui {
                OUI_HDMI_FORUM if p.len() >= 5 => {
                    e.hdmi_20_max_tmds_mhz = u16::from(p[4]) * 5;
                    if p.len() >= 7 {
                        e.hdmi_21_max_frl_rate = p[6] >> 4;
                    }
                    if p.len() >= 10 {
                        let min = u16::from(p[8] & 0x3f);
                        let max = u16::from(p[8] >> 6) << 8 | u16::from(p[9]);
                        e.set_vrr(VrrRange { min_hz: min, max_hz: max, source: VrrSource::HdmiForum });
                    }
                }
                OUI_AMD_FREESYNC if p.len() >= 7 => {
                    e.set_vrr(VrrRange { min_hz: u16::from(p[5]), max_hz: u16::from(p[6]), source: VrrSource::FreeSync });
                }
                _ => {}
            }
        }
        4 if !p.is_empty() => e.speaker_allocation = p[0],
        _ => {}
    }
}

/// One DisplayID detailed timing (Type I in 10 kHz, Type VII in 1 kHz; 20 bytes, each field
/// stored minus one).
fn displayid_timing(d: &[u8], khz_units: u64) -> DisplayMode {
    let le16 = |i: usize| u32::from(u16::from_le_bytes([d[i], d[i + 1]]));
    let clk = (u64::from(d[0]) | u64::from(d[1]) << 8 | u64::from(d[2]) << 16) + 1;
    let hactive = le16(4) + 1;
    let hblank = le16(6) + 1;
    let hfp = (le16(8) & 0x7fff) + 1;
    let hsync = le16(10) + 1;
    let vactive = le16(12) + 1;
    let vblank = le16(14) + 1;
    let vfp = (le16(16) & 0x7fff) + 1;
    let vsync = le16(18) + 1;
    DisplayMode {
        pixel_hz: clk * khz_units,
        hactive,
        hfp,
        hsync,
        hbp: hblank.saturating_sub(hfp + hsync),
        vactive,
        vfp,
        vsync,
        vbp: vblank.saturating_sub(vfp + vsync),
        hsync_high: d[9] & 0x80 != 0,
        vsync_high: d[17] & 0x80 != 0,
        interlaced: d[3] & 0x10 != 0,
        vic: 0,
        preferred: d[3] & 0x80 != 0,
    }
}

fn parse_displayid(e: &mut ParsedEdid, b: &[u8; 128]) {
    // b[1] version, b[2] payload bytes, b[3] product type, b[4] extension count; blocks from 5.
    let end = (5 + usize::from(b[2])).min(126);
    let mut pos = 5;
    while pos + 3 <= end {
        let (tag, len) = (b[pos], usize::from(b[pos + 2]));
        let p0 = pos + 3;
        if p0 + len > end {
            break;
        }
        let units = match tag {
            0x03 => Some(10_000), // DisplayID 1.3 Type I detailed timing, 10 kHz
            0x22 => Some(1_000),  // DisplayID 2.0 Type VII detailed timing, 1 kHz
            _ => None,
        };
        if let Some(units) = units {
            for d in b[p0..p0 + len].chunks_exact(20) {
                e.push_mode(displayid_timing(d, units));
            }
        }
        if tag == 0 && len == 0 {
            break; // padding
        }
        pos = p0 + len;
    }
}

const fn vic(pixel_khz: u64, h: [u32; 4], v: [u32; 4], pos: bool, vic: u8) -> DisplayMode {
    DisplayMode { pixel_hz: pixel_khz * 1000, hactive: h[0], hfp: h[1], hsync: h[2], hbp: h[3], vactive: v[0], vfp: v[1], vsync: v[2], vbp: v[3], hsync_high: pos, vsync_high: pos, interlaced: false, vic, preferred: false }
}

/// The progressive CTA-861 formats a desktop meets (VIC 1-4, 16-19, 31-34, 63-64, 93-102,
/// 117-118); `None` for interlaced, pixel-repeated or unlisted VICs.
pub fn cta861_vic_mode(code: u8) -> Option<DisplayMode> {
    const H480: [u32; 4] = [720, 16, 62, 60];
    const V480: [u32; 4] = [480, 9, 6, 30];
    const H576: [u32; 4] = [720, 12, 64, 68];
    const V576: [u32; 4] = [576, 5, 5, 39];
    const V720: [u32; 4] = [720, 5, 5, 20];
    const V1080: [u32; 4] = [1080, 4, 5, 36];
    const V2160: [u32; 4] = [2160, 8, 10, 72];
    Some(match code {
        1 => vic(25_175, [640, 16, 96, 48], [480, 10, 2, 33], false, 1),
        2 | 3 => vic(27_000, H480, V480, false, code),
        4 => vic(74_250, [1280, 110, 40, 220], V720, true, 4),
        16 => vic(148_500, [1920, 88, 44, 148], V1080, true, 16),
        17 | 18 => vic(27_000, H576, V576, false, code),
        19 => vic(74_250, [1280, 440, 40, 220], V720, true, 19),
        31 => vic(148_500, [1920, 528, 44, 148], V1080, true, 31),
        32 => vic(74_250, [1920, 638, 44, 148], V1080, true, 32),
        33 => vic(74_250, [1920, 528, 44, 148], V1080, true, 33),
        34 => vic(74_250, [1920, 88, 44, 148], V1080, true, 34),
        63 => vic(297_000, [1920, 88, 44, 148], V1080, true, 63),
        64 => vic(297_000, [1920, 528, 44, 148], V1080, true, 64),
        93 => vic(297_000, [3840, 1276, 88, 296], V2160, true, 93),
        94 => vic(297_000, [3840, 1056, 88, 296], V2160, true, 94),
        95 => vic(297_000, [3840, 176, 88, 296], V2160, true, 95),
        96 => vic(594_000, [3840, 1056, 88, 296], V2160, true, 96),
        97 => vic(594_000, [3840, 176, 88, 296], V2160, true, 97),
        98 => vic(297_000, [4096, 1020, 88, 296], V2160, true, 98),
        99 => vic(297_000, [4096, 968, 88, 128], V2160, true, 99),
        100 => vic(297_000, [4096, 88, 88, 128], V2160, true, 100),
        101 => vic(594_000, [4096, 968, 88, 128], V2160, true, 101),
        102 => vic(594_000, [4096, 88, 88, 128], V2160, true, 102),
        117 => vic(1_188_000, [3840, 1056, 88, 296], V2160, true, 117),
        118 => vic(1_188_000, [3840, 176, 88, 296], V2160, true, 118),
        _ => return None,
    })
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
        assert_eq!((p.htotal(), p.vtotal(), p.refresh_mhz()), (4000, 2222, 59_996));
        assert_eq!((e.width_mm, e.height_mm), (600, 340), "size from the DTD");
        assert_eq!(e.physical_dpi_milli(), Some(162_560), "3840 px over 600 mm");
        assert_eq!(e.recommended_scale_pct(), 150);
        assert_eq!(e.vrr, Some(VrrRange { min_hz: 48, max_hz: 144, source: VrrSource::HdmiForum }), "HDMI Forum VRR wins over range limits");
        assert_eq!((e.hdmi_20_max_tmds_mhz, e.hdmi_21_max_frl_rate), (600, 6));
        assert_eq!((e.basic_audio, e.speaker_allocation), (true, 0x01));
        assert_eq!(e.audio_sad_count, 2);
        assert_eq!(e.audio_sads[0], EdidAudioSad { format_code: 1, max_channels: 2, sample_rates_mask: 0x07, bit_depths_mask: 0x07 }, "LPCM");
        assert_eq!(e.audio_sads[1], EdidAudioSad { format_code: 2, max_channels: 6, sample_rates_mask: 0x04, bit_depths_mask: 0 }, "AC-3");
        let vics: [u8; 3] = [97, 16, 4];
        for v in vics {
            let m = e.modes().iter().find(|m| m.vic == v).unwrap_or_else(|| panic!("VIC {v} listed"));
            assert_eq!(*m, DisplayMode { preferred: v == 16, ..cta861_vic_mode(v).unwrap() }, "VIC {v}");
        }
        assert_eq!(e.modes().iter().filter(|m| m.hactive == 1920 && m.vactive == 1080).count(), 1, "the CTA DTD for 1080p60 merges into VIC 16");
        assert_eq!(e.mode_count, 4, "4K DTD, VIC 97, VIC 16 (with its DTD), VIC 4");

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

    fn displayid_2_4k240() -> [u8; 128] {
        let mut b = [0u8; 128];
        b[0] = EXT_DISPLAYID;
        b[1] = 0x20; // DisplayID 2.0
        b[3] = 0x03; // product type: monitor
        // Type VII timing block (tag 0x22, rev 0, 20 bytes): 3840x2160@240, 2,090,438 kHz.
        let mut d = [0u8; 20];
        let clk = 2_090_438u32 - 1;
        d[..3].copy_from_slice(&clk.to_le_bytes()[..3]);
        d[3] = 0x80; // preferred
        let mut f = |i: usize, v: u32| d[i..i + 2].copy_from_slice(&((v - 1) as u16).to_le_bytes());
        f(4, 3840);
        f(6, 80);
        f(8, 8);
        f(10, 32);
        f(12, 2160);
        f(14, 62);
        f(16, 3);
        f(18, 8);
        d[9] |= 0x80; // +hsync
        b[5..8].copy_from_slice(&[0x22, 0, 20]);
        b[8..28].copy_from_slice(&d);
        b[2] = 23;
        seal(&mut b);
        b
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
        assert_eq!(p.refresh_mhz(), 239_997);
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
