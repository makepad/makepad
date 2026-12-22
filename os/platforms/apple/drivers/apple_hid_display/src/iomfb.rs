//! The IOMFB framebuffer service the DCP runs on its RPC link ([`crate::dcplink`]): the AP's
//! `Axxx` calls, the `Dxxx` callbacks the DCP makes into the AP, and the wire structures of
//! mode export and swaps.
//!
//! * [`IomfbState`] answers every callback (power signals, property queries, the nested boot
//!   sequence of `D121`, the property stream of `D127`..`D129` that carries the exported
//!   `TimingElements` / `ColorElements`, hot-plug, power state and swap completion).
//! * [`calls`] encodes each call's input and decodes its output.
//! * [`TimingData`], [`ColorData`], [`SwapRec`] and [`SurfaceContents`] are the fixed-size
//!   wire records; [`try_swap_submit_input`] assembles the swap for a firmware build's
//!   [`SwapLayout`].
//! * [`SwapTracker`] enforces the DMA lifetime rule: a framebuffer stays mapped until a later
//!   `D590` replaces it on screen or the whole display is torn down.
//!
//! Layouts follow `docs/hw-specs/apple-m4-t8132.md` §8.
#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::dcplink::{Callbacks, DcpLink, LinkError, LinkPort, Selector, LINK_BAD_ARGUMENT, LINK_ERR, LINK_OK};
use crate::epic::{u32le, u64le};
use crate::plist::{self, Value};
use makepad_os_core::edid::{parse_edid_slice, EDID_HEADER};

/// Selectors this driver calls or answers.
pub mod sel {
    use crate::dcplink::Selector;
    pub const LATE_INIT_SIGNAL: Selector = Selector::new(b"A000");
    pub const SETUP_VIDEO_LIMITS: Selector = Selector::new(b"A029");
    pub const GET_DFB_INFO: Selector = Selector::new(b"A038");
    pub const GET_DFB_COMPRESSION_INFO: Selector = Selector::new(b"A039");
    pub const GET_CONFIG_FRAME_SIZE: Selector = Selector::new(b"A103");
    pub const SET_CONFIG_FRAME_SIZE: Selector = Selector::new(b"A104");
    pub const PROGRAM_CONFIG_FRAME_SIZE: Selector = Selector::new(b"A105");
    pub const GET_VIDEO_DATA_FOR_IDS: Selector = Selector::new(b"A364");
    pub const SET_CREATE_DFB: Selector = Selector::new(b"A385");
    pub const START_SIGNAL: Selector = Selector::new(b"A401");
    pub const SWAP_BEGIN: Selector = Selector::new(b"A403");
    pub const SWAP_START: Selector = Selector::new(b"A406");
    pub const SWAP_SUBMIT: Selector = Selector::new(b"A407");
    pub const SWAP_SUBMIT_MAIN: Selector = Selector::new(b"A408");
    pub const SET_DIGITAL_OUT_MODE: Selector = Selector::new(b"A413");
    pub const GET_DIGITAL_OUT_STATE: Selector = Selector::new(b"A414");
    pub const SWAP_CANCEL_ALL: Selector = Selector::new(b"A433");
    pub const GET_DISPLAY_SIZE: Selector = Selector::new(b"A445");
    pub const DO_CREATE_DEFAULT_FB: Selector = Selector::new(b"A446");
    pub const SET_DISPLAY_REFRESH_PROPS: Selector = Selector::new(b"A465");
    pub const FLUSH_SUPPORTS_POWER: Selector = Selector::new(b"A468");
    pub const ABORT_SWAPS: Selector = Selector::new(b"A469");
    pub const SET_POWER_STATE: Selector = Selector::new(b"A473");
    pub const LINK_SHUTDOWN_SIGNAL: Selector = Selector::new(b"A500");

    pub const DID_BOOT_SIGNAL: Selector = Selector::new(b"D000");
    pub const DID_POWER_ON_SIGNAL: Selector = Selector::new(b"D001");
    pub const WILL_POWER_OFF_SIGNAL: Selector = Selector::new(b"D002");
    pub const RT_BANDWIDTH_SETUP_AP: Selector = Selector::new(b"D003");
    pub const START_HARDWARE_BOOT: Selector = Selector::new(b"D121");
    pub const READ_EDT_DATA: Selector = Selector::new(b"D125");
    pub const READ_EDT_STRING: Selector = Selector::new(b"D126");
    pub const PROP_START: Selector = Selector::new(b"D127");
    pub const PROP_CHUNK: Selector = Selector::new(b"D128");
    pub const PROP_END: Selector = Selector::new(b"D129");
    pub const GET_LUT: Selector = Selector::new(b"D400");
    pub const GET_DEFAULT_KEY: Selector = Selector::new(b"D401");
    pub const MAP_DEVICE_MEMORY: Selector = Selector::new(b"D411");
    pub const POWER_UP_DART: Selector = Selector::new(b"D572");
    pub const HOTPLUG_NOTIFY: Selector = Selector::new(b"D575");
    pub const POWERSTATE_NOTIFY: Selector = Selector::new(b"D576");
    pub const SWAP_COMPLETE_HOL: Selector = Selector::new(b"D581");
    pub const CREATE_DEFAULT_FB: Selector = Selector::new(b"D582");
    pub const SWAP_COMPLETE: Selector = Selector::new(b"D590");
    pub const ABORT_SWAP: Selector = Selector::new(b"D593");
}

/// A log sink for callbacks as they happen (the kernel prints them; tests collect them).
pub type LogFn = fn(fmt::Arguments<'_>);
fn no_log(_: fmt::Arguments<'_>) {}

/// Largest property the AP stages from `D127`: a bound on kernel heap use, logged when hit.
pub const MAX_PROPERTY: usize = 16 << 20;
/// `D128` chunk payload.
pub const PROP_CHUNK_DATA: usize = 0x1000;

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// Stack-backed printable ASCII key (up to 64 bytes) with zero heap allocation.
struct KeyBuf {
    buf: [u8; 64],
    len: usize,
}

impl KeyBuf {
    fn from_input(input: &[u8], at: usize, max: usize) -> Self {
        let raw = input.get(at..).unwrap_or(&[]);
        let raw = &raw[..raw.len().min(max.min(64))];
        let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
        let mut buf = [0u8; 64];
        for (i, &c) in raw[..end].iter().enumerate() {
            buf[i] = if (0x20..0x7f).contains(&c) { c } else { b'.' };
        }
        Self { buf, len: end }
    }
    /// The key exactly as sent: non-empty printable ASCII, NUL-terminated inside `max` bytes.
    fn from_wire(input: &[u8], at: usize, max: usize) -> Option<Self> {
        let raw = input.get(at..)?;
        let raw = &raw[..raw.len().min(max.min(64))];
        let end = raw.iter().position(|&c| c == 0)?;
        (end != 0 && raw[..end].iter().all(|c| (0x20..0x7f).contains(c))).then(|| Self::from_input(raw, 0, end))
    }
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl core::fmt::Display for KeyBuf {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Fallible printable key extractor at the front of a property query's input.
pub fn try_key_at(input: &[u8], at: usize, max: usize) -> Option<String> {
    let raw = input.get(at..).unwrap_or(&[]);
    let raw = &raw[..raw.len().min(max)];
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    let mut s = String::new();
    s.try_reserve_exact(end).ok()?;
    for &c in &raw[..end] {
        s.push(if (0x20..0x7f).contains(&c) { char::from(c) } else { '.' });
    }
    Some(s)
}

/// The printable key at the front of a property query's input (`FMOIbics_mode`, ...).
pub fn key_at(input: &[u8], at: usize, max: usize) -> String {
    try_key_at(input, at, max).unwrap_or_default()
}

/// Inputs and outputs of the `Axxx` calls.
pub mod calls {
    use super::*;

    pub fn late_init_signal_input() -> [u8; 4] {
        [1, 0, 0, 0]
    }
    pub fn set_create_dfb_input(create: bool) -> [u8; 4] {
        [u8::from(create), 0, 0, 0]
    }
    pub fn flush_supports_power_input(supports: bool) -> [u8; 4] {
        [u8::from(supports), 0, 0, 0]
    }
    /// `A103`: zero width and height, both present.
    pub fn get_config_frame_size_input() -> [u8; 0xc] {
        [0; 0xc]
    }
    pub fn size_input(w: u32, h: u32) -> [u8; 8] {
        let mut b = [0u8; 8];
        put32(&mut b, 0, w);
        put32(&mut b, 4, h);
        b
    }
    pub fn size_output(out: &[u8]) -> (u32, u32) {
        (u32le(out, 0), u32le(out, 4))
    }
    /// `A445`: both out pointers present.
    pub fn get_display_size_input() -> [u8; 4] {
        [0; 4]
    }
    /// `A038`: no fourcc requested.
    pub fn get_dfb_info_input() -> [u8; 0x2c] {
        [0; 0x2c]
    }
    pub fn get_dfb_compression_info_input() -> [u8; 8] {
        [0; 8]
    }
    /// `A413`: colour mode first, timing second.
    pub fn set_digital_out_mode_input(color_id: u32, timing_id: u32) -> [u8; 8] {
        size_input(color_id, timing_id)
    }
    /// `A414`: state in/out, pointer present.
    pub fn get_digital_out_state_input() -> [u8; 8] {
        [0; 8]
    }
    /// `A433` / `A469`.
    pub fn u64_input(v: u64) -> [u8; 8] {
        v.to_le_bytes()
    }
    /// `A473`: on is `state=1, [1,0,0,1]`; off is `state=0, [1,1,0,0]`; result pointer null.
    pub fn set_power_state_input(on: bool) -> [u8; 0x10] {
        let mut b = [0u8; 0x10];
        put64(&mut b, 0, u64::from(on));
        b[8..12].copy_from_slice(if on { &[1, 0, 0, 1] } else { &[1, 1, 0, 0] });
        b[0xc] = 1;
        b
    }
    /// `A500`.
    pub fn link_shutdown_input(b0: bool, b1: bool) -> [u8; 4] {
        [u8::from(b0), u8::from(b1), 0xaa, 0xaa]
    }
    /// `A406`: initial id 0, opaque client 1, id pointer present, trailing padding `0xaa`.
    pub fn swap_start_input() -> [u8; 0x10] {
        let mut b = [0u8; 0x10];
        put64(&mut b, 4, 1);
        b[0x0d..0x10].fill(0xaa);
        b
    }
    /// `(swap_id, status)` of `A406`; `(result, status)` of `A473`; `(state, status)` of `A414`.
    pub fn pair_output(out: &[u8]) -> (u32, u32) {
        (u32le(out, 0), u32le(out, 4))
    }
    /// `A364`: the timing and colour records behind a pair of IDs.
    pub fn get_video_data_for_ids_input(timing_id: u32, color_id: u32) -> [u8; 0x7c] {
        let mut b = [0u8; 0x7c];
        put32(&mut b, 0x70, timing_id);
        put32(&mut b, 0x74, color_id);
        b
    }
    /// `(ok, w1, status)` of `A407` / `A408`.
    pub fn swap_submit_output(out: &[u8]) -> (bool, u32, u32) {
        (out[0] & 1 != 0, u32le(out, 1), u32le(out, 5))
    }
}

/// The DCP's answers during `D121` (start hardware boot).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HwBoot {
    pub create_dfb: Option<bool>,
    pub dfb_compression: Option<u32>,
    pub dfb_info: Option<u32>,
    pub config_frame: Option<(u32, u32)>,
    pub display_size: Option<(u32, u32)>,
    pub refresh_props: Option<bool>,
    pub failed: Option<(Selector, LinkError)>,
}

/// One exported display timing, from `TimingElements`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timing {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    /// Vertical refresh in millihertz, 0 if not exported.
    pub refresh_mhz: u32,
    pub pixel_clock: u64,
    pub interlaced: bool,
    pub is_virtual: bool,
    pub is_preferred: bool,
    pub score: i32,
}

/// One exported colour mode, from `ColorElements` or a timing's nested `ColorModes`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColorMode {
    pub id: u32,
    pub depth: u32,
    pub encoding: u32,
    pub range: u32,
    pub colorimetry: u32,
    pub eotf: u32,
    pub dsc: bool,
    pub is_virtual: bool,
    pub score: i32,
}

fn int_of(v: &Value, keys: &[&str]) -> Option<i128> {
    keys.iter().find_map(|k| v.get_ci(k).and_then(Value::as_int))
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// The dict nested under the first key that contains `part` (`HorizontalAttributes`, ...).
fn nested<'a>(v: &'a Value, part: &str) -> Option<&'a Value> {
    match v {
        Value::Dict(kv) => kv.iter().find(|(k, v)| contains_ascii_ci(k, part) && matches!(v, Value::Dict(_))).map(|(_, v)| v),
        _ => None,
    }
}

fn elements(root: &Value) -> &[Value] {
    root.as_array().or_else(|| match root {
        Value::Dict(kv) => kv.iter().find_map(|(_, v)| v.as_array()),
        _ => None,
    }).unwrap_or(&[])
}

const ID_KEYS: [&str; 4] = ["ID", "TimingID", "ColorID", "ElementID"];

/// Fallible timing export reader using `try_reserve_exact`.
pub fn try_timings_from_plist(root: &Value) -> Option<Vec<Timing>> {
    let elems = elements(root);
    let mut out = Vec::new();
    out.try_reserve_exact(elems.len()).ok()?;
    for (i, e) in elems.iter().enumerate() {
        let h = nested(e, "horizontal");
        let vert = nested(e, "vertical");
        let td = match e.get_ci("ElementData") {
            Some(Value::Data(b)) => TimingData::decode(b),
            _ => None,
        };
        let axis = |a: Option<&Value>, k: &[&str]| a.and_then(|a| int_of(a, k));
        let u32_or = |v: Option<i128>, def: u32| v.and_then(|x| u32::try_from(x).ok()).unwrap_or(def);
        let width = axis(h, &["Active"]).or_else(|| int_of(e, &["HorizontalActive", "Width"]))
            .and_then(|x| u32::try_from(x).ok())
            .or_else(|| td.map(|d| d.horizontal.active))
            .unwrap_or(0);
        let height = axis(vert, &["Active"]).or_else(|| int_of(e, &["VerticalActive", "Height"]))
            .and_then(|x| u32::try_from(x).ok())
            .or_else(|| td.map(|d| d.vertical.active))
            .unwrap_or(0);
        let refresh = axis(vert, &["PreciseSyncRate"]).and_then(|r| u64::try_from(r).ok()).and_then(|r| u32::try_from((r.saturating_mul(1000)) >> 16).ok())
            .or_else(|| axis(vert, &["SyncRate"]).and_then(|r| u64::try_from(r).ok()).and_then(|r| u32::try_from(if r > 1000 { r } else { r.saturating_mul(1000) }).ok()))
            .or_else(|| int_of(e, &["RefreshRate", "VerticalRate"]).and_then(|r| u64::try_from(r).ok()).and_then(|r| u32::try_from(if r > 1000 { r } else { r.saturating_mul(1000) }).ok()))
            .or_else(|| td.map(|d| d.refresh_mhz()))
            .unwrap_or(0);
        out.push(Timing {
            id: u32_or(int_of(e, &ID_KEYS), i as u32),
            width,
            height,
            refresh_mhz: refresh,
            pixel_clock: int_of(e, &["PixelClock", "PixelClockHz"]).and_then(|x| u64::try_from(x).ok())
                .or_else(|| td.map(|d| u64::from(d.pixel_clock_hz)))
                .unwrap_or(0),
            interlaced: int_of(e, &["IsInterlaced", "Interlaced"]).map_or_else(
                || td.is_some_and(|d| d.flags & TimingData::INTERLACED != 0),
                |v| v != 0,
            ),
            is_virtual: int_of(e, &["IsVirtual"]).is_some_and(|v| v != 0),
            is_preferred: int_of(e, &["IsPreferred"]).is_some_and(|v| v != 0),
            score: int_of(e, &["Score"]).and_then(|x| i32::try_from(x).ok()).unwrap_or(0),
        });
    }
    Some(out)
}

/// Parses one colour-mode dict (from `ColorElements` or a timing's nested `ColorModes`).
fn parse_color_elem(i: usize, e: &Value) -> ColorMode {
    let cd = match e.get_ci("ElementData") {
        Some(Value::Data(b)) => ColorData::decode(b),
        _ => None,
    };
    let u32_or = |v: Option<i128>, def: u32| v.and_then(|x| u32::try_from(x).ok()).unwrap_or(def);
    let pick_u32 = |keys: &[&str], fallback: Option<u32>, def: u32| {
        int_of(e, keys).and_then(|x| u32::try_from(x).ok()).or(fallback).unwrap_or(def)
    };
    ColorMode {
        id: u32_or(int_of(e, &ID_KEYS), i as u32),
        depth: pick_u32(&["Depth", "BitDepth", "BitsPerComponent"], cd.map(|d| d.depth), 0),
        encoding: pick_u32(&["PixelEncoding", "Encoding"], cd.map(|d| d.pixel_encoding), 0),
        range: pick_u32(&["DynamicRange"], cd.map(|d| d.dynamic_range), 0),
        colorimetry: pick_u32(&["Colorimetry"], cd.map(|d| d.colorimetry), 0),
        eotf: pick_u32(&["EOTF"], cd.map(|d| d.eotf), 0),
        dsc: int_of(e, &["SupportsDSC", "DSC"]).map_or_else(
            || cd.is_some_and(|d| d.supports_dsc != 0),
            |v| v != 0,
        ),
        is_virtual: int_of(e, &["IsVirtual"]).is_some_and(|v| v != 0),
        score: int_of(e, &["Score"]).and_then(|x| i32::try_from(x).ok()).unwrap_or(0),
    }
}

/// Parses per-timing nested `ColorModes` arrays (parallel to [`try_timings_from_plist`]).
pub fn try_timing_color_modes_from_plist(root: &Value) -> Option<Vec<Vec<ColorMode>>> {
    let elems = elements(root);
    let mut out = Vec::new();
    out.try_reserve_exact(elems.len()).ok()?;
    for e in elems {
        let mut modes = Vec::new();
        if let Some(arr) = e.get_ci("ColorModes").and_then(Value::as_array) {
            modes.try_reserve_exact(arr.len()).ok()?;
            for (j, cm) in arr.iter().enumerate() {
                modes.push(parse_color_elem(j, cm));
            }
        }
        out.push(modes);
    }
    Some(out)
}

/// Reads a `TimingElements` plist: element IDs, active size, refresh and pixel clock. Keys are
/// matched case-insensitively, with the axis attributes found under the first nested dict
/// whose key names the axis.
pub fn timings_from_plist(root: &Value) -> Vec<Timing> {
    try_timings_from_plist(root).unwrap_or_default()
}

/// Fallible colour export reader using `try_reserve_exact`.
pub fn try_colors_from_plist(root: &Value) -> Option<Vec<ColorMode>> {
    let elems = elements(root);
    let mut out = Vec::new();
    out.try_reserve_exact(elems.len()).ok()?;
    for (i, e) in elems.iter().enumerate() {
        out.push(parse_color_elem(i, e));
    }
    Some(out)
}

/// Reads a `ColorElements` plist.
pub fn colors_from_plist(root: &Value) -> Vec<ColorMode> {
    try_colors_from_plist(root).unwrap_or_default()
}

fn push_capped(s: &mut String, piece: &str, cap: usize) -> bool {
    let room = cap.saturating_sub(s.len());
    if room == 0 {
        return false;
    }
    let take = if piece.len() <= room {
        piece
    } else {
        let mut cut = room;
        while cut > 0 && !piece.is_char_boundary(cut) {
            cut -= 1;
        }
        &piece[..cut]
    };
    if s.try_reserve(take.len()).is_err() {
        return false;
    }
    s.push_str(take);
    take.len() == piece.len()
}

/// Bounded fallible summary of a dict's keys and nested dict keys.
fn try_dict_schema(kv: &[(String, Value)], cap: usize) -> Option<String> {
    let mut s = String::new();
    s.try_reserve(cap.min(256)).ok()?;
    for (k, v) in kv {
        if !push_capped(&mut s, k, cap) { break; }
        if let Value::Dict(inner) = v {
            if !push_capped(&mut s, "{", cap) { break; }
            for (j, (ik, _)) in inner.iter().enumerate() {
                if j != 0 && !push_capped(&mut s, ",", cap) { break; }
                if !push_capped(&mut s, ik, cap) { break; }
            }
            if !push_capped(&mut s, "}", cap) { break; }
        }
        if !push_capped(&mut s, " ", cap) { break; }
    }
    Some(s)
}

/// Bounded fallible summary of the first element's keys and nested dict keys.
pub fn try_schema(root: &Value, cap: usize) -> Option<String> {
    match elements(root).first() {
        Some(Value::Dict(kv)) => try_dict_schema(kv, cap),
        _ => Some(String::new()),
    }
}

/// The keys of the first element and of its nested dicts, for logging an unfamiliar export.
pub fn schema(root: &Value) -> String {
    try_schema(root, 256).unwrap_or_default()
}

fn color_rank(c: &ColorMode) -> (u8, u8, u8, i32) {
    // Lower tier is better: SDR RGB 8-bit full-range non-DSC -> 8-bit RGB SDR non-DSC ->
    // 8-bit RGB SDR -> 10-bit RGB SDR -> RGB SDR -> YCbCr 4:4:4 SDR -> any SDR -> fallback.
    let sdr = c.eotf == 0;
    let rgb = c.encoding == 0;
    let yuv444 = c.encoding == 1 || c.encoding == 2;
    let tier = if sdr && rgb && c.depth == 8 && !c.dsc && c.range == 0 {
        0
    } else if sdr && rgb && c.depth == 8 && !c.dsc {
        1
    } else if sdr && rgb && c.depth == 8 && c.range == 0 {
        2
    } else if sdr && rgb && c.depth == 8 {
        3
    } else if sdr && rgb && c.depth == 10 && !c.dsc {
        4
    } else if sdr && rgb && c.depth == 10 {
        5
    } else if sdr && rgb {
        6
    } else if sdr && yuv444 && !c.dsc {
        7
    } else if sdr && yuv444 {
        8
    } else if sdr {
        9
    } else if rgb && !c.dsc {
        10
    } else {
        11
    };
    (u8::from(c.is_virtual), tier, u8::from(c.dsc), c.score.saturating_neg())
}

fn pick_best_color(colors: &[ColorMode]) -> Option<ColorMode> {
    let any_real = colors.iter().any(|c| !c.is_virtual);
    colors
        .iter()
        .enumerate()
        .filter(|(_, c)| !any_real || !c.is_virtual)
        .min_by_key(|&(idx, c)| (color_rank(c), idx))
        .map(|(_, c)| *c)
}

/// Returns ranked `(ColorMode, Timing)` candidates for `A413` mode negotiation.
///
/// Filters `IsVirtual == true` timings and colour modes (falling back only if every exported mode
/// is virtual), pairs each timing with its own nested `ColorModes` when present (else
/// `global_colors`), and dynamically selects each monitor's own native preferred resolution:
/// 1. Non-virtual progressive `IsPreferred == true` timings (largest native area, highest refresh);
/// 2. Other non-virtual progressive timings (largest native pixel area, highest refresh);
/// 3. Interlaced fallback.
/// Callers step down the ranked list cleanly if `A413` rejects an earlier candidate.
pub fn ranked_modes(
    timings: &[Timing],
    per_timing_colors: &[Vec<ColorMode>],
    global_colors: &[ColorMode],
) -> Vec<(ColorMode, Timing)> {
    let fits_surface = |t: &Timing| SurfaceContents::try_linear(1, t.width, t.height, FOURCC_BGRA).is_some();
    let any_real_timing = timings.iter().any(|t| !t.is_virtual && fits_surface(t));
    let mut ranked: Vec<(ColorMode, Timing, usize)> = Vec::new();
    for (idx, t) in timings.iter().enumerate() {
        if !fits_surface(t) || (any_real_timing && t.is_virtual) {
            continue;
        }
        let local = per_timing_colors.get(idx).map(Vec::as_slice).unwrap_or(&[]);
        let palette = if !local.is_empty() { local } else { global_colors };
        let Some(color) = pick_best_color(palette) else {
            continue;
        };
        ranked.push((color, *t, idx));
    }
    ranked.sort_by_key(|&(c, t, idx)| {
        let pixels = u64::from(t.width) * u64::from(t.height);
        // Group 0: progressive EDID/DCP preferred timing (`IsPreferred == true`);
        // Group 1: other progressive timings (largest pixel area then highest refresh);
        // Group 2: interlaced fallback.
        let group: u8 = if t.interlaced {
            2
        } else if t.is_preferred {
            0
        } else {
            1
        };
        (
            u8::from(t.is_virtual),
            group,
            core::cmp::Reverse(pixels),
            core::cmp::Reverse(t.refresh_mhz),
            color_rank(&c),
            t.score.saturating_neg(),
            idx,
        )
    });
    ranked.into_iter().map(|(c, t, _)| (c, t)).collect()
}

/// Picks the best mode to light the display with: prefers each monitor's non-virtual progressive
/// `IsPreferred` native mode, else the largest progressive mode at highest refresh, with the best
/// compatible SDR RGB colour mode.
pub fn choose_mode(timings: &[Timing], colors: &[ColorMode]) -> Option<(ColorMode, Timing)> {
    ranked_modes(timings, &[], colors).into_iter().next()
}

/// One mode a user can pick: a timing with the colour mode [`ranked_modes`] pairs it with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnumeratedAppleMode {
    pub timing_id: u32,
    pub color_id: u32,
    pub width: u32,
    pub height: u32,
    /// Millihertz, 0 if the export gave no rate.
    pub refresh_mhz: u32,
    pub preferred: bool,
}

/// Every distinct `(width, height, refresh)` the monitor exports, largest and fastest first.
///
/// Virtual timings are left out when a real one exists and interlaced ones when a progressive
/// one exists; of several timings with the same size and rate the best-ranked stays.
pub fn enumerated_modes(timings: &[Timing], per_timing_colors: &[Vec<ColorMode>], global_colors: &[ColorMode]) -> Vec<EnumeratedAppleMode> {
    let ranked = ranked_modes(timings, per_timing_colors, global_colors);
    let any_progressive = ranked.iter().any(|(_, t)| !t.interlaced);
    let mut out: Vec<EnumeratedAppleMode> = Vec::new();
    for (c, t) in ranked {
        if t.width == 0 || t.height == 0 || (any_progressive && t.interlaced) {
            continue;
        }
        if out.iter().any(|m| (m.width, m.height, m.refresh_mhz) == (t.width, t.height, t.refresh_mhz)) {
            continue;
        }
        out.push(EnumeratedAppleMode { timing_id: t.id, color_id: c.id, width: t.width, height: t.height, refresh_mhz: t.refresh_mhz, preferred: t.is_preferred });
    }
    out.sort_by_key(|m| (core::cmp::Reverse(u64::from(m.width) * u64::from(m.height)), core::cmp::Reverse(m.width), core::cmp::Reverse(m.refresh_mhz)));
    out
}

/// Who the monitor says it is: from its raw EDID when the DCP exports one, else from the
/// identity keys of `DisplayAttributes`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisplayIdentity {
    pub product_name: String,
    /// The EDID's 15-bit PNP code, or the integer the DCP exports.
    pub manufacturer_id: u32,
    pub product_id: u32,
    pub serial_number: u32,
    /// Zero when unknown; only a raw EDID gives a size.
    pub width_mm: u16,
    pub height_mm: u16,
    /// Fingerprint of the validated raw EDID, when one was exported.
    pub raw_edid_fingerprint: Option<u64>,
}

/// Nesting searched for identity keys and a raw EDID.
const IDENTITY_DEPTH: u32 = 6;

fn fnv1a(seed: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(seed, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// The first value under any of `keys` (ASCII case-insensitive), shallowest dict first.
fn find_deep<'a>(v: &'a Value, keys: &[&str], depth: u32) -> Option<&'a Value> {
    match v {
        Value::Dict(kv) => kv.iter().find(|(k, _)| keys.iter().any(|want| k.eq_ignore_ascii_case(want))).map(|(_, v)| v)
            .or_else(|| if depth == 0 { None } else { kv.iter().find_map(|(_, v)| find_deep(v, keys, depth - 1)) }),
        Value::Array(a) if depth != 0 => a.iter().find_map(|v| find_deep(v, keys, depth - 1)),
        _ => None,
    }
}

/// The first data value that starts like an EDID base block.
fn find_edid(v: &Value, depth: u32) -> Option<&[u8]> {
    match v {
        Value::Data(b) if b.len() >= 128 && b.starts_with(&EDID_HEADER) => Some(b),
        Value::Dict(kv) if depth != 0 => kv.iter().find_map(|(_, v)| find_edid(v, depth - 1)),
        Value::Array(a) if depth != 0 => a.iter().find_map(|v| find_edid(v, depth - 1)),
        _ => None,
    }
}

fn try_string(text: &str) -> Option<String> {
    let mut s = String::new();
    s.try_reserve_exact(text.len()).ok()?;
    s.push_str(text);
    Some(s)
}

/// The identity a valid raw EDID carries. `None` for a block that does not validate.
pub fn identity_from_edid(raw: &[u8]) -> Option<DisplayIdentity> {
    let edid = parse_edid_slice(raw).ok()?;
    let pnp = edid.manufacturer_id().iter().fold(0u32, |id, &c| id << 5 | u32::from(c.wrapping_sub(b'@') & 31));
    Some(DisplayIdentity {
        product_name: try_string(edid.display_name().trim())?,
        manufacturer_id: pnp,
        product_id: u32::from(edid.product_code),
        serial_number: edid.serial_number,
        width_mm: edid.width_mm,
        height_mm: edid.height_mm,
        raw_edid_fingerprint: Some(edid.edid_fingerprint),
    })
}

/// Reads a `DisplayAttributes` plist. A raw EDID anywhere in it is authoritative; otherwise
/// the name and the manufacturer, product and serial keys are taken at any depth, keys
/// matched case-insensitively. `None` when it names nothing.
pub fn identity_from_plist(root: &Value) -> Option<DisplayIdentity> {
    if let Some(identity) = find_edid(root, IDENTITY_DEPTH).and_then(identity_from_edid) {
        return Some(identity);
    }
    let number = |keys: &[&str]| match find_deep(root, keys, IDENTITY_DEPTH) {
        Some(Value::String(text)) => text.trim().parse::<u32>().unwrap_or_else(|_| fnv1a(0xcbf2_9ce4_8422_2325, text.as_bytes()) as u32),
        Some(v) => v.as_int().and_then(|x| u32::try_from(x).ok()).unwrap_or(0),
        None => 0,
    };
    let name = find_deep(root, &["ProductName", "DisplayProductName", "MonitorName"], IDENTITY_DEPTH).and_then(Value::as_str).unwrap_or("");
    let identity = DisplayIdentity {
        product_name: try_string(name.trim())?,
        manufacturer_id: number(&["ManufacturerID", "LegacyManufacturerID", "VendorID"]),
        product_id: number(&["ProductID", "ModelID"]),
        serial_number: number(&["SerialNumber"]),
        ..DisplayIdentity::default()
    };
    (identity != DisplayIdentity::default()).then_some(identity)
}

/// A stable per-monitor id, never zero: the raw EDID's fingerprint, else a hash of the identity
/// and the mode list.
pub fn display_fingerprint(identity: Option<&DisplayIdentity>, modes: &[EnumeratedAppleMode]) -> u64 {
    if let Some(fingerprint) = identity.and_then(|i| i.raw_edid_fingerprint) {
        return fingerprint.max(1);
    }
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    if let Some(i) = identity {
        for word in [i.manufacturer_id, i.product_id, i.serial_number] {
            h = fnv1a(h, &word.to_le_bytes());
        }
        h = fnv1a(h, i.product_name.as_bytes());
    }
    for m in modes {
        for word in [m.width, m.height, m.refresh_mhz] {
            h = fnv1a(h, &word.to_le_bytes());
        }
    }
    h.max(1)
}

/// One axis of [`TimingData`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Axis {
    pub total: u32,
    pub active: u32,
    pub sync_width: u32,
    pub back_porch: u32,
    pub front_porch: u32,
    /// 16.16 fixed point.
    pub precise_sync_rate: u32,
    pub sync_polarity: u32,
    pub pixel_repetition: u32,
}

impl Axis {
    fn encode(&self, b: &mut [u8]) {
        let f = [self.total, self.active, self.sync_width, self.back_porch, self.front_porch, self.precise_sync_rate, self.sync_polarity, self.pixel_repetition];
        for (i, v) in f.iter().enumerate() {
            put32(b, i * 4, *v);
        }
    }
    fn decode(b: &[u8]) -> Self {
        let w = |i: usize| u32le(b, i * 4);
        Self { total: w(0), active: w(1), sync_width: w(2), back_porch: w(3), front_porch: w(4), precise_sync_rate: w(5), sync_polarity: w(6), pixel_repetition: w(7) }
    }
}

/// The binary timing record (`0x50` bytes) of `A364`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimingData {
    pub flags: u32,
    pub horizontal: Axis,
    pub vertical: Axis,
    pub pixel_clock_hz: u32,
    pub aspect_ratio: u32,
    pub scan_information: u32,
}

pub const TIMING_DATA_LEN: usize = 0x50;
pub const COLOR_DATA_LEN: usize = 0x20;

impl TimingData {
    pub const INTERLACED: u32 = 1;
    pub const SPLIT: u32 = 2;

    pub fn encode(&self) -> [u8; TIMING_DATA_LEN] {
        let mut b = [0u8; TIMING_DATA_LEN];
        put32(&mut b, 0, self.flags);
        self.horizontal.encode(&mut b[0x04..0x24]);
        self.vertical.encode(&mut b[0x24..0x44]);
        put32(&mut b, 0x44, self.pixel_clock_hz);
        put32(&mut b, 0x48, self.aspect_ratio);
        put32(&mut b, 0x4c, self.scan_information);
        b
    }
    pub fn decode(b: &[u8]) -> Option<Self> {
        let b = b.get(..TIMING_DATA_LEN)?;
        Some(Self {
            flags: u32le(b, 0),
            horizontal: Axis::decode(&b[0x04..0x24]),
            vertical: Axis::decode(&b[0x24..0x44]),
            pixel_clock_hz: u32le(b, 0x44),
            aspect_ratio: u32le(b, 0x48),
            scan_information: u32le(b, 0x4c),
        })
    }
    /// Refresh in millihertz from the vertical 16.16 sync rate.
    pub fn refresh_mhz(&self) -> u32 {
        (u64::from(self.vertical.precise_sync_rate) * 1000 >> 16) as u32
    }
}

/// The binary colour record (`0x20` bytes) of `A364`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColorData {
    pub depth: u32,
    pub pixel_encoding: u32,
    pub dynamic_range: u32,
    pub colorimetry: u32,
    pub eotf: u32,
    pub supports_dsc: u32,
    pub tail: [u32; 2],
}

impl ColorData {
    pub fn encode(&self) -> [u8; COLOR_DATA_LEN] {
        let mut b = [0u8; COLOR_DATA_LEN];
        let f = [self.depth, self.pixel_encoding, self.dynamic_range, self.colorimetry, self.eotf, self.supports_dsc, self.tail[0], self.tail[1]];
        for (i, v) in f.iter().enumerate() {
            put32(&mut b, i * 4, *v);
        }
        b
    }
    pub fn decode(b: &[u8]) -> Option<Self> {
        let b = b.get(..COLOR_DATA_LEN)?;
        let w = |i: usize| u32le(b, i * 4);
        Some(Self { depth: w(0), pixel_encoding: w(1), dynamic_range: w(2), colorimetry: w(3), eotf: w(4), supports_dsc: w(5), tail: [w(6), w(7)] })
    }
}

/// A source or destination rectangle of a swap layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwapRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

pub const SWAP_REC_LEN: usize = 0x588;
/// Spans a host leaves at `0xff` in a fresh swap record: at fixed offsets from its start...
pub const SWAP_REC_FF_HEAD: [(usize, usize); 6] = [(0xfc, 0x10), (0x35e, 0x30), (0x3e6, 8), (0x406, 4), (0x40e, 4), (0x41a, 8)];
/// ... and at fixed distances before its end, which moves with the firmware build (§10.4.1).
pub const SWAP_REC_FF_TAIL: [(usize, usize); 4] = [(0x5c, 0x10), (0x4b, 8), (0x42, 8), (0x39, 8)];

/// The swap record heading `A407` / `A408`: `0x588` bytes, or `0x560` on `AppleDCP-1041.61.1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwapRec {
    pub swap_id: u32,
    pub surface_ids: [u32; 4],
    pub src: [SwapRect; 4],
    pub dst: [SwapRect; 4],
    /// Layer bitmask: layer 0 is bit 0.
    pub enabled: u32,
    pub completed: u32,
    /// `9` marks an idle buffer.
    pub intent: u32,
    /// `8` never promotes to the screen on `D590`.
    pub swap_type: u32,
    /// Asks the DCP to map the layers' `dcp_iova`s.
    pub map_dcp: bool,
}

impl SwapRec {
    pub const ENABLED: usize = 0x14c;
    pub const MAP_DCP: usize = 0x353;

    /// One full-screen layer showing surface `surface_id`.
    pub fn single(swap_id: u32, surface_id: u32, w: u32, h: u32) -> Self {
        Self::scaled(swap_id, surface_id, w, h, w, h)
    }

    /// One full-screen layer scaling surface `surface_id` (`src_w x src_h`) onto (`dst_w x dst_h`)
    /// through the DCP's native hardware scaler (e.g. 4K `3840x2160` -> `1920x1080` 2x downscale).
    pub fn scaled(swap_id: u32, surface_id: u32, src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Self {
        let mut r = Self { swap_id, enabled: 1, map_dcp: true, ..Self::default() };
        r.surface_ids[0] = surface_id;
        r.src[0] = SwapRect { x: 0, y: 0, w: src_w, h: src_h };
        r.dst[0] = SwapRect { x: 0, y: 0, w: dst_w, h: dst_h };
        r
    }

    /// Fills `b`, the whole record; its length is the firmware build's record length.
    fn encode_into(&self, b: &mut [u8]) {
        let len = b.len();
        for (at, n) in SWAP_REC_FF_HEAD.into_iter().chain(SWAP_REC_FF_TAIL.map(|(back, n)| (len - back, n))) {
            b[at..at + n].fill(0xff);
        }
        put32(b, 0x98, self.swap_id);
        for i in 0..4 {
            put32(b, 0x9c + i * 4, self.surface_ids[i]);
            for (base, r) in [(0xac, self.src[i]), (0x10c, self.dst[i])] {
                let at = base + i * 16;
                for (j, v) in [r.x, r.y, r.w, r.h].into_iter().enumerate() {
                    put32(b, at + j * 4, v);
                }
            }
        }
        put32(b, Self::ENABLED, self.enabled);
        put32(b, 0x150, self.completed);
        put32(b, 0x17c, self.intent);
        put32(b, 0x34c, self.swap_type);
        b[Self::MAP_DCP] = u8::from(self.map_dcp);
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; SWAP_REC_LEN];
        self.encode_into(&mut b);
        b
    }
}

pub const SURFACE_LEN: usize = 0x22c;
/// `'BGRA'`: 8-bit channels, blue first in memory (a little-endian `0xAARRGGBB` word).
pub const FOURCC_BGRA: u32 = 0x4247_5241;
/// `'w30r'`: 10-bit channels.
pub const FOURCC_W30R: u32 = 0x7733_3072;

/// The packed surface description (`0x22c` bytes) of one swap layer: a linear, single-plane
/// surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceContents {
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub alloc_size: u32,
    pub surface_id: u32,
}

impl SurfaceContents {
    /// A linear 32-bit surface; the stride is `width * 4` rounded up to 64 bytes.
    pub fn try_linear(surface_id: u32, width: u32, height: u32, fourcc: u32) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let row = width.checked_mul(4)?;
        let stride = row.checked_next_multiple_of(64)?;
        let alloc_size = stride.checked_mul(height)?;
        Some(Self { fourcc, width, height, stride, alloc_size, surface_id })
    }

    fn encode_into(&self, b: &mut [u8]) {
        b.fill(0xaa);
        (b[0], b[1], b[2]) = (0, 0, 1);
        put32(b, 0x03, 1);
        put32(b, 0x07, 1);
        put32(b, 0x0b, self.fourcc);
        put32(b, 0x0f, 0);
        (b[0x13], b[0x14]) = (0, 0);
        put32(b, 0x15, self.stride);
        b[0x19..0x1b].copy_from_slice(&4u16.to_le_bytes());
        (b[0x1b], b[0x1c]) = (1, 1);
        put32(b, 0x1d, 0);
        put32(b, 0x21, self.width);
        put32(b, 0x25, self.height);
        put32(b, 0x29, self.alloc_size);
        put64(b, 0x2d, 0);
        put32(b, 0x35, self.surface_id);
        b[0x39..0x51].fill(0);
        put64(b, 0x51, 1);
        b[0x59..0x149].fill(0);
        let p = 0x59;
        put32(b, p, self.width);
        put32(b, p + 4, self.height);
        put32(b, p + 8, 0);
        put32(b, p + 0xc, 0);
        put32(b, p + 0x10, self.stride);
        put32(b, p + 0x14, self.alloc_size);
        b[p + 0x18..p + 0x1a].copy_from_slice(&4u16.to_le_bytes());
        (b[p + 0x1a], b[p + 0x1b]) = (1, 1);
        b[p + 0x29] = 0;
        put64(b, 0x149, 1);
        b[0x151..0x1ed].fill(0);
        put64(b, 0x1ed, 0);
        b[0x1f5..0x201].fill(0);
        put32(b, 0x201, 0);
        b[0x205..SURFACE_LEN].fill(0);
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0xaau8; SURFACE_LEN];
        self.encode_into(&mut b);
        b
    }
}

pub const SWAP_SUBMIT_OUT_LEN: usize = 0xc;

/// The swap-submit call of one DCP firmware build (§10.4.1): its selector and the length of the
/// swap record heading the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapLayout {
    pub selector: Selector,
    pub rec_len: usize,
}

impl SwapLayout {
    /// `AppleDCP-1041.61.1`: `A408`, `0xe74` bytes.
    pub const DCP_1041_61: Self = Self { selector: sel::SWAP_SUBMIT_MAIN, rec_len: 0x560 };
    /// `AppleDCP-1041.120.7`: `A408`, `0xe9c` bytes.
    pub const DCP_1041_120: Self = Self { selector: sel::SWAP_SUBMIT_MAIN, rec_len: SWAP_REC_LEN };

    /// The layout of the build that sent `crc` in its DCPLink class-1 word (§7.2). The record of
    /// any other build is not known, and a wrong one stops the firmware.
    pub const fn for_crc(crc: u32) -> Option<Self> {
        match crc {
            0x413e_de0c => Some(Self::DCP_1041_61),
            0x45bc_9ef4 => Some(Self::DCP_1041_120),
            _ => None,
        }
    }

    const fn disp_iova_at(self) -> usize {
        self.rec_len + 4 * SURFACE_LEN
    }

    /// Where the scalar tail starts: after the layers' two address tables.
    const fn tail_at(self) -> usize {
        self.disp_iova_at() + 0x40
    }

    pub const fn input_len(self) -> usize {
        self.tail_at() + 0x24
    }

    /// The bytes that mark a record as presenting a surface and as wanting its completion
    /// reported. Their place in the `0x560` record is not known; that build shows a swap
    /// without them.
    const fn markers(self) -> &'static [usize] {
        if self.rec_len == SWAP_REC_LEN { &[0x51e, 0x570] } else { &[] }
    }
}

/// The swap-submit input for `layout`: the swap record with its presentation timestamps (24 MHz
/// ticks) at `+0x00`/`+0x08`/`+0x10`, four surface slots, the layers' scanout (`dart-disp`) and
/// firmware (`dart-dcp`) addresses, a zero scalar tail and the null flags
/// `[swap, surface 0..3, out_bool, u32_ptr, u32_out]`. None when memory is short.
pub fn try_swap_submit_input(
    layout: SwapLayout,
    rec: &SwapRec,
    surfaces: &[Option<SurfaceContents>; 4],
    disp_iova: [u64; 4],
    dcp_iova: [u64; 4],
    nulls: [u8; 8],
    ts_ticks: u64,
) -> Option<Vec<u8>> {
    let len = layout.input_len();
    let mut b = Vec::new();
    b.try_reserve_exact(len).ok()?;
    b.resize(len, 0);
    rec.encode_into(&mut b[..layout.rec_len]);
    for o in [0usize, 8, 0x10] {
        put64(&mut b, o, ts_ticks);
    }
    for &at in layout.markers() {
        b[at] = 1;
    }
    for (i, s) in surfaces.iter().enumerate() {
        if let Some(s) = s {
            let at = layout.rec_len + i * SURFACE_LEN;
            s.encode_into(&mut b[at..at + SURFACE_LEN]);
        }
    }
    let iova = layout.disp_iova_at();
    for i in 0..4 {
        put64(&mut b, iova + i * 8, disp_iova[i]);
        put64(&mut b, iova + 0x20 + i * 8, dcp_iova[i]);
    }
    let flags = layout.tail_at() + 0x1a;
    b[flags..flags + 8].copy_from_slice(&nulls);
    Some(b)
}

/// `D590`: one swap finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapComplete {
    pub swap_id: u32,
    /// The swap is now on screen.
    pub displayed: bool,
    pub has_data: bool,
}

pub const SWAP_COMPLETE_IN: usize = 0x730;

impl SwapComplete {
    pub fn decode(input: &[u8]) -> Option<Self> {
        if input.len() < SWAP_COMPLETE_IN {
            return None;
        }
        let has_data = input[0x72c] & 1 == 0;
        Some(Self { swap_id: u32le(input, 0), displayed: input[4] & 1 != 0, has_data })
    }
}

/// One renderer publishes completed frames to one display service. Only the
/// service can offer a slot after checking its DMA lifetime in [`SwapTracker`].
pub struct ScanoutExchange<const N: usize = 2>(AtomicU32);

/// Four disjoint slot masks and a round-robin cursor in one atomic word.
/// Only `free` may have multiple bits set. An absent slot belongs to the service.
struct ScanoutSlots {
    free: u32,
    drawing: u32,
    queued: u32,
    claimed: u32,
    next: usize,
}

impl ScanoutSlots {
    fn unpack(word: u32) -> Self {
        Self {
            free: word & 15,
            drawing: (word >> 4) & 15,
            queued: (word >> 8) & 15,
            claimed: (word >> 12) & 15,
            next: (word >> 16) as usize,
        }
    }

    fn pack(self) -> u32 {
        self.free | self.drawing << 4 | self.queued << 8 | self.claimed << 12 | (self.next as u32) << 16
    }
}

impl<const N: usize> ScanoutExchange<N> {
    pub const fn empty() -> Self {
        assert!(N >= 2 && N <= 4);
        Self(AtomicU32::new(0))
    }

    // Replacement and claim must race on the same word. Retry only when
    // another transition made progress, never while waiting for a frame.
    fn update<T>(&self, change: impl Fn(&mut ScanoutSlots) -> Option<T>) -> Option<T> {
        let mut word = self.0.load(Ordering::Acquire);
        loop {
            let mut slots = ScanoutSlots::unpack(word);
            let result = change(&mut slots)?;
            match self.0.compare_exchange(word, slots.pack(), Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(result),
                Err(current) => word = current,
            }
        }
    }

    fn bit(slot: usize) -> Option<u32> { (slot < N).then(|| 1 << slot) }

    /// The service may repeatedly offer every member of its free list.
    /// With two buffers only the single backbuffer may be outstanding.
    pub fn offer(&self, slot: usize) -> bool {
        self.update(|s| {
            let bit = Self::bit(slot)?;
            let busy = s.free | s.drawing | s.queued | s.claimed;
            if busy & bit != 0 || (N == 2 && busy != 0) { return None; }
            s.free |= bit;
            Some(())
        }).is_some()
    }

    pub fn acquire(&self) -> Option<usize> {
        self.update(|s| {
            if s.drawing != 0 || s.free == 0 { return None; }
            // A cancelled slot may still have an encoder reader. Try others first.
            let slot = (0..N).map(|i| (s.next + i) % N).find(|&i| s.free & (1 << i) != 0)?;
            s.drawing = 1 << slot;
            s.free &= !s.drawing;
            s.next = (slot + 1) % N;
            Some(slot)
        })
    }

    pub fn cancel(&self, slot: usize) -> bool {
        self.update(|s| {
            if s.drawing != Self::bit(slot)? { return None; }
            s.free |= s.drawing;
            s.drawing = 0;
            Some(())
        }).is_some()
    }

    /// Only a newer completed draw can release a waiting frame for reuse.
    pub fn queue(&self, slot: usize) -> bool {
        self.update(|s| {
            if s.drawing != Self::bit(slot)? { return None; }
            s.free |= s.queued;
            s.queued = s.drawing;
            s.drawing = 0;
            Some(())
        }).is_some()
    }

    /// Snapshot for diagnostics. Use [`Self::take_queued`] before posting.
    pub fn queued(&self) -> Option<usize> {
        let mask = ScanoutSlots::unpack(self.0.load(Ordering::Acquire)).queued;
        (mask != 0).then(|| mask.trailing_zeros() as usize)
    }

    /// Claim the latest frame when ready to submit it to DCP.
    pub fn take_queued(&self) -> Option<usize> {
        self.update(|s| {
            if s.claimed != 0 || s.queued == 0 { return None; }
            s.claimed = s.queued;
            s.queued = 0;
            Some(s.claimed.trailing_zeros() as usize)
        })
    }

    /// Take every offered slot back before the swapchain changes. Fails while the renderer
    /// draws or a completed frame still waits to be posted.
    pub fn withdraw(&self) -> bool {
        self.update(|s| {
            if s.drawing | s.queued | s.claimed != 0 { return None; }
            s.free = 0;
            s.next = 0;
            Some(())
        }).is_some()
    }

    /// Return the claim to service ownership. Only a later [`Self::offer`]
    /// after retirement can make a posted slot drawable again.
    pub fn finish(&self, slot: usize) -> bool {
        self.update(|s| {
            let bit = Self::bit(slot)?;
            if s.claimed == bit {
                s.claimed = 0;
            } else if N == 2 && s.queued == bit {
                // A single backbuffer cannot be replaced between queued() and finish().
                s.queued = 0;
            } else {
                return None;
            }
            Some(())
        }).is_some()
    }
}

/// Framebuffers by swap, under the rule that the DCP may scan a buffer until a later swap
/// replaces it on screen or the display is torn down.
///
/// `T` is the caller's handle for a buffer's memory and mappings. [`SwapTracker::take_retired`]
/// hands back only buffers a displayed successor superseded; everything else stays until
/// [`SwapTracker::drain_after_teardown`].
#[derive(Clone, Debug)]
pub struct SwapTracker<T> {
    /// The newest swap ID handed to [`Self::submit`]; `A406` IDs only grow within a session.
    newest: u32,
    submitted: Vec<(u32, T)>,
    displayed: Option<(u32, T)>,
    /// Completed without reaching the screen, aborted or expired: not provably idle, kept until
    /// a later displayed `D590` of their own or teardown.
    parked: Vec<(u32, T)>,
    retired: Vec<T>,
    pub completions: u32,
    pub aborts: u32,
    /// Swaps given up on by [`Self::expire`].
    pub expired: u32,
    pub unknown: u32,
}

impl<T> Default for SwapTracker<T> {
    fn default() -> Self {
        Self { newest: 0, submitted: Vec::new(), displayed: None, parked: Vec::new(), retired: Vec::new(), completions: 0, aborts: 0, expired: 0, unknown: 0 }
    }
}

impl<T> SwapTracker<T> {
    /// True for an ID newer than every one submitted, so it cannot alias a buffer the DCP may
    /// still scan, whether in flight, parked or on screen.
    pub fn can_submit(&self, swap_id: u32) -> bool {
        swap_id > self.newest
    }
    /// Pre-reserves bookkeeping capacity so [`Self::submit`], [`Self::complete`], and
    /// [`Self::abort`] cannot allocate after an `A408` doorbell is posted, even if all pending
    /// swaps retire or abort together.
    pub fn try_reserve(&mut self) -> bool {
        let worst_case = self.submitted.len() + 1;
        self.submitted.try_reserve(1).is_ok()
            && self.parked.try_reserve(worst_case).is_ok()
            && self.retired.try_reserve(worst_case).is_ok()
    }
    pub fn submit(&mut self, swap_id: u32, buffer: T) -> Result<(), T> {
        if !self.can_submit(swap_id) || !self.try_reserve() {
            return Err(buffer);
        }
        self.newest = swap_id;
        self.submitted.push((swap_id, buffer));
        Ok(())
    }
    /// A `D590`. Returns whether the swap was ours. A parked swap's late displayed `D590` puts
    /// it on screen unless a newer swap is there already.
    pub fn complete(&mut self, swap_id: u32, displayed: bool) -> bool {
        self.completions += 1;
        let entry = match self.submitted.iter().position(|(id, _)| *id == swap_id) {
            Some(i) => self.submitted.remove(i),
            None => {
                let Some(i) = self.parked.iter().position(|(id, _)| *id == swap_id) else {
                    self.unknown += 1;
                    return false;
                };
                if !displayed || self.displayed().is_some_and(|on| on > swap_id) {
                    return true;
                }
                self.parked.remove(i)
            }
        };
        if displayed {
            if let Some((_, old)) = self.displayed.replace(entry) {
                self.retired.push(old);
            }
        } else {
            self.parked.push(entry);
        }
        true
    }
    /// A `D593`: the swap will not be shown, but its buffer was handed over: keep it.
    pub fn abort(&mut self, swap_id: u32) {
        self.aborts += 1;
        if let Some(i) = self.submitted.iter().position(|(id, _)| *id == swap_id) {
            let entry = self.submitted.remove(i);
            self.parked.push(entry);
        }
    }
    /// Gives up on the oldest swap in flight, whose `D590` is overdue, and returns its ID. Its
    /// buffer is parked as if aborted, since the DCP may still scan it.
    pub fn expire(&mut self) -> Option<u32> {
        if self.submitted.is_empty() {
            return None;
        }
        let entry = self.submitted.remove(0);
        let id = entry.0;
        self.parked.push(entry);
        self.expired += 1;
        Some(id)
    }
    pub fn displayed(&self) -> Option<u32> {
        self.displayed.as_ref().map(|(id, _)| *id)
    }
    /// The buffer the DCP scans out now.
    pub fn on_screen(&self) -> Option<&T> {
        self.displayed.as_ref().map(|(_, buffer)| buffer)
    }
    pub fn pending(&self) -> usize {
        self.submitted.len()
    }
    /// Buffers the DCP may still read.
    pub fn outstanding(&self) -> usize {
        self.submitted.len() + self.parked.len() + usize::from(self.displayed.is_some())
    }
    pub fn pop_retired(&mut self) -> Option<T> {
        (!self.retired.is_empty()).then(|| self.retired.remove(0))
    }
    pub fn take_retired(&mut self) -> Vec<T> {
        self.retired.drain(..).collect()
    }
    /// Hands every retained or in-flight buffer to `f` in place without allocating, once the
    /// display is off, the RTKit endpoint quiesced, and both DARTs released without a fault.
    /// Never call it on any other path.
    pub fn drain_after_teardown(&mut self, mut f: impl FnMut(T)) {
        for item in self.retired.drain(..) {
            f(item);
        }
        for (_, item) in self.submitted.drain(..) {
            f(item);
        }
        for (_, item) in self.parked.drain(..) {
            f(item);
        }
        if let Some((_, item)) = self.displayed.take() {
            f(item);
        }
    }
}

/// What the display owner must report about its presents, so a display never stops silently:
/// why they are held, once per change, and a swap whose `D590` is overdue.
///
/// The owner logs and recovers; this decides when.
#[derive(Clone, Debug)]
pub struct PresentWatch {
    overdue_ns: u64,
    held: Option<&'static str>,
    /// The newest swap posted and when.
    posted: Option<(u32, u64)>,
    /// An overdue swap was reported while the monitor was unplugged.
    unplugged: bool,
}

/// [`PresentWatch::check`]'s verdict on the swap in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapWait {
    /// Nothing is in flight, or its `D590` is not overdue, or there is nothing newer to show.
    OnTime,
    /// Overdue while the monitor is unplugged: reported once, then waited for.
    Unplugged { swap_id: u32, waited_ns: u64 },
    /// Overdue while a newer frame waits: give up on it.
    Overdue { swap_id: u32, waited_ns: u64 },
}

impl PresentWatch {
    pub const fn new(overdue_ns: u64) -> Self {
        Self { overdue_ns, held: None, posted: None, unplugged: false }
    }

    /// Notes why presents are held on this pass (`None`: they go). On a change, returns why
    /// they were held before.
    pub fn hold(&mut self, reason: Option<&'static str>) -> Option<Option<&'static str>> {
        (reason != self.held).then(|| core::mem::replace(&mut self.held, reason))
    }

    /// A swap was posted at `now`.
    pub fn posted(&mut self, swap_id: u32, now: u64) {
        self.posted = Some((swap_id, now));
        self.unplugged = false;
    }

    /// Weighs the newest swap while `in_flight`; `frame_waiting` when the renderer has a newer
    /// frame, `unplugged` when the monitor's hot-plug state says it is gone.
    pub fn check(&mut self, now: u64, in_flight: bool, frame_waiting: bool, unplugged: bool) -> SwapWait {
        let Some((swap_id, at)) = self.posted.filter(|_| in_flight) else {
            self.posted = None;
            return SwapWait::OnTime;
        };
        let waited_ns = now.wrapping_sub(at);
        if waited_ns < self.overdue_ns {
            return SwapWait::OnTime;
        }
        if unplugged {
            return if core::mem::replace(&mut self.unplugged, true) { SwapWait::OnTime } else { SwapWait::Unplugged { swap_id, waited_ns } };
        }
        if !frame_waiting {
            return SwapWait::OnTime;
        }
        self.posted = None;
        SwapWait::Overdue { swap_id, waited_ns }
    }
}

/// `(color_id, timing_id)` as `A413` takes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeIds {
    pub color_id: u32,
    pub timing_id: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeSwitchCause {
    /// Earlier swaps never drained, so `A413` was not sent.
    Busy,
    /// The DCP refused `A413`.
    Refused,
    /// No frame was displayed in the new mode.
    NoSignal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeSwitchResult {
    Applied,
    /// The previous mode is on screen.
    RolledBack(ModeSwitchCause),
    /// The previous mode was asked for again, but no frame proved it on screen.
    Lost(ModeSwitchCause),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeSwitchStep {
    /// Keep servicing the DCP and step again.
    Wait,
    /// Send `A413` and report its verdict with [`ModeSwitch::mode_set`].
    SetMode(ModeIds),
    /// Post one frame, of the target swapchain or of the previous one, and report the swap
    /// with [`ModeSwitch::frame_posted`].
    PostFrame { target: bool },
    Done(ModeSwitchResult),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwitchState {
    Drain { until: Option<u64> },
    SendMode { back: bool },
    ModeSent { back: bool },
    Settle { back: bool, until: u64 },
    SendFrame { back: bool },
    FrameSent { back: bool },
    Show { back: bool, swap: u32, until: u64 },
    Done(ModeSwitchResult),
}

/// The order of a mode change on a live display, and of its undo.
///
/// Drain the swaps in flight, `A413` the target, let the link settle, post a frame and wait
/// for its `D590`. A refused `A413`, a frame that cannot be posted or one that is not displayed
/// in time sends `A413` for the previous mode and proves that one with a displayed frame.
/// The owner does the calls; this decides which comes next.
#[derive(Clone, Debug)]
pub struct ModeSwitch {
    previous: ModeIds,
    target: ModeIds,
    resized: bool,
    settle_ns: u64,
    frame_ns: u64,
    state: SwitchState,
    cause: ModeSwitchCause,
    /// A target-mode swap the DCP still owes when the undo began.
    stale: Option<u32>,
}

impl ModeSwitch {
    /// `resized`: a frame posted for the target is no frame of the previous mode, being of
    /// another swapchain or scaled to another output size.
    /// `settle_ns` follows each accepted `A413`; `frame_ns` bounds the drain and each `D590`.
    pub fn new(previous: ModeIds, target: ModeIds, resized: bool, settle_ns: u64, frame_ns: u64) -> Self {
        Self { previous, target, resized, settle_ns, frame_ns, state: SwitchState::Drain { until: None }, cause: ModeSwitchCause::Busy, stale: None }
    }

    /// A target-mode swap that never completed; after [`ModeSwitchResult::Lost`] it stays
    /// with the DCP.
    pub fn stale_swap(&self) -> Option<u32> {
        self.stale
    }

    fn reached(now_ns: u64, at: u64) -> bool {
        now_ns.wrapping_sub(at) < 1 << 63
    }

    pub fn step(&mut self, now_ns: u64, pending_swaps: usize) -> ModeSwitchStep {
        match self.state {
            SwitchState::Drain { until } => {
                if pending_swaps == 0 {
                    self.state = SwitchState::ModeSent { back: false };
                    return ModeSwitchStep::SetMode(self.target);
                }
                let until = until.unwrap_or(now_ns.wrapping_add(self.frame_ns));
                self.state = if Self::reached(now_ns, until) {
                    SwitchState::Done(ModeSwitchResult::RolledBack(ModeSwitchCause::Busy))
                } else {
                    SwitchState::Drain { until: Some(until) }
                };
            }
            SwitchState::Settle { back, until } if Self::reached(now_ns, until) => match self.stale.filter(|_| back) {
                // The DCP may still show the late target frame in the restored mode.
                Some(swap) => self.state = SwitchState::Show { back, swap, until: now_ns.wrapping_add(self.frame_ns) },
                None => self.state = SwitchState::SendFrame { back },
            },
            SwitchState::Show { back: true, until, .. } if Self::reached(now_ns, until) => {
                self.state = SwitchState::Done(ModeSwitchResult::Lost(self.cause));
            }
            SwitchState::Show { back: false, swap, until } if Self::reached(now_ns, until) => {
                self.cause = ModeSwitchCause::NoSignal;
                self.stale = Some(swap);
                self.state = SwitchState::SendMode { back: true };
            }
            _ => {}
        }
        match self.state {
            SwitchState::SendMode { back } => {
                self.state = SwitchState::ModeSent { back };
                ModeSwitchStep::SetMode(if back { self.previous } else { self.target })
            }
            SwitchState::SendFrame { back } => {
                self.state = SwitchState::FrameSent { back };
                ModeSwitchStep::PostFrame { target: !back }
            }
            SwitchState::Done(result) => ModeSwitchStep::Done(result),
            _ => ModeSwitchStep::Wait,
        }
    }

    /// The verdict of the `A413` a [`ModeSwitchStep::SetMode`] asked for.
    pub fn mode_set(&mut self, accepted: bool, now_ns: u64) {
        let SwitchState::ModeSent { back } = self.state else { return };
        self.state = match (accepted, back) {
            (true, _) => SwitchState::Settle { back, until: now_ns.wrapping_add(self.settle_ns) },
            (false, false) => {
                self.cause = ModeSwitchCause::Refused;
                SwitchState::SendMode { back: true }
            }
            (false, true) => SwitchState::Done(ModeSwitchResult::Lost(self.cause)),
        };
    }

    /// The swap a [`ModeSwitchStep::PostFrame`] posted, or `None` if no frame could be posted.
    pub fn frame_posted(&mut self, swap_id: Option<u32>, now_ns: u64) {
        let SwitchState::FrameSent { back } = self.state else { return };
        self.state = match (swap_id, back) {
            (Some(swap), _) => SwitchState::Show { back, swap, until: now_ns.wrapping_add(self.frame_ns) },
            (None, false) => {
                self.cause = ModeSwitchCause::NoSignal;
                SwitchState::SendMode { back: true }
            }
            (None, true) => SwitchState::Done(ModeSwitchResult::Lost(self.cause)),
        };
    }

    /// A `D590` with its displayed flag, or a `D593` as never displayed.
    pub fn swap_event(&mut self, swap_id: u32, displayed: bool) {
        let was_stale = self.stale == Some(swap_id);
        if was_stale {
            self.stale = None;
        }
        let SwitchState::Show { back, swap, .. } = self.state else { return };
        if swap != swap_id {
            return;
        }
        self.state = match (back, displayed) {
            (false, true) => SwitchState::Done(ModeSwitchResult::Applied),
            (false, false) => {
                self.cause = ModeSwitchCause::NoSignal;
                SwitchState::SendMode { back: true }
            }
            // The late target frame shows the restored mode works. Resized, a frame of the
            // previous mode has to replace it; undisplayed, one has to prove it.
            (true, true) if !(was_stale && self.resized) => SwitchState::Done(ModeSwitchResult::RolledBack(self.cause)),
            (true, _) if was_stale => SwitchState::SendFrame { back: true },
            (true, _) => SwitchState::Done(ModeSwitchResult::Lost(self.cause)),
        };
    }
}

/// Spec §8.2 documents XML plists (NUL-terminated); t8132 also streams OSSerializeBinary (`0xd3`).
fn plist_payload(data: &[u8]) -> &[u8] {
    if data.starts_with(&[0xd3, 0x00, 0x00, 0x00]) {
        data
    } else {
        &data[..data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1)]
    }
}

/// A property being streamed through `D127`..`D129`.
struct Staging {
    data: Vec<u8>,
    /// Tracks which bytes in `0..data.len()` have been written by `D128` chunks.
    written_bitmap: Vec<u64>,
    covered: usize,
}

impl Staging {
    fn new(total: usize) -> Option<Self> {
        let words = total.div_ceil(64);
        let mut data = Vec::new();
        data.try_reserve_exact(total).ok()?;
        data.resize(total, 0);
        let mut written_bitmap = Vec::new();
        written_bitmap.try_reserve_exact(words).ok()?;
        written_bitmap.resize(words, 0);
        Some(Self { data, written_bitmap, covered: 0 })
    }

    fn write_chunk(&mut self, offset: usize, chunk: &[u8]) -> bool {
        let Some(end) = offset.checked_add(chunk.len()) else { return false };
        if end > self.data.len() {
            return false;
        }
        self.data[offset..end].copy_from_slice(chunk);
        for idx in offset..end {
            let word = idx >> 6;
            let bit = 1u64 << (idx & 63);
            if self.written_bitmap[word] & bit == 0 {
                self.written_bitmap[word] |= bit;
                self.covered += 1;
            }
        }
        true
    }

    fn is_complete(&self) -> bool {
        if self.covered == self.data.len() {
            return true;
        }
        // DCP allocates `total = len + 1` in `D127` for a NUL-terminated XML plist and streams only
        // `[0..total - 1]` via `D128`, leaving the pre-zeroed trailing byte as `\0`.
        let Some(last) = self.data.len().checked_sub(1) else { return false };
        self.data.len() >= 2
            && self.covered == last
            && (self.written_bitmap[last >> 6] & (1u64 << (last & 63))) == 0
    }
}

/// A DART-mapped relay buffer returned to DCP on `D451` (`MemDescRelay::allocate_buffer`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelayBuffer {
    pub iova: u64,
    pub size: u64,
    pub id: u64,
}

/// Allocator hook for `D451` (`(options, size, align) -> Option<RelayBuffer>`).
pub type AllocRelayFn = Box<dyn FnMut(u32, u64, u32) -> Option<RelayBuffer>>;

/// Everything the DCP told the AP through callbacks, and the policy answering them.
pub struct IomfbState {
    log: LogFn,
    alloc_relay: Option<AllocRelayFn>,
    relay_buffers: Vec<(u32, u64, u64)>,
    pub callbacks: u32,
    pub booted: bool,
    pub power_on_signals: u32,
    pub power_off_signals: u32,
    pub dart_on_signals: u32,
    /// `D576`.
    pub power_state: Option<(bool, bool)>,
    /// `D572`.
    pub dart_power: Option<(bool, bool)>,
    /// `active_generation` when `D002` or `D576(false, false)` was recorded.
    pub power_off_generation: Option<u32>,
    /// `active_generation` when `D572(false, false)` was recorded.
    pub dart_off_generation: Option<u32>,
    /// `D575`: the hot-plug state word.
    pub hotplug: Option<u64>,
    pub hw_boot: Option<HwBoot>,
    pub timings: Vec<Timing>,
    /// Per-timing nested `ColorModes` (parallel to [`Self::timings`]), empty when not exported.
    pub timing_color_modes: Vec<Vec<ColorMode>>,
    pub colors: Vec<ColorMode>,
    /// `TimingElements` exports seen (an export can be empty).
    pub timing_exports: u32,
    pub color_exports: u32,
    /// True once any property/mode transfer (`D127` failure or `TimingElements`/`ColorElements` `D129`) was attempted.
    pub mode_export_attempted: bool,
    /// Bumped by every mode export attempt, so a caller holding modes it read earlier can tell
    /// whether they are still current.
    pub mode_generation: u32,
    /// Set by [`Self::begin_shutdown`]: the display is being torn down and must not boot again.
    pub shutting_down: bool,
    /// Other properties streamed: key and byte length.
    pub other_props: Vec<(String, usize)>,
    /// The monitor's identity, from the latest `DisplayAttributes` or raw EDID property that
    /// carried one.
    pub identity: Option<DisplayIdentity>,
    staging: Option<Staging>,
    /// Swap completions not yet taken by [`IomfbState::take_swap_events`].
    pub swap_events: Vec<SwapEvent>,
    /// True if a swap submit failed after it posted while a `D590`/`D593` for its swap had
    /// already arrived, or a swap event was lost to a full queue: that swap's fate is unknown.
    pub ambiguous_swap_abort: bool,
    /// True once a hardware fault has been observed on the port/DART.
    pub dart_faulted: bool,
    /// True once a lifecycle or swap callback was rejected malformed and could not be accounted for.
    pub lifecycle_fault: bool,
    /// Incremented whenever the display enters or signals active/power-on state.
    pub active_generation: u32,
    pub unknown: u32,
}

/// `D590` / `D593` / `D581` as they arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapEvent {
    Complete(SwapComplete),
    Aborted(u32),
    HeadOfLine(u32),
}

impl SwapEvent {
    pub fn swap_id(self) -> u32 {
        match self {
            Self::Complete(c) => c.swap_id,
            Self::Aborted(id) | Self::HeadOfLine(id) => id,
        }
    }
}

impl Default for IomfbState {
    fn default() -> Self {
        Self::new(no_log)
    }
}

impl IomfbState {
    pub fn new(log: LogFn) -> Self {
        Self {
            log, alloc_relay: None, relay_buffers: Vec::new(), callbacks: 0, booted: false, power_on_signals: 0, power_off_signals: 0, dart_on_signals: 0, power_state: None, dart_power: None,
            power_off_generation: None, dart_off_generation: None,
            hotplug: None, hw_boot: None, timings: Vec::new(), timing_color_modes: Vec::new(), colors: Vec::new(), timing_exports: 0, color_exports: 0,
            mode_export_attempted: false, mode_generation: 0, shutting_down: false,
            other_props: Vec::new(), identity: None, staging: None, swap_events: Vec::new(), ambiguous_swap_abort: false,
            dart_faulted: false, lifecycle_fault: false, active_generation: 0, unknown: 0,
        }
    }

    pub fn set_relay_allocator(&mut self, f: AllocRelayFn) {
        self.alloc_relay = Some(f);
    }

    pub fn take_swap_events(&mut self) -> Vec<SwapEvent> {
        core::mem::take(&mut self.swap_events)
    }

    /// The modes of the current export a user can pick, see [`enumerated_modes`].
    pub fn enumerated_modes(&self) -> Vec<EnumeratedAppleMode> {
        enumerated_modes(&self.timings, &self.timing_color_modes, &self.colors)
    }

    /// Keeps the identity a `DisplayAttributes` property carries and logs its key schema.
    fn read_display_attributes(&mut self, data: &[u8]) {
        match plist::parse(plist_payload(data)) {
            Ok(root) => {
                let keys = match &root {
                    Value::Dict(kv) => try_dict_schema(kv, 512),
                    _ => try_schema(&root, 512),
                };
                let identity = identity_from_plist(&root);
                (self.log)(format_args!("D129 DisplayAttributes: schema: {} identity: {identity:?}", keys.as_deref().unwrap_or("<oom>")));
                if identity.is_some() {
                    self.identity = identity;
                }
            }
            Err(e) => (self.log)(format_args!("D129 DisplayAttributes: unparsed ({e:?})")),
        }
    }

    /// Discards queued swap events for `swap_id` before posting a new submission with that ID.
    pub fn discard_swap_events(&mut self, swap_id: u32) {
        self.swap_events.retain(|ev| ev.swap_id() != swap_id);
    }

    /// Clears cached off indications without invalidating `active_generation` (so a cold-start
    /// unpowered session stays eligible while any ordinary path must observe fresh teardown off
    /// callbacks after `A473(off)` posts).
    pub fn clear_off_evidence(&mut self) {
        self.power_state = None;
        self.dart_power = None;
        self.power_off_generation = None;
        self.dart_off_generation = None;
    }

    /// Invalidates cached off indications whenever the display signals active/power-on state.
    pub fn mark_active(&mut self) {
        self.active_generation = self.active_generation.wrapping_add(1);
        self.clear_off_evidence();
    }

    /// Marks the start of teardown: a later `D121` is refused as a lifecycle fault (§8.4).
    pub fn begin_shutdown(&mut self) {
        self.shutting_down = true;
    }

    /// Records a mode export attempt, which invalidates modes read before it.
    fn mode_attempt(&mut self) {
        self.mode_export_attempted = true;
        self.mode_generation = self.mode_generation.wrapping_add(1);
        self.mark_active();
    }

    fn reject_lifecycle(&mut self, status: u16) -> u16 {
        self.mark_active();
        self.lifecycle_fault = true;
        status
    }

    /// True if a `D127` property transfer is still open awaiting `D129`.
    pub fn has_staged_property(&self) -> bool {
        self.staging.is_some()
    }

    /// Calls `selector` through `link`, answering callbacks meanwhile.
    pub fn call<P: LinkPort>(&mut self, link: &mut DcpLink<P>, selector: Selector, input: &[u8], output_len: usize) -> Result<Vec<u8>, LinkError> {
        link.call(selector, input, output_len, self)
    }

    /// Calls `selector` after draining queued mailbox words and rejecting unexpected ACKs.
    pub fn call_guarded<P: LinkPort>(&mut self, link: &mut DcpLink<P>, selector: Selector, input: &[u8], output_len: usize) -> Result<Vec<u8>, LinkError> {
        let mut posted = false;
        link.call_guarded(selector, input, output_len, self, |_| true, &mut posted)
    }

    /// Calls `selector` on the dedicated terminal teardown stream (`STREAMS - 1`).
    pub fn call_guarded_terminal<P: LinkPort>(&mut self, link: &mut DcpLink<P>, selector: Selector, input: &[u8], output_len: usize) -> Result<Vec<u8>, LinkError> {
        let mut posted = false;
        link.call_guarded_terminal(selector, input, output_len, self, |_| true, &mut posted)
    }

    /// Like [`Self::call_guarded`], running `should_send` immediately before the call word posts.
    pub fn call_guarded_on_drained<P: LinkPort>(
        &mut self,
        link: &mut DcpLink<P>,
        selector: Selector,
        input: &[u8],
        output_len: usize,
        should_send: impl FnMut(&mut Self) -> bool,
    ) -> Result<Vec<u8>, LinkError> {
        let mut posted = false;
        link.call_guarded(selector, input, output_len, self, should_send, &mut posted)
    }

    /// Calls `A408` after draining `link` up to the send doorbell, clearing pre-send swap
    /// events for `swap_id` and invalidating cached off states immediately prior to send.
    /// A mode export during the drain (`mode_generation` moved on) cancels the call with
    /// [`LinkError::NotReady`] before it posts.
    /// A `D590` or `D593` for `swap_id` may arrive before the `A408` ACK; it stays queued for
    /// [`Self::take_swap_events`]. Only a call that then fails latches `ambiguous_swap_abort`.
    pub fn call_swap_submit<P: LinkPort>(
        &mut self,
        link: &mut DcpLink<P>,
        swap_id: u32,
        mode_generation: u32,
        input: &[u8],
        output_len: usize,
        posted: &mut bool,
    ) -> Result<Vec<u8>, LinkError> {
        self.call_swap_submit_sel(link, sel::SWAP_SUBMIT_MAIN, swap_id, mode_generation, input, output_len, posted)
    }

    /// Guarded swap submission (`A407` or `A408`), ensuring `mode_generation` has not moved on.
    /// An ACKed submit whose `D590`/`D593` came first is an ordinary fast completion; one that
    /// fails after posting with such an answer already in leaves that swap's fate unknown.
    pub fn call_swap_submit_sel<P: LinkPort>(
        &mut self,
        link: &mut DcpLink<P>,
        selector: Selector,
        swap_id: u32,
        mode_generation: u32,
        input: &[u8],
        output_len: usize,
        posted: &mut bool,
    ) -> Result<Vec<u8>, LinkError> {
        let res = link.call_guarded(
            selector,
            input,
            output_len,
            self,
            |s| {
                if s.mode_generation != mode_generation {
                    return false;
                }
                s.discard_swap_events(swap_id);
                s.mark_active();
                true
            },
            posted,
        );
        if *posted
            && res.is_err()
            && self
                .swap_events
                .iter()
                .any(|ev| matches!(ev, SwapEvent::Complete(c) if c.swap_id == swap_id) || matches!(ev, SwapEvent::Aborted(id) if *id == swap_id))
        {
            self.ambiguous_swap_abort = true;
        }
        res
    }

    /// `D121`: the nested boot sequence `A385 -> A446 -> (A039, A038) -> A103 ->
    /// (A445 -> A104 -> A105) -> A029 -> A468 -> A465`; returns the `A465` answer.
    fn start_hardware_boot<P: LinkPort>(&mut self, link: &mut DcpLink<P>) -> bool {
        let mut hw = HwBoot::default();
        let result = (|| -> Result<(), (Selector, LinkError)> {
            let c = |s: &mut Self, link: &mut DcpLink<P>, which: Selector, input: &[u8], out: usize| s.call(link, which, input, out).map_err(|e| (which, e));
            hw.create_dfb = Some(c(self, link, sel::SET_CREATE_DFB, &calls::set_create_dfb_input(true), 4)?[0] & 1 != 0);
            let dfb = c(self, link, sel::DO_CREATE_DEFAULT_FB, &[], 4)?[0] & 1 != 0;
            if dfb {
                hw.dfb_compression = Some(u32le(&c(self, link, sel::GET_DFB_COMPRESSION_INFO, &calls::get_dfb_compression_info_input(), 8)?, 0));
                hw.dfb_info = Some(u32le(&c(self, link, sel::GET_DFB_INFO, &calls::get_dfb_info_input(), 0x2c)?, 0));
            }
            let frame = calls::size_output(&c(self, link, sel::GET_CONFIG_FRAME_SIZE, &calls::get_config_frame_size_input(), 8)?);
            hw.config_frame = Some(frame);
            if frame == (0, 0) {
                let size = calls::size_output(&c(self, link, sel::GET_DISPLAY_SIZE, &calls::get_display_size_input(), 8)?);
                hw.display_size = Some(size);
                c(self, link, sel::SET_CONFIG_FRAME_SIZE, &calls::size_input(size.0, size.1), 0)?;
                c(self, link, sel::PROGRAM_CONFIG_FRAME_SIZE, &[], 0)?;
            }
            c(self, link, sel::SETUP_VIDEO_LIMITS, &[], 0)?;
            c(self, link, sel::FLUSH_SUPPORTS_POWER, &calls::flush_supports_power_input(true), 0)?;
            hw.refresh_props = Some(c(self, link, sel::SET_DISPLAY_REFRESH_PROPS, &[], 4)?[0] & 1 != 0);
            Ok(())
        })();
        hw.failed = result.err();
        (self.log)(format_args!("D121 start_hardware_boot: {hw:?}"));
        self.hw_boot = Some(hw);
        hw.refresh_props.unwrap_or(false)
    }

    fn prop_end(&mut self, key: &str) -> bool {
        let mark_attempt = Self::mode_attempt;
        if key == "TimingElements" || key == "ColorElements" {
            mark_attempt(self);
        }
        let Some(st) = self.staging.take() else {
            mark_attempt(self);
            (self.log)(format_args!("D129 {key}: no staged data"));
            return false;
        };
        if !st.is_complete() {
            mark_attempt(self);
            (self.log)(format_args!("D129 {key}: incomplete transfer ({} of {} bytes)", st.covered, st.data.len()));
            return false;
        }
        let data = &st.data;
        let is_timing = key == "TimingElements";
        if !is_timing && key != "ColorElements" {
            if key == "Transport" || key == "DisplayAttributes" {
                let text = core::str::from_utf8(&data[..data.len().min(256)]).unwrap_or("<bin>");
                (self.log)(format_args!("D129 {key}: {} bytes head={:?} raw={:02x?}", data.len(), text, &data[..data.len().min(64)]));
            } else {
                (self.log)(format_args!("D129 {key}: {} bytes", data.len()));
            }
            if key == "DisplayAttributes" {
                self.read_display_attributes(data);
            } else if data.starts_with(&EDID_HEADER) {
                if let Some(identity) = identity_from_edid(data) {
                    (self.log)(format_args!("D129 {key}: raw EDID identity: {identity:?}"));
                    self.identity = Some(identity);
                }
            }
            if let Some(slot) = self.other_props.iter_mut().find(|(k, _)| k == key) {
                slot.1 = data.len();
            } else if self.other_props.len() < 64 {
                if self.other_props.try_reserve(1).is_err() {
                    mark_attempt(self);
                    return false;
                }
                let mut owned_key = String::new();
                if owned_key.try_reserve_exact(key.len()).is_err() {
                    mark_attempt(self);
                    return false;
                }
                owned_key.push_str(key);
                self.other_props.push((owned_key, data.len()));
            }
            return true;
        }
        match plist::parse(plist_payload(data)) {
            Ok(root) if root.as_array().is_some() => {
                let count = root.as_array().map_or(0, |a| a.len());
                let sc = try_schema(&root, 256);
                (self.log)(format_args!("D129 {key}: {} bytes, {} elements, schema: {}", data.len(), count, sc.as_deref().unwrap_or("<oom>")));
                if is_timing {
                    let Some(timings) = try_timings_from_plist(&root) else {
                        (self.log)(format_args!("D129 {key}: out of memory collecting timings"));
                        return false;
                    };
                    let timing_colors = try_timing_color_modes_from_plist(&root).unwrap_or_default();
                    self.timing_exports += 1;
                    self.timings = timings;
                    self.timing_color_modes = timing_colors;
                } else {
                    let Some(colors) = try_colors_from_plist(&root) else {
                        (self.log)(format_args!("D129 {key}: out of memory collecting colours"));
                        return false;
                    };
                    self.color_exports += 1;
                    self.colors = colors;
                }
                true
            }
            Ok(_) => {
                mark_attempt(self);
                (self.log)(format_args!("D129 {key}: {} bytes root is not an array", data.len()));
                false
            }
            Err(e) => {
                mark_attempt(self);
                let head = core::str::from_utf8(&data[..data.len().min(96)]).unwrap_or("<binary>");
                let at = match e {
                    plist::PlistError::Syntax(p) | plist::PlistError::UnknownRef(p) | plist::PlistError::Number(p) => p,
                    _ => 0,
                };
                let lo = at.saturating_sub(24);
                let hi = (at + 48).min(data.len());
                (self.log)(format_args!("D129 {key}: {} bytes unparsed ({e:?}): {head} at={at} ctx={lo}..{hi}:{:02x?}", data.len(), &data[lo..hi]));
                false
            }
        }
    }

    /// Answers one callback (except `D121`, which needs the link).
    fn answer(&mut self, s: Selector, input: &[u8], out: &mut [u8]) -> u16 {
        let set0 = |out: &mut [u8], v: u8| {
            out.fill(0);
            if let Some(b) = out.first_mut() {
                *b = v;
            }
        };
        let n = s.number().unwrap_or(u16::MAX);
        match &s.bytes() {
            b"D000" => {
                if out.len() < 4 { return LINK_BAD_ARGUMENT; }
                self.booted = true;
                set0(out, 1);
            }
            b"D001" => {
                if out.len() < 4 { return self.reject_lifecycle(LINK_BAD_ARGUMENT); }
                self.power_on_signals += 1;
                // Invalidate cached off indications when DCP signals power-on.
                self.mark_active();
                set0(out, 1);
            }
            b"D002" => {
                self.power_off_signals += 1;
                self.power_off_generation = Some(self.active_generation);
                out.fill(0);
            }
            b"D003" => out.fill(0),
            b"D125" => {
                if input.len() < 0x64 || out.len() < 0x24 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                // Defaults stay: nothing in the EDT overrides them.
                let nvals = (u32le(input, 0x40) as usize).min(8);
                out.fill(0);
                for i in 0..nvals {
                    let v = u32le(input, 0x44 + i * 4);
                    put32(out, i * 4, v);
                }
                (self.log)(format_args!("D125 read_edt_data key=\"{}\" nvals={nvals} def0={:#x} -> not found", KeyBuf::from_input(input, 0, 0x40), u32le(input, 0x44)));
            }
            b"D126" => {
                if input.len() < 0x48 || out.len() < 0x48 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                out.fill(0);
                (self.log)(format_args!("D126 read_edt_string key=\"{}\" -> not found", KeyBuf::from_input(input, 0, 0x40)));
            }
            b"D127" => {
                if self.staging.is_some() {
                    self.mode_attempt();
                }
                if input.len() < 4 || out.len() < 4 {
                    self.mode_attempt();
                    self.staging = None;
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                let total = u32le(input, 0) as usize;
                if total > MAX_PROPERTY {
                    (self.log)(format_args!("D127 prop_start {total} bytes exceeds {MAX_PROPERTY}; refused"));
                    self.mode_attempt();
                    self.staging = None;
                    set0(out, 0);
                } else if let Some(st) = Staging::new(total) {
                    self.staging = Some(st);
                    set0(out, 1);
                } else {
                    (self.log)(format_args!("D127 prop_start {total} bytes allocation failed"));
                    self.mode_attempt();
                    self.staging = None;
                    set0(out, 0);
                }
            }
            b"D128" => {
                if input.len() < PROP_CHUNK_DATA + 8 || out.len() < 4 {
                    self.mode_attempt();
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                let (offset, len) = (u32le(input, PROP_CHUNK_DATA) as usize, u32le(input, PROP_CHUNK_DATA + 4) as usize);
                let ok = match self.staging.as_mut() {
                    Some(st) if len <= PROP_CHUNK_DATA => st.write_chunk(offset, &input[..len]),
                    _ => false,
                };
                if !ok {
                    self.mode_attempt();
                }
                set0(out, u8::from(ok));
            }
            b"D129" => {
                // An unreadable key ends the transfer as a failed export: it may have been a mode.
                let key = (out.len() >= 4).then(|| KeyBuf::from_wire(input, 0, 0x40)).flatten();
                let Some(key) = key else {
                    (self.log)(format_args!("D129 key \"{}\" in={:#x}: malformed", KeyBuf::from_input(input, 0, 0x40), input.len()));
                    self.mode_attempt();
                    self.staging = None;
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                };
                let ok = self.prop_end(key.as_str());
                set0(out, u8::from(ok));
            }
            b"D400" => {
                if input.len() < 0x4c || out.len() < 0xc {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                (self.log)(format_args!("D400 key=\"{}\" -> no table", KeyBuf::from_input(input, 0, 0x40)));
                out.fill(0);
            }
            b"D401" => {
                if input.len() < 0x4c || out.len() < 0xc {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                out.fill(0);
                out[..8].copy_from_slice(&input[0x44..0x4c]);
                (self.log)(format_args!("D401 key=\"{}\" -> default {:#x}, not found", KeyBuf::from_input(input, 0, 0x40), u64le(input, 0x44)));
            }
            b"D408" => {
                if input.len() < 8 || out.len() < 8 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                out.fill(0);
                put64(out, 0, 600_000_000);
                (self.log)(format_args!("D408 getClockFrequency({}) -> 600 MHz", KeyBuf::from_input(input, 0, 4)));
            }
            b"D411" => {
                if input.len() < 0x4c || out.len() < 0xc {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                (self.log)(format_args!("D411 map_device_memory key=\"{}\" -> none", KeyBuf::from_input(input, 0, 0x40)));
                out.fill(0);
            }
            b"D450" => {
                if input.len() < 4 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                let id = u32le(input, 0);
                self.relay_buffers.retain(|&(rid, _, _)| rid != id);
                (self.log)(format_args!("D450 release_mem_desc id={id:#x}"));
                if !out.is_empty() {
                    set0(out, 1);
                }
            }
            b"D451" => {
                if input.len() < 0x14 || out.len() < 0x1c {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                let options = u32le(input, 0);
                let size = u64le(input, 4);
                let align = u32le(input, 0x0c);
                let res = self.alloc_relay.as_mut().and_then(|f| f(options, size, align));
                (self.log)(format_args!("D451 allocate_buffer opts={options:#x} size={size:#x} align={align} -> {res:x?}"));
                out.fill(0);
                if let Some(buf) = res {
                    let id = u32::try_from(buf.id).ok()
                        .filter(|&v| v != 0 && self.relay_buffers.iter().all(|&(eid, _, _)| eid != v))
                        .unwrap_or_else(|| self.relay_buffers.iter().map(|&(eid, _, _)| eid).max().unwrap_or(0).saturating_add(1).max(1));
                    if self.relay_buffers.try_reserve(1).is_ok() {
                        self.relay_buffers.push((id, buf.iova, buf.size));
                        put64(out, 0x00, 0);
                        put64(out, 0x08, buf.iova);
                        put64(out, 0x10, buf.size);
                        put32(out, 0x18, id);
                    }
                }
            }
            b"D572" => {
                if input.len() < 4 || out.len() < 4 {
                    out.fill(0);
                    return self.reject_lifecycle(LINK_BAD_ARGUMENT);
                }
                if self.dart_faulted {
                    self.dart_power = None;
                    put32(out, 0, 1);
                    (self.log)(format_args!("D572 powerUpDART refused: DART fault latched"));
                    return LINK_ERR;
                }
                let state = (input[0] & 1 != 0, input[1] & 1 != 0);
                if state.0 || state.1 {
                    self.dart_on_signals += 1;
                    self.active_generation = self.active_generation.wrapping_add(1);
                    self.power_off_generation = None;
                    self.dart_off_generation = None;
                } else {
                    self.dart_off_generation = Some(self.active_generation);
                }
                self.dart_power = Some(state);
                (self.log)(format_args!("D572 powerUpDART {state:?} -> ok"));
                out.fill(0);
            }
            b"D575" => {
                if input.len() < 0x58 || out.len() < 0x4c {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                let state = u64le(input, 0);
                self.hotplug = Some(state);
                out.fill(0);
                if input[0x54] & 1 == 0 {
                    out[..0x4b].copy_from_slice(&input[8..0x53]);
                }
                (self.log)(format_args!("D575 hotplug state={state:#x}"));
            }
            b"D576" => {
                if input.len() < 4 {
                    return self.reject_lifecycle(LINK_BAD_ARGUMENT);
                }
                let state = (input[0] & 1 != 0, input[1] & 1 != 0);
                if state.0 || state.1 {
                    self.active_generation = self.active_generation.wrapping_add(1);
                    self.power_off_generation = None;
                    self.dart_off_generation = None;
                } else {
                    self.power_off_generation = Some(self.active_generation);
                }
                self.power_state = Some(state);
                (self.log)(format_args!("D576 power state {state:?}"));
            }
            b"D581" => {
                if input.len() < 0xc {
                    return self.reject_lifecycle(LINK_BAD_ARGUMENT);
                }
                if self.swap_events.try_reserve(1).is_err() {
                    self.ambiguous_swap_abort = true;
                    return LINK_ERR;
                }
                self.swap_events.push(SwapEvent::HeadOfLine(u32le(input, 0)));
            }
            b"D582" => {
                if input.len() < 8 || out.len() < 4 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                (self.log)(format_args!("D582 create_default_fb {}x{} -> 1", u32le(input, 0), u32le(input, 4)));
                set0(out, 1);
            }
            b"D590" => {
                let Some(c) = SwapComplete::decode(input) else {
                    (self.log)(format_args!("D590 swap_complete in={:#x}: shorter than the record", input.len()));
                    return self.reject_lifecycle(LINK_BAD_ARGUMENT);
                };
                (self.log)(format_args!("D590 swap_complete id={} displayed={} in={:#x} out={:#x}", c.swap_id, c.displayed, input.len(), out.len()));
                if self.swap_events.try_reserve(1).is_err() {
                    self.ambiguous_swap_abort = true;
                    return LINK_ERR;
                }
                if c.displayed {
                    self.mark_active();
                }
                self.swap_events.push(SwapEvent::Complete(c));
            }
            b"D593" => {
                if input.len() < 4 {
                    return self.reject_lifecycle(LINK_BAD_ARGUMENT);
                }
                let id = u32le(input, 0);
                (self.log)(format_args!("D593 abort_swap id={id}"));
                if self.swap_events.try_reserve(1).is_err() {
                    self.ambiguous_swap_abort = true;
                    return LINK_ERR;
                }
                self.swap_events.push(SwapEvent::Aborted(id));
            }
            _ if (108..=113).contains(&n) || (206..=207).contains(&n) => {
                if out.len() < 4 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                (self.log)(format_args!("{s} in={:#x} out={:#x} raw={:02x?}", input.len(), out.len(), &input[..input.len().min(32)]));
                set0(out, 1);
            }
            _ if (413..=415).contains(&n) || n == 552 || n == 561 || n == 565 => {
                let min_in = match n {
                    413 => 0x1048,
                    552 | 561 => 0x1044,
                    414 => 0x50,
                    415 => 0x4c,
                    _ => 0x48, // 565
                };
                if input.len() < min_in || out.len() < 4 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                let tail_end = input.len().min(if input.len() > 0x1000 { 0xc0 } else { 0x60 });
                let last4 = if input.len() >= 4 { u32le(input, input.len() - 4) } else { 0 };
                let key = KeyBuf::from_input(input, 0, 0x40);
                let def = if n == 415 || n == 565 { u32le(input, 0x44) as u8 & 1 } else if n == 414 { 0 } else { 1 };
                (self.log)(format_args!("{s} key=\"{}\" in={:#x} last={last4:#x} tail={:02x?} -> {def}",
                    key, input.len(), &input[0x40..tail_end]));
                set0(out, def);
            }
            b"D100" => {
                if !out.is_empty() && out.len() < 4 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                set0(out, 0);
            }
            b"D102" => {
                if input.len() < 0x44 || (!out.is_empty() && out.len() < 4) {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                (self.log)(format_args!("{s} key=\"{}\"", KeyBuf::from_input(input, 0, 0x40)));
                set0(out, 0);
            }
            _ if (101..=107).contains(&n) || (122..=124).contains(&n) || n == 300 => {
                if out.len() < 4 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                set0(out, 0);
            }
            b"D563" => {
                if input.len() < 0x4c || out.len() < 4 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                set0(out, 1);
            }
            b"D567" => {
                if input.len() < 0x80 || out.len() < 4 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                set0(out, 1);
            }
            b"D201" => {
                if input.len() < 0xc || out.len() < 0x10 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                let req_id = u64le(input, 0);
                let buf_null = input[0x09] & 1 != 0;
                let found = (!buf_null).then(|| {
                    u32::try_from(req_id).ok().and_then(|id| self.relay_buffers.iter().find(|&&(rid, _, _)| rid == id).copied())
                }).flatten();
                out.fill(0);
                if let Some((id, dva, _)) = found {
                    put32(out, 0x00, id);
                    put64(out, 0x04, dva);
                    put32(out, 0x0c, 0);
                } else {
                    put32(out, 0x00, req_id as u32);
                    put64(out, 0x04, 0);
                    put32(out, 0x0c, 1);
                }
                (self.log)(format_args!("D201 map_piodma id={req_id:#x} null={buf_null} -> {found:x?}"));
            }
            b"D202" => {
                if input.len() < 0x18 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                (self.log)(format_args!("D202 unmap_piodma id={:#x} mapped={:#x} dva={:#x}", u64le(input, 0), u32le(input, 8), u64le(input, 0xc)));
                out.fill(0);
            }
            // Frame-sync properties (§10.4.1): the wider form of later builds wants its request
            // back with three bytes cleared; the `0x50 / 0x4c` form takes a plain yes.
            b"D006" => {
                (self.log)(format_args!("{s} in={:#x} out={:#x}", input.len(), out.len()));
                if input.len() >= 0x50 && out.len() >= 0x50 {
                    out.fill(0);
                    out[..0x50].copy_from_slice(&input[..0x50]);
                    out[0x49..0x4c].fill(0);
                } else {
                    set0(out, 1);
                }
            }
            b"D592" => {
                if input.len() < 0x11 {
                    return self.reject_lifecycle(LINK_BAD_ARGUMENT);
                }
                (self.log)(format_args!("D592 swap_complete_intent_gated id={} {}x{} in={:#x}", u32le(input, 0), u32le(input, 9), u32le(input, 0xd), input.len()));
                out.fill(0);
            }
            b"D134" | b"D594" | b"D595" | b"D598" | b"D599" => out.fill(0),
            b"D114" => {
                if input.len() < 0x1044 || out.len() < 0x1004 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                let value_null = input[0x1040] & 1 != 0;
                out.fill(0);
                if !value_null {
                    out[..0x1000].copy_from_slice(&input[0x40..0x1040]);
                }
                (self.log)(format_args!("D114 passthrough_dict key=\"{}\" null={value_null}", KeyBuf::from_input(input, 0, 0x40)));
            }
            b"D115" => {
                if input.len() < 0x10 || out.len() < 8 {
                    out.fill(0);
                    return LINK_BAD_ARGUMENT;
                }
                (self.log)(format_args!("D115 in=({:#x}, {:#x}) -> (0, 1)", u32le(input, 0), u32le(input, 4)));
                out.fill(0);
                put32(out, 0, 0);
                put32(out, 4, 1);
            }
            _ => {
                self.unknown += 1;
                (self.log)(format_args!("{s} unhandled in={:#x} out={:#x} raw={:02x?} pre_out={:02x?}: zeroed",
                    input.len(), out.len(), &input[..input.len().min(80)], &out[..out.len().min(80)]));
                out.fill(0);
            }
        }
        LINK_OK
    }
}

impl<P: LinkPort> Callbacks<P> for IomfbState {
    fn on_callback(&mut self, link: &mut DcpLink<P>, selector: Selector, input: &[u8], output: &mut [u8]) -> u16 {
        self.callbacks += 1;
        if link.port().faulted() {
            self.dart_faulted = true;
        }
        if selector == sel::START_HARDWARE_BOOT {
            if self.shutting_down {
                (self.log)(format_args!("D121 start_hardware_boot during teardown: refused"));
                output.fill(0);
                return self.reject_lifecycle(LINK_ERR);
            }
            if output.len() < 4 {
                output.fill(0);
                return LINK_BAD_ARGUMENT;
            }
            let ok = self.start_hardware_boot(link);
            output.fill(0);
            output[0] = u8::from(ok);
            return LINK_OK;
        }
        self.answer(selector, input, output)
    }

    fn healthy(&self) -> bool {
        !self.lifecycle_fault && !self.dart_faulted && !self.ambiguous_swap_abort
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dcplink::tests::FakeDcp;
    use crate::dcplink::{RpcRecord, RECORD_HEADER};
    use alloc::format;
    use std::cell::RefCell;

    std::thread_local! { static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) }; }
    fn log(args: fmt::Arguments<'_>) {
        LOG.with(|l| l.borrow_mut().push(format!("{args}")));
    }

    #[test]
    fn call_inputs_match_the_wire_table() {
        assert_eq!(calls::set_power_state_input(true), [1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 1, 0, 0, 0]);
        assert_eq!(calls::set_power_state_input(false), [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 1, 0, 0, 0]);
        assert_eq!(calls::set_digital_out_mode_input(3, 17), [3, 0, 0, 0, 17, 0, 0, 0], "colour first, timing second");
        assert_eq!(calls::link_shutdown_input(false, false), [0, 0, 0xaa, 0xaa]);
        assert_eq!(calls::swap_start_input().len(), 0x10);
        let v = calls::get_video_data_for_ids_input(5, 2);
        assert_eq!((v.len(), u32le(&v, 0x70), u32le(&v, 0x74)), (0x7c, 5, 2));
        let mut out = [0u8; 0xc];
        out[0] = 1;
        out[5..9].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(calls::swap_submit_output(&out), (true, 0, 4), "status is unaligned at +5");
    }

    #[test]
    fn timing_and_color_records_round_trip() {
        let t = TimingData {
            flags: TimingData::INTERLACED,
            horizontal: Axis { total: 2200, active: 1920, sync_width: 44, back_porch: 148, front_porch: 88, precise_sync_rate: 67_500 << 16, sync_polarity: 1, pixel_repetition: 0 },
            vertical: Axis { total: 1125, active: 1080, sync_width: 5, back_porch: 36, front_porch: 4, precise_sync_rate: 60 << 16, sync_polarity: 1, pixel_repetition: 0 },
            pixel_clock_hz: 148_500_000,
            aspect_ratio: 3,
            scan_information: 0,
        };
        let b = t.encode();
        assert_eq!((u32le(&b, 0x04), u32le(&b, 0x08), u32le(&b, 0x24 + 4), u32le(&b, 0x44)), (2200, 1920, 1080, 148_500_000));
        assert_eq!(TimingData::decode(&b), Some(t));
        assert_eq!(t.refresh_mhz(), 60_000);
        assert_eq!(TimingData::decode(&b[..0x4f]), None);
        let c = ColorData { depth: 8, pixel_encoding: 0, dynamic_range: 1, colorimetry: 2, eotf: 0, supports_dsc: 0, tail: [0x0351_0420, 0xa8] };
        let cb = c.encode();
        assert_eq!((cb.len(), u32le(&cb, 0x18)), (COLOR_DATA_LEN, 0x0351_0420));
        assert_eq!(ColorData::decode(&cb), Some(c));
    }

    #[test]
    fn swap_rec_and_surface_layouts() {
        let rec = SwapRec::single(7, 0x55, 1920, 1080);
        let b = rec.encode();
        assert_eq!(b.len(), SWAP_REC_LEN);
        let spans = [(0xfc, 0x10), (0x35e, 0x30), (0x3e6, 8), (0x406, 4), (0x40e, 4), (0x41a, 8), (0x52c, 0x10), (0x53d, 8), (0x546, 8), (0x54f, 8)];
        for (at, n) in spans {
            assert!(b[at..at + n].iter().all(|&x| x == 0xff), "{at:#x}");
        }
        assert_eq!(b.iter().filter(|&&x| x == 0xff).count(), spans.iter().map(|s| s.1).sum::<usize>(), "nothing else is 0xff");
        assert_eq!((u32le(&b, 0x98), u32le(&b, 0x9c), u32le(&b, 0xa0)), (7, 0x55, 0));
        assert_eq!((u32le(&b, 0xac + 8), u32le(&b, 0xac + 12), u32le(&b, 0x10c + 8)), (1920, 1080, 1920));
        assert_eq!((u32le(&b, 0x14c), u32le(&b, 0x150), u32le(&b, 0x17c), u32le(&b, 0x34c), b[0x353]), (1, 0, 0, 0, 1));

        let s = SurfaceContents::try_linear(0x55, 1918, 1080, FOURCC_BGRA).unwrap();
        assert_eq!(s.stride, 7680, "1918 * 4 rounded up to 64 bytes");
        assert_eq!(SurfaceContents::try_linear(1, 0, 1080, FOURCC_BGRA), None);
        assert_eq!(SurfaceContents::try_linear(1, 1 << 20, 1 << 12, FOURCC_BGRA), None, "overflow rejected");
        let e = s.encode();
        assert_eq!(e.len(), SURFACE_LEN);
        assert_eq!((e[0], e[1], e[2], u32le(&e, 0x03), u32le(&e, 0x07)), (0, 0, 1, 1, 1));
        assert_eq!((u32le(&e, 0x0b), u32le(&e, 0x15), u16::from_le_bytes([e[0x19], e[0x1a]]), e[0x1b], e[0x1c]), (FOURCC_BGRA, 7680, 4, 1, 1));
        assert_eq!((u32le(&e, 0x21), u32le(&e, 0x25), u32le(&e, 0x29), u32le(&e, 0x35)), (1918, 1080, 7680 * 1080, 0x55));
        assert_eq!((u64le(&e, 0x51), u64le(&e, 0x149), u64le(&e, 0x1ed), u32le(&e, 0x201)), (1, 1, 0, 0));
        assert_eq!((u32le(&e, 0x59), u32le(&e, 0x59 + 0x10), u32le(&e, 0x59 + 0x14)), (1918, 7680, 7680 * 1080));
        assert!(e[0x59 + 0x50..0x149].iter().all(|&x| x == 0), "plane slots 1..2 zeroed");
        assert!(e[0x151..0x1ed].iter().all(|&x| x == 0), "no compressed planes");
        assert!(!e.contains(&0xaa), "every template byte written");
        assert!(e[0x205..].iter().all(|&x| x == 0), "zeroed tail");

        let layout = SwapLayout::for_crc(0x45bc_9ef4).unwrap();
        assert_eq!((layout, layout.input_len()), (SwapLayout::DCP_1041_120, 0xe9c));
        let input = try_swap_submit_input(layout, &rec, &[Some(s), None, None, None], [0x10f_fc00_0000, 0, 0, 0], [0x10f_e400_0000, 0, 0, 0], [0; 8], 0).unwrap();
        assert_eq!(input.len(), 0xe9c);
        let mut marked = b.clone();
        (marked[0x51e], marked[0x570]) = (1, 1);
        assert_eq!(&input[..SWAP_REC_LEN], &marked[..], "the record, marked as presenting a surface and wanting completion");
        assert_eq!(&input[0x588..0x588 + SURFACE_LEN], &e[..]);
        assert!(input[0x588 + SURFACE_LEN..0xe38].iter().all(|&x| x == 0));
        assert_eq!((u64le(&input, 0xe38), u64le(&input, 0xe58)), (0x10f_fc00_0000, 0x10f_e400_0000));
        assert!(input[0xe78..].iter().all(|&x| x == 0));
    }

    #[test]
    fn scanout_exchange_holds_the_slot_until_the_service_posts_it() {
        let x = ScanoutExchange::<2>::empty();
        assert_eq!(x.acquire(), None);
        assert!(!x.offer(2));
        for slot in [1, 0, 1] {
            assert!(x.offer(slot));
            assert!(!x.queue(slot));
            assert_eq!(x.acquire(), Some(slot));
            assert!(!x.offer(slot ^ 1));
            assert!(!x.cancel(slot ^ 1));
            assert!(x.cancel(slot));
            assert_eq!(x.acquire(), Some(slot));
            assert!(!x.queue(slot ^ 1));
            assert!(x.queue(slot));
            assert!(!x.cancel(slot));
            assert_eq!(x.queued(), Some(slot));
            assert_eq!(x.acquire(), None);
            assert!(!x.finish(slot ^ 1));
            assert_eq!(x.queued(), Some(slot));
            assert!(x.finish(slot));
            assert_eq!(x.queued(), None);
            assert_eq!(x.acquire(), None);
        }
    }

    #[test]
    fn scanout_exchange_waits_for_display_retirement() {
        let x = ScanoutExchange::<2>::empty();
        let mut swaps = SwapTracker::default();
        for (id, slot) in [(1, 0), (2, 1)] {
            assert!(x.offer(slot));
            assert_eq!(x.acquire(), Some(slot));
            assert!(x.queue(slot));
            assert_eq!(x.take_queued(), Some(slot));
            assert!(!x.offer(slot));
            assert_eq!(x.take_queued(), None);
            assert!(swaps.submit(id, slot).is_ok());
            assert!(x.finish(slot));
            assert_eq!(x.acquire(), None);
            assert!(swaps.take_retired().is_empty());
            assert!(swaps.complete(id, true));
            assert_eq!(x.acquire(), None);
        }
        assert_eq!(swaps.on_screen(), Some(&1));
        let retired = swaps.take_retired();
        assert_eq!(retired, [0]);
        assert!(x.offer(retired[0]));
        assert_eq!(x.acquire(), Some(0));
    }

    #[test]
    fn scanout_exchange_replaces_waiting_frame_and_keeps_last_draw() {
        let x = ScanoutExchange::<3>::empty();
        // Slot zero stays on screen throughout the burst.
        assert!(x.offer(1));
        assert!(x.offer(2));
        assert!(!x.offer(3));
        assert!(!x.offer(usize::MAX));
        for slot in [1, 2, 1, 2] {
            assert_eq!(x.acquire(), Some(slot));
            assert_eq!(x.acquire(), None);
            assert!(!x.offer(1));
            assert!(!x.offer(2));
            assert!(x.queue(slot));
            assert_eq!(x.queued(), Some(slot));
            assert!(!x.finish(slot));
        }
        assert_eq!(x.acquire(), Some(1));
        assert!(x.cancel(1));
        assert_eq!(x.take_queued(), Some(2));
        assert_eq!(x.queued(), None);
        assert!(x.finish(2));
        assert_eq!(x.take_queued(), None);
        assert_eq!(x.acquire(), Some(1));
    }

    #[test]
    fn scanout_exchange_claim_survives_newer_draws_and_repeated_offers() {
        let x: ScanoutExchange<4> = ScanoutExchange::empty();
        for slot in 1..4 { assert!(x.offer(slot)); }
        assert_eq!(x.acquire(), Some(1));
        assert!(x.cancel(1));
        assert_eq!(x.acquire(), Some(2));
        assert!(x.queue(2));
        assert_eq!(x.acquire(), Some(3));
        assert_eq!(x.take_queued(), Some(2));
        assert!(x.queue(3));
        assert_eq!(x.acquire(), Some(1));
        // The service sees all three on its free list until it posts slot two.
        for slot in 1..4 { assert!(!x.offer(slot)); }
        assert_eq!(x.take_queued(), None);
        assert!(!x.finish(3));
        assert!(x.queue(1));
        assert_eq!(x.acquire(), Some(3));
        assert_eq!(x.take_queued(), None);
        assert!(x.finish(2));
        assert!(!x.finish(2));
        assert_eq!(x.take_queued(), Some(1));
        assert!(x.queue(3));
        assert_eq!(x.acquire(), None);
        assert!(x.finish(1));
        assert_eq!(x.take_queued(), Some(3));
        assert!(x.finish(3));
        assert_eq!(x.acquire(), None);
    }

    #[test]
    fn swap_tracker_retires_only_superseded_buffers() {
        let mut t = SwapTracker::default();
        assert!(t.submit(1, "fb-a").is_ok());
        assert!(t.submit(0, "bad-zero").is_err(), "zero swap id rejected");
        assert!(t.submit(1, "dup-1").is_err(), "duplicate active swap id rejected");
        assert_eq!((t.pending(), t.outstanding()), (1, 1));
        assert!(t.complete(1, true));
        assert_eq!((t.displayed(), t.take_retired()), (Some(1), vec![]), "the first displayed buffer retires nothing");
        assert!(t.submit(2, "fb-b").is_ok());
        assert!(t.submit(3, "fb-c").is_ok());
        assert!(t.complete(2, true));
        assert_eq!(t.take_retired(), ["fb-a"], "A is off screen once B is displayed");
        assert_eq!(t.on_screen(), Some(&"fb-b"));
        assert!(t.complete(3, false));
        assert_eq!((t.displayed(), t.take_retired()), (Some(2), vec![]), "a swap that never showed stays parked, B stays");
        assert!(!t.complete(9, true), "unknown swap");
        assert_eq!(t.unknown, 1);
        assert!(t.submit(4, "fb-d").is_ok());
        t.abort(4);
        assert_eq!((t.aborts, t.outstanding(), t.pending()), (1, 3, 0), "parked buffers stay outstanding, nothing is pending");
        assert!(!t.can_submit(3) && !t.can_submit(4), "a parked or older ID never comes back");
        assert!(t.submit(2, "stale").is_err());
        assert!(t.can_submit(5));
        let mut all = Vec::new();
        t.drain_after_teardown(|f| all.push(f));
        all.sort();
        assert_eq!(all, ["fb-b", "fb-c", "fb-d"]);
        assert_eq!(t.outstanding(), 0);
    }

    #[test]
    fn present_watch_reports_each_hold_change_once() {
        let mut w = PresentWatch::new(2_000);
        assert_eq!(w.hold(None), None, "running from the start is no news");
        assert_eq!(w.hold(Some("ambiguous_swap_abort")), Some(None));
        assert_eq!(w.hold(Some("ambiguous_swap_abort")), None, "a held pipe is reported once");
        assert_eq!(w.hold(Some("hub_fault")), Some(Some("ambiguous_swap_abort")), "a new reason is news");
        assert_eq!(w.hold(None), Some(Some("hub_fault")), "and so is the resume");
        assert_eq!(w.hold(None), None);
    }

    #[test]
    fn present_watch_gives_up_an_overdue_swap_only_for_a_newer_frame() {
        let mut w = PresentWatch::new(2_000);
        assert_eq!(w.check(5_000, true, true, false), SwapWait::OnTime, "nothing posted");
        w.posted(7, 1_000);
        assert_eq!(w.check(2_999, true, true, false), SwapWait::OnTime, "not overdue yet");
        assert_eq!(w.check(3_500, true, false, false), SwapWait::OnTime, "nothing newer to show");
        assert_eq!(w.check(3_600, true, true, false), SwapWait::Overdue { swap_id: 7, waited_ns: 2_600 });
        assert_eq!(w.check(9_000, true, true, false), SwapWait::OnTime, "given up once");

        // An unplugged monitor is reported once and waited for, until the next post.
        w.posted(8, 10_000);
        assert_eq!(w.check(12_000, true, true, true), SwapWait::Unplugged { swap_id: 8, waited_ns: 2_000 });
        assert_eq!(w.check(20_000, true, true, true), SwapWait::OnTime);
        assert_eq!(w.check(21_000, true, true, false), SwapWait::Overdue { swap_id: 8, waited_ns: 11_000 }, "it came back without the D590");

        // A swap that completed is forgotten.
        w.posted(9, 30_000);
        assert_eq!(w.check(30_100, false, true, false), SwapWait::OnTime);
        assert_eq!(w.check(40_000, true, true, false), SwapWait::OnTime);
    }

    #[test]
    fn swap_tracker_expires_an_overdue_swap_and_takes_its_late_d590() {
        let mut t = SwapTracker::default();
        assert!(t.submit(1, "fb-a").is_ok() && t.complete(1, true));
        assert!(t.submit(2, "fb-b").is_ok());
        assert_eq!(t.expire(), Some(2));
        assert_eq!(t.expire(), None);
        assert_eq!((t.expired, t.pending(), t.outstanding()), (1, 0, 2), "B is no longer in flight but stays mapped");
        assert_eq!((t.displayed(), t.take_retired()), (Some(1), vec![]));
        assert!(t.submit(3, "fb-c").is_ok() && t.expire() == Some(3));

        // B's late D590 puts it on screen and retires A; C's undisplayed answer keeps it parked.
        assert!(t.complete(2, true));
        assert_eq!((t.displayed(), t.take_retired()), (Some(2), vec!["fb-a"]));
        assert!(t.complete(3, false));
        assert_eq!((t.displayed(), t.outstanding(), t.unknown), (Some(2), 2, 0));

        // A newer swap on screen wins over an older parked one's late D590.
        assert!(t.submit(4, "fb-d").is_ok() && t.complete(4, true));
        assert_eq!(t.take_retired(), ["fb-b"]);
        assert!(t.complete(3, true));
        assert_eq!((t.displayed(), t.take_retired(), t.outstanding()), (Some(4), vec![], 2));
    }

    fn timing_plist() -> &'static str {
        r#"<?xml version="1.0"?><plist version="1.0"><array>
<dict><key>ID</key><integer>11</integer><key>HorizontalAttributes</key><dict><key>Active</key><integer>3840</integer><key>Total</key><integer>4400</integer></dict>
<key>VerticalAttributes</key><dict><key>Active</key><integer>2160</integer><key>PreciseSyncRate</key><integer>3932160</integer></dict></dict>
<dict><key>ID</key><integer>12</integer><key>HorizontalAttributes</key><dict><key>Active</key><integer>1920</integer></dict>
<key>VerticalAttributes</key><dict><key>Active</key><integer>1080</integer><key>PreciseSyncRate</key><integer>3932160</integer></dict></dict>
<dict><key>ID</key><integer>13</integer><key>HorizontalAttributes</key><dict><key>Active</key><integer>1920</integer></dict>
<key>VerticalAttributes</key><dict><key>Active</key><integer>1080</integer><key>PreciseSyncRate</key><integer>7864320</integer></dict></dict>
</array></plist>"#
    }

    #[test]
    fn mode_export_parsing_and_selection() {
        let root = plist::parse(timing_plist().as_bytes()).unwrap();
        let t = timings_from_plist(&root);
        assert_eq!(t.iter().map(|t| (t.id, t.width, t.height, t.refresh_mhz)).collect::<Vec<_>>(), [(11, 3840, 2160, 60_000), (12, 1920, 1080, 60_000), (13, 1920, 1080, 120_000)]);
        assert_eq!(schema(&root), "ID HorizontalAttributes{Active,Total} VerticalAttributes{Active,PreciseSyncRate} ");
        let colors = colors_from_plist(&plist::parse(br#"<array><dict><key>ID</key><integer>1</integer><key>Depth</key><integer>10</integer><key>PixelEncoding</key><integer>0</integer></dict>
<dict><key>ID</key><integer>2</integer><key>Depth</key><integer>8</integer><key>PixelEncoding</key><integer>0</integer><key>EOTF</key><integer>0</integer></dict></array>"#).unwrap());
        assert_eq!(colors.iter().map(|c| (c.id, c.depth)).collect::<Vec<_>>(), [(1, 10), (2, 8)]);
        let (c, m) = choose_mode(&t, &colors).unwrap();
        assert_eq!((c.id, m.id), (2, 11), "8-bit RGB, 4K60 preferred over 1080p");
        let (_, m) = choose_mode(&t[1..], &colors).unwrap();
        assert_eq!(m.id, 13, "no 4K: highest refresh 1080p");
        assert_eq!(choose_mode(&t, &[]), None);
    }

    #[test]
    fn ranked_modes_filters_virtual_and_pairs_nested_color_modes() {
        let xml = br#"<plist><array>
<dict><key>ID</key><integer>1</integer><key>IsVirtual</key><true/>
  <key>HorizontalAttributes</key><dict><key>Active</key><integer>3840</integer></dict>
  <key>VerticalAttributes</key><dict><key>Active</key><integer>2160</integer><key>PreciseSyncRate</key><integer>7864320</integer></dict></dict>
<dict><key>ID</key><integer>2</integer><key>IsVirtual</key><false/>
  <key>HorizontalAttributes</key><dict><key>Active</key><integer>3840</integer></dict>
  <key>VerticalAttributes</key><dict><key>Active</key><integer>2160</integer><key>PreciseSyncRate</key><integer>3932160</integer></dict>
  <key>ColorModes</key><array>
    <dict><key>ID</key><integer>20</integer><key>Depth</key><integer>8</integer><key>PixelEncoding</key><integer>0</integer><key>IsVirtual</key><true/></dict>
    <dict><key>ID</key><integer>21</integer><key>Depth</key><integer>10</integer><key>PixelEncoding</key><integer>0</integer><key>EOTF</key><integer>0</integer><key>Score</key><integer>50</integer></dict>
    <dict><key>ID</key><integer>22</integer><key>Depth</key><integer>8</integer><key>PixelEncoding</key><integer>0</integer><key>EOTF</key><integer>0</integer><key>DynamicRange</key><integer>0</integer><key>Score</key><integer>40</integer></dict>
  </array></dict>
<dict><key>ID</key><integer>3</integer><key>IsVirtual</key><false/>
  <key>HorizontalAttributes</key><dict><key>Active</key><integer>3840</integer></dict>
  <key>VerticalAttributes</key><dict><key>Active</key><integer>2160</integer><key>PreciseSyncRate</key><integer>7864320</integer></dict>
  <key>ColorModes</key><array>
    <dict><key>ID</key><integer>31</integer><key>Depth</key><integer>8</integer><key>PixelEncoding</key><integer>3</integer><key>EOTF</key><integer>0</integer><key>SupportsDSC</key><true/></dict>
  </array></dict>
<dict><key>ID</key><integer>4</integer>
  <key>HorizontalAttributes</key><dict><key>Active</key><integer>1920</integer></dict>
  <key>VerticalAttributes</key><dict><key>Active</key><integer>1080</integer><key>PreciseSyncRate</key><integer>3932160</integer></dict></dict>
</array></plist>"#;
        let root = plist::parse(xml).unwrap();
        let timings = try_timings_from_plist(&root).unwrap();
        let nested = try_timing_color_modes_from_plist(&root).unwrap();
        let global = [ColorMode { id: 99, depth: 8, encoding: 0, range: 0, eotf: 0, ..ColorMode::default() }];
        let ranked = ranked_modes(&timings, &nested, &global);
        assert_eq!(
            ranked.iter().map(|(c, t)| (t.id, c.id)).collect::<Vec<_>>(),
            vec![(3, 31), (2, 22), (4, 99)],
            "virtual timing 1 and virtual color 20 filtered; 4K120 (3,31) -> 4K60 SDR RGB (2,22) -> 1080p60 (4,99)"
        );
        let rec = SwapRec::scaled(7, 42, 3840, 2160, 1920, 1080);
        assert_eq!(rec.src[0], SwapRect { x: 0, y: 0, w: 3840, h: 2160 });
        assert_eq!(rec.dst[0], SwapRect { x: 0, y: 0, w: 1920, h: 1080 });

        // Native monitor preferred resolution (`IsPreferred == true`) wins dynamically (e.g. 16:10 3840x2400 or 2560x1440).
        let pref_timings = [
            Timing { id: 71, width: 3840, height: 2160, refresh_mhz: 60_000, score: 16598, ..Timing::default() },
            Timing { id: 38, width: 3840, height: 2400, refresh_mhz: 59_993, is_preferred: true, score: 16653, ..Timing::default() },
            Timing { id: 64, width: 1920, height: 1080, refresh_mhz: 60_000, score: 16224, ..Timing::default() },
        ];
        assert_eq!(
            ranked_modes(&pref_timings, &[], &global).iter().map(|(_, t)| t.id).collect::<Vec<_>>(),
            vec![38, 71, 64],
            "IsPreferred 3840x2400 ranks first, with 3840x2160 and 1920x1080 as clean fallbacks"
        );
        let qhd_pref = [
            Timing { id: 1, width: 3840, height: 2160, refresh_mhz: 30_000, ..Timing::default() },
            Timing { id: 2, width: 2560, height: 1440, refresh_mhz: 60_000, is_preferred: true, ..Timing::default() },
        ];
        assert_eq!(choose_mode(&qhd_pref, &global).map(|(_, t)| t.id), Some(2));
    }

    fn answer(sel: Selector, _input: &[u8], out: &mut [u8]) {
        out.fill(0);
        match &sel.bytes() {
            b"A445" => out[..8].copy_from_slice(&[0x00, 0x0f, 0, 0, 0x70, 0x08, 0, 0]),
            b"A465" | b"A401" => out[0] = 1,
            _ => {}
        }
    }

    /// Streams `data` under `key` through D127/D128/D129 as the DCP would.
    fn stream_property(key: &str, data: &[u8]) -> Vec<(bool, Selector, Vec<u8>, usize)> {
        let mut script = vec![(false, sel::PROP_START, (data.len() as u32).to_le_bytes().to_vec(), 4)];
        for (i, chunk) in data.chunks(PROP_CHUNK_DATA).enumerate() {
            let mut input = vec![0u8; PROP_CHUNK_DATA + 8];
            input[..chunk.len()].copy_from_slice(chunk);
            put32(&mut input, PROP_CHUNK_DATA, (i * PROP_CHUNK_DATA) as u32);
            put32(&mut input, PROP_CHUNK_DATA + 4, chunk.len() as u32);
            script.push((false, sel::PROP_CHUNK, input, 4));
        }
        let mut k = vec![0u8; 0x40];
        k[..key.len()].copy_from_slice(key.as_bytes());
        script.push((false, sel::PROP_END, k, 4));
        script
    }

    #[test]
    fn start_signal_runs_the_boot_sequence_and_exports_modes() {
        LOG.with(|l| l.borrow_mut().clear());
        let mut dcp = FakeDcp::new(answer);
        // A large export forces several chunks.
        let mut big = String::from(timing_plist());
        big.insert_str(big.len() - 16, &"<!-- padding -->".repeat(600));
        let mut script = vec![(false, sel::DID_BOOT_SIGNAL, vec![], 4), (false, sel::START_HARDWARE_BOOT, vec![], 4)];
        script.extend(stream_property("TimingElements", big.as_bytes()));
        script.push((true, sel::SWAP_COMPLETE, { let mut v = vec![0u8; SWAP_COMPLETE_IN]; v[0] = 1; v[4] = 1; v }, 0));
        dcp.scripts.push((sel::START_SIGNAL, script));
        let mut link = DcpLink::new(dcp, 0, 50_000_000);
        link.start(0x1000_0000).unwrap();
        let mut st = IomfbState::new(log);
        let out = st.call(&mut link, sel::START_SIGNAL, &[], 4).unwrap();
        assert_eq!(out[0], 1);
        assert!(st.booted);
        let hw = st.hw_boot.unwrap();
        assert_eq!((hw.create_dfb, hw.config_frame, hw.display_size, hw.refresh_props, hw.failed), (Some(false), Some((0, 0)), Some((3840, 2160)), Some(true), None));
        let order: Vec<String> = link.port().seen.iter().map(|(s, _, _)| format!("{s}")).collect();
        assert_eq!(order, ["A401", "A385", "A446", "A103", "A445", "A104", "A105", "A029", "A468", "A465"]);
        let outs = &link.port().callback_outputs;
        assert_eq!(outs.iter().find(|(s, _)| *s == sel::START_HARDWARE_BOOT).map(|(_, o)| o[0]), Some(1), "A465's answer");
        assert_eq!(outs.iter().find(|(s, _)| *s == sel::DID_BOOT_SIGNAL).map(|(_, o)| o[0]), Some(1));
        assert!(big.len() > 2 * PROP_CHUNK_DATA);
        assert_eq!((st.timing_exports, st.timings.len()), (1, 3));
        assert_eq!(st.take_swap_events(), [SwapEvent::Complete(SwapComplete { swap_id: 1, displayed: true, has_data: true })]);
        LOG.with(|l| assert!(l.borrow().iter().any(|m| m.starts_with("D129 TimingElements:") && m.contains("3 elements")), "{:?}", l.borrow()));
    }

    #[test]
    fn callback_policy_answers() {
        let mut st = IomfbState::new(log);
        let mut out = [0xaau8; 4];
        let in50 = [0u8; 0x50];
        let in1044 = vec![0u8; 0x1044];
        let cases: [(&[u8; 4], &[u8], u8); 9] = [
            (b"D108", &[], 1), (b"D113", &[], 1), (b"D206", &[], 1), (b"D414", &in50, 0),
            (b"D552", &in1044, 1), (b"D100", &[], 0), (b"D107", &[], 0), (b"D122", &[], 0), (b"D001", &[], 1),
        ];
        for (name, inp, v) in cases {
            out.fill(0xaa);
            assert_eq!(st.answer(Selector::new(name), inp, &mut out), LINK_OK);
            assert_eq!(out, [v, 0, 0, 0], "{}", core::str::from_utf8(name).unwrap());
        }
        let mut def_in = [0u8; 0x50];
        def_in[0x44] = 1;
        assert_eq!(st.answer(Selector::new(b"D415"), &def_in, &mut out), LINK_OK);
        assert_eq!(out, [1, 0, 0, 0]);
        assert_eq!(st.answer(Selector::new(b"D565"), &def_in[..0x48], &mut out), LINK_OK);
        assert_eq!(out, [1, 0, 0, 0]);
        assert_eq!(st.answer(Selector::new(b"D100"), &[], &mut []), LINK_OK);
        assert_eq!(st.answer(Selector::new(b"D102"), &[0; 0x44], &mut []), LINK_OK);
        assert_eq!(st.answer(Selector::new(b"D414"), &[0; 0x40], &mut out), LINK_BAD_ARGUMENT);
        assert_eq!(st.answer(Selector::new(b"D552"), &in1044, &mut []), LINK_BAD_ARGUMENT);
        assert_eq!(st.answer(sel::MAP_DEVICE_MEMORY, &[0; 0x48], &mut [0; 0xc]), LINK_BAD_ARGUMENT);
        assert_eq!(st.answer(sel::MAP_DEVICE_MEMORY, &[0; 0x4c], &mut [0; 4]), LINK_BAD_ARGUMENT);
        let mut input = vec![0u8; 0x64];
        input[..9].copy_from_slice(b"some-key\0");
        put32(&mut input, 0x40, 2);
        put32(&mut input, 0x44, 7);
        put32(&mut input, 0x48, 9);
        let mut out = vec![0xaau8; 0x24];
        st.answer(sel::READ_EDT_DATA, &input, &mut out);
        assert_eq!((u32le(&out, 0), u32le(&out, 4), u32le(&out, 8), out[0x20]), (7, 9, 0, 0), "defaults back, not found");
        let mut input = vec![0u8; 0x4c];
        put64(&mut input, 0x44, 4);
        let mut out = vec![0xaau8; 0x10];
        st.answer(sel::GET_DEFAULT_KEY, &input, &mut out);
        assert_eq!((u64le(&out, 0), out[8]), (4, 0));
        st.answer(sel::POWER_UP_DART, &[1, 0, 0, 0], &mut [0; 4]);
        assert_eq!(st.dart_power, Some((true, false)));
        st.answer(sel::POWERSTATE_NOTIFY, &[0, 1, 0, 0], &mut []);
        assert_eq!(st.power_state, Some((false, true)));
        let mut hp = vec![0u8; 0x58];
        hp[0] = 1;
        hp[8] = 0x42;
        let mut out = vec![0xaau8; 0x4c];
        st.answer(sel::HOTPLUG_NOTIFY, &hp, &mut out);
        assert_eq!((st.hotplug, out[0]), (Some(1), 0x42), "tiled info copied when present");
        st.answer(sel::ABORT_SWAP, &[5, 0, 0, 0], &mut []);
        assert_eq!(st.take_swap_events(), [SwapEvent::Aborted(5)]);
        let mut out = [0xaau8; 4];
        st.answer(Selector::new(b"D999"), &[], &mut out);
        assert_eq!((out, st.unknown), ([0; 4], 1));
        st.answer(sel::PROP_START, &(u32::MAX).to_le_bytes(), &mut out);
        assert_eq!(out[0], 0, "an oversized property is refused, not allocated");
        let rec = RpcRecord { selector: sel::SWAP_COMPLETE, input_len: SWAP_COMPLETE_IN as u32, output_len: 0 };
        assert_eq!(rec.total(), RECORD_HEADER + 0x730);

        // Short/truncated inputs on required-size callbacks return LINK_BAD_ARGUMENT.
        assert_eq!(st.answer(sel::SWAP_COMPLETE, &[0u8; 8], &mut []), LINK_BAD_ARGUMENT);
        assert!(st.lifecycle_fault);
        st.lifecycle_fault = false;
        assert_eq!(st.answer(sel::PROP_START, &[0u8; 2], &mut out), LINK_BAD_ARGUMENT);
        assert_eq!(st.answer(sel::PROP_CHUNK, &[0u8; 16], &mut out), LINK_BAD_ARGUMENT);
        assert_eq!(st.answer(sel::PROP_END, &[0u8; 8], &mut out), LINK_BAD_ARGUMENT);

        // A missing/partial chunk makes PROP_END reject the transfer without mutating timings.
        let xml = timing_plist().as_bytes();
        assert_eq!(st.answer(sel::PROP_START, &(xml.len() as u32).to_le_bytes(), &mut out), LINK_OK);
        assert_eq!(out[0], 1);
        let mut partial = vec![0u8; PROP_CHUNK_DATA + 8];
        partial[..16].copy_from_slice(&xml[..16]);
        put32(&mut partial, PROP_CHUNK_DATA, 0);
        put32(&mut partial, PROP_CHUNK_DATA + 4, 16);
        assert_eq!(st.answer(sel::PROP_CHUNK, &partial, &mut out), LINK_OK);
        assert_eq!(out[0], 1);
        let mut key = vec![0u8; 0x40];
        key[..14].copy_from_slice(b"TimingElements");
        assert_eq!(st.answer(sel::PROP_END, &key, &mut out), LINK_OK);
        assert_eq!(out[0], 0);
        assert_eq!(st.timing_exports, 0);
        assert!(st.mode_export_attempted);

        // Non-array TimingElements root is rejected.
        let non_array = b"<plist><dict><key>ID</key><integer>1</integer></dict></plist>";
        assert_eq!(st.answer(sel::PROP_START, &(non_array.len() as u32).to_le_bytes(), &mut out), LINK_OK);
        let mut pchunk = vec![0u8; PROP_CHUNK_DATA + 8];
        pchunk[..non_array.len()].copy_from_slice(non_array);
        put32(&mut pchunk, PROP_CHUNK_DATA, 0);
        put32(&mut pchunk, PROP_CHUNK_DATA + 4, non_array.len() as u32);
        assert_eq!(st.answer(sel::PROP_CHUNK, &pchunk, &mut out), LINK_OK);
        assert_eq!(st.answer(sel::PROP_END, &key, &mut out), LINK_OK);
        assert_eq!(out[0], 0);
        assert_eq!(st.timing_exports, 0);
        assert!(st.mode_export_attempted);

        // NUL-terminated TimingElements XML plist succeeds.
        let mut nul_xml = timing_plist().as_bytes().to_vec();
        nul_xml.push(0);
        assert_eq!(st.answer(sel::PROP_START, &(nul_xml.len() as u32).to_le_bytes(), &mut out), LINK_OK);
        let mut nchunk = vec![0u8; PROP_CHUNK_DATA + 8];
        nchunk[..nul_xml.len()].copy_from_slice(&nul_xml);
        put32(&mut nchunk, PROP_CHUNK_DATA, 0);
        put32(&mut nchunk, PROP_CHUNK_DATA + 4, nul_xml.len() as u32);
        assert_eq!(st.answer(sel::PROP_CHUNK, &nchunk, &mut out), LINK_OK);
        assert_eq!(st.answer(sel::PROP_END, &key, &mut out), LINK_OK);
        assert_eq!(out[0], 1);
        assert_eq!((st.timing_exports, st.timings.len()), (1, 3));

        // DCP's NUL-omitted streaming (`total = len + 1` in D127, `len` bytes in D128) also succeeds.
        let raw_xml = timing_plist().as_bytes();
        assert_eq!(st.answer(sel::PROP_START, &((raw_xml.len() + 1) as u32).to_le_bytes(), &mut out), LINK_OK);
        let mut rchunk = vec![0u8; PROP_CHUNK_DATA + 8];
        rchunk[..raw_xml.len()].copy_from_slice(raw_xml);
        put32(&mut rchunk, PROP_CHUNK_DATA, 0);
        put32(&mut rchunk, PROP_CHUNK_DATA + 4, raw_xml.len() as u32);
        assert_eq!(st.answer(sel::PROP_CHUNK, &rchunk, &mut out), LINK_OK);
        assert_eq!(st.answer(sel::PROP_END, &key, &mut out), LINK_OK);
        assert_eq!(out[0], 1);
        assert_eq!((st.timing_exports, st.timings.len()), (2, 3));

        // D001 and displayed D590 invalidate cached (false, false) off confirmations.
        st.answer(sel::POWER_UP_DART, &[0, 0, 0, 0], &mut [0; 4]);
        st.answer(sel::POWERSTATE_NOTIFY, &[0, 0, 0, 0], &mut []);
        assert_eq!((st.dart_power, st.power_state), (Some((false, false)), Some((false, false))));
        assert_eq!(st.answer(Selector::new(b"D001"), &[], &mut out), LINK_OK);
        assert_eq!((st.dart_power, st.power_state), (None, None));
        st.answer(sel::POWER_UP_DART, &[0, 0, 0, 0], &mut [0; 4]);
        st.answer(sel::POWERSTATE_NOTIFY, &[0, 0, 0, 0], &mut []);
        let mut d590 = vec![0u8; SWAP_COMPLETE_IN];
        d590[0] = 7;
        d590[4] = 1;
        assert_eq!(st.answer(sel::SWAP_COMPLETE, &d590, &mut []), LINK_OK);
        assert_eq!((st.dart_power, st.power_state), (None, None));

        // Short output on D121 fails before running start_hardware_boot.
        let boot_dcp = FakeDcp::new(answer);
        let mut link = DcpLink::new(boot_dcp, 0, 5_000_000);
        assert_eq!(st.on_callback(&mut link, sel::START_HARDWARE_BOOT, &[], &mut []), LINK_BAD_ARGUMENT);

        // discard_swap_events drops only matching ID, and schema caps output length.
        let _ = st.take_swap_events();
        st.swap_events.push(SwapEvent::Aborted(42));
        st.swap_events.push(SwapEvent::Aborted(99));
        st.discard_swap_events(42);
        assert_eq!(st.take_swap_events(), [SwapEvent::Aborted(99)]);
        assert!(schema(&plist::parse(timing_plist().as_bytes()).unwrap()).len() <= 256);

        // A D593 or D590 before an ACKed A408 is the swap's own answer: it stays queued for the
        // owner and nothing latches. D572 refuses on dart_faulted.
        let mut dcp_abort = FakeDcp::new(answer);
        dcp_abort.scripts.push((sel::SWAP_SUBMIT_MAIN, vec![(true, sel::ABORT_SWAP, 77u32.to_le_bytes().to_vec(), 0)]));
        let mut link_abort = DcpLink::new(dcp_abort, 0, 50_000_000);
        link_abort.start(0x1000_0000).unwrap();
        let mut posted = false;
        assert_eq!(st.call_swap_submit(&mut link_abort, 77, st.mode_generation, &[], 4, &mut posted).map(|o| o.len()), Ok(4));
        assert!(posted && !st.ambiguous_swap_abort);
        assert_eq!(st.take_swap_events(), [SwapEvent::Aborted(77)]);

        let mut dcp_done = FakeDcp::new(answer);
        dcp_done.scripts.push((sel::SWAP_SUBMIT_MAIN, vec![(true, sel::SWAP_COMPLETE, d590_input(78), 0)]));
        let mut link_done = DcpLink::new(dcp_done, 0, 50_000_000);
        link_done.start(0x1000_0000).unwrap();
        let mut posted_done = false;
        assert_eq!(st.call_swap_submit(&mut link_done, 78, st.mode_generation, &[], 4, &mut posted_done).map(|o| o.len()), Ok(4));
        assert!(posted_done && !st.ambiguous_swap_abort && !st.dart_faulted && !st.lifecycle_fault);
        assert_eq!(st.take_swap_events(), [SwapEvent::Complete(SwapComplete { swap_id: 78, displayed: true, has_data: true })]);

        st.dart_faulted = true;
        let mut d572_out = [0u8; 4];
        assert_eq!(st.answer(sel::POWER_UP_DART, &[1, 0, 0, 0], &mut d572_out), LINK_ERR);

        // D002 followed by D001 and D572(false, false) must NOT leave D002's generation matching.
        st.dart_faulted = false;
        assert_eq!(st.answer(Selector::new(b"D002"), &[], &mut []), LINK_OK);
        assert_eq!(st.power_off_generation, Some(st.active_generation));
        assert_eq!(st.answer(Selector::new(b"D001"), &[], &mut out), LINK_OK);
        assert_eq!(st.power_off_generation, None);
        assert_eq!(st.answer(sel::POWER_UP_DART, &[0, 0, 0, 0], &mut [0; 4]), LINK_OK);
        assert_eq!(st.dart_off_generation, Some(st.active_generation));
        assert_ne!(st.power_off_generation, Some(st.active_generation));

        // Malformed D001 (short output) invalidates cached off state and sets lifecycle_fault.
        assert_eq!(st.answer(Selector::new(b"D002"), &[], &mut []), LINK_OK);
        assert!(st.power_off_generation.is_some());
        assert_eq!(st.answer(Selector::new(b"D001"), &[], &mut []), LINK_BAD_ARGUMENT);
        assert!(st.lifecycle_fault);
        assert_eq!((st.power_off_generation, st.dart_off_generation, st.dart_power), (None, None, None));

        // A lifecycle fault during pre-post drain prevents call_swap_submit from posting A408.
        let mut st_bad = IomfbState::default();
        let dcp_bad = FakeDcp::new(answer);
        let mut link_bad = DcpLink::new(dcp_bad, 0, 50_000_000);
        link_bad.start(0x1000_0000).unwrap();
        let mut m = crate::dcplink::tests::Shared(core::mem::take(&mut link_bad.port_mut().mem));
        RpcRecord::write(&mut m, crate::dcplink::DCP_CALLBACKS, Selector::new(b"D001"), &[], 0);
        link_bad.port_mut().mem = m.0;
        link_bad.port_mut().to_ap.push_back(crate::dcplink::call_word(true, true, 0, 0, RECORD_HEADER as u16));
        let mut posted_bad = true;
        let err = st_bad.call_swap_submit(&mut link_bad, 79, st_bad.mode_generation, &[], 4, &mut posted_bad);
        assert_eq!(err, Err(LinkError::NotReady));
        assert!(!posted_bad);
        assert!(st_bad.lifecycle_fault);

        // Malformed D129 and D127 replacement of an open transfer latch mode_export_attempted.
        let mut p_bad = IomfbState::default();
        assert_eq!(p_bad.answer(sel::PROP_END, b"TimingElements", &mut out), LINK_BAD_ARGUMENT);
        assert!(p_bad.mode_export_attempted);
        let mut p_rep = IomfbState::default();
        assert_eq!(p_rep.answer(sel::PROP_START, &16u32.to_le_bytes(), &mut out), LINK_OK);
        assert!(!p_rep.mode_export_attempted);
        assert_eq!(p_rep.answer(sel::PROP_START, &8u32.to_le_bytes(), &mut out), LINK_OK);
        assert!(p_rep.mode_export_attempted);

        // A D129 key must be non-empty printable ASCII terminated inside its 0x40 bytes; anything
        // else fails the transfer as a mode export and records no property.
        let mut p_key = IomfbState::default();
        let mut valid = [0u8; 0x40];
        valid[..4].copy_from_slice(b"Name");
        let mut unterminated = [b'K'; 0x40];
        let mut control = valid;
        control[1] = 0x07;
        for (bad, why) in [([0u8; 0x40], "empty"), (unterminated, "unterminated"), (control, "control byte")] {
            let gen = p_key.mode_generation;
            assert_eq!(p_key.answer(sel::PROP_START, &1u32.to_le_bytes(), &mut out), LINK_OK);
            assert_eq!(p_key.answer(sel::PROP_END, &bad, &mut out), LINK_BAD_ARGUMENT, "{why}");
            assert!(p_key.mode_export_attempted && p_key.mode_generation != gen && !p_key.has_staged_property(), "{why}");
            assert!(p_key.other_props.is_empty(), "{why}");
        }
        unterminated[0x3f] = 0;
        let mut one = vec![0u8; PROP_CHUNK_DATA + 8];
        put32(&mut one, PROP_CHUNK_DATA + 4, 1);
        for key in [&valid, &unterminated] {
            assert_eq!(p_key.answer(sel::PROP_START, &1u32.to_le_bytes(), &mut out), LINK_OK);
            assert_eq!(p_key.answer(sel::PROP_CHUNK, &one, &mut out), LINK_OK);
            assert_eq!(p_key.answer(sel::PROP_END, key, &mut out), LINK_OK);
            assert_eq!(out[0], 1);
        }
        let props: Vec<(&str, usize)> = p_key.other_props.iter().map(|(k, n)| (k.as_str(), *n)).collect();
        assert_eq!(props, [("Name", 1), ("KKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKKK", 1)]);
    }

    /// Queues a DCP callback record ahead of the AP's next call, as if it raced the doorbell.
    fn queue_callback(link: &mut DcpLink<FakeDcp>, selector: Selector, input: &[u8]) {
        let mut m = crate::dcplink::tests::Shared(core::mem::take(&mut link.port_mut().mem));
        RpcRecord::write(&mut m, crate::dcplink::DCP_CALLBACKS, selector, input, 4);
        link.port_mut().mem = m.0;
        let len = (RECORD_HEADER + input.len() + 4) as u16;
        link.port_mut().to_ap.push_back(crate::dcplink::call_word(true, true, 0, 0, len));
    }

    fn d590_input(swap_id: u32) -> Vec<u8> {
        let mut d590 = vec![0u8; SWAP_COMPLETE_IN];
        d590[..4].copy_from_slice(&swap_id.to_le_bytes());
        d590[4] = 1;
        d590
    }

    /// A link that dies once the AP has answered `answered` callbacks: the call in flight never
    /// gets its ACK.
    struct Cut { dcp: FakeDcp, answered: usize }
    impl crate::dcp::SharedMem for Cut {
        fn read(&self, off: usize, dst: &mut [u8]) { crate::dcp::SharedMem::read(&self.dcp, off, dst) }
        fn write(&mut self, off: usize, src: &[u8]) { crate::dcp::SharedMem::write(&mut self.dcp, off, src) }
    }
    impl LinkPort for Cut {
        fn send(&mut self, w: u64) -> Result<(), LinkError> {
            if matches!(crate::dcplink::decode_word(w), crate::dcplink::Word::Ack { .. }) {
                self.answered = self.answered.saturating_sub(1);
            }
            self.dcp.send(w)
        }
        fn recv(&mut self) -> Option<u64> { if self.faulted() { None } else { self.dcp.recv() } }
        fn now_ns(&self) -> u64 { self.dcp.now_ns() }
        fn idle(&mut self) { self.dcp.idle() }
        fn faulted(&self) -> bool { self.answered == 0 }
        fn can_send_now(&self) -> bool { self.dcp.can_send_now() }
        fn set_pump_deadline(&mut self, deadline_ns: Option<u64>) { self.dcp.set_pump_deadline(deadline_ns) }
    }

    #[test]
    fn a_swap_submit_that_fails_after_its_d590_leaves_the_swap_unknown() {
        let mut st = IomfbState::default();
        let mut dcp = FakeDcp::new(answer);
        dcp.scripts.push((sel::SWAP_SUBMIT_MAIN, vec![(true, sel::SWAP_COMPLETE, d590_input(9), 0)]));
        let mut link = DcpLink::new(Cut { dcp, answered: usize::MAX }, 0, 50_000_000);
        link.start(0x1000_0000).unwrap();
        link.port_mut().answered = 1;
        let mut posted = false;
        assert!(st.call_swap_submit(&mut link, 9, st.mode_generation, &[], 4, &mut posted).is_err());
        assert!(posted && st.ambiguous_swap_abort);
        assert_eq!(st.take_swap_events(), [SwapEvent::Complete(SwapComplete { swap_id: 9, displayed: true, has_data: true })]);

        // The same failure without an early answer is a plain link error.
        let mut st = IomfbState::default();
        let mut link = DcpLink::new(Cut { dcp: FakeDcp::new(answer), answered: usize::MAX }, 0, 50_000_000);
        link.start(0x1000_0000).unwrap();
        link.port_mut().dcp.silent = true;
        assert!(st.call_swap_submit(&mut link, 10, st.mode_generation, &[], 4, &mut posted).is_err());
        assert!(posted && !st.ambiguous_swap_abort);
    }

    #[test]
    fn a_mode_export_while_draining_cancels_the_swap() {
        let mut st = IomfbState::default();
        let mut link = DcpLink::new(FakeDcp::new(answer), 0, 50_000_000);
        link.start(0x1000_0000).unwrap();
        let modes = st.mode_generation;
        assert_eq!(st.answer(sel::PROP_START, &4u32.to_le_bytes(), &mut [0; 4]), LINK_OK);
        let mut key = [0u8; 0x40];
        key[..14].copy_from_slice(b"TimingElements");
        queue_callback(&mut link, sel::PROP_END, &key);
        let mut posted = true;
        assert_eq!(st.call_swap_submit(&mut link, 5, modes, &[], 4, &mut posted), Err(LinkError::NotReady));
        assert!(!posted && link.port().seen.is_empty(), "A408 never reached the mailbox");
        assert!(st.mode_generation != modes && st.mode_export_attempted && !st.ambiguous_swap_abort);
        assert_eq!(st.call_swap_submit(&mut link, 5, st.mode_generation, &[], 4, &mut posted).map(|o| o.len()), Ok(4));
        assert!(posted && link.port().seen.iter().any(|(s, _, _)| *s == sel::SWAP_SUBMIT_MAIN));
    }

    #[test]
    fn hardware_boot_during_teardown_is_a_lifecycle_fault() {
        LOG.with(|l| l.borrow_mut().clear());
        let mut st = IomfbState::new(log);
        let mut link = DcpLink::new(FakeDcp::new(answer), 0, 5_000_000);
        link.start(0x1000_0000).unwrap();
        st.answer(sel::POWER_UP_DART, &[0, 0, 0, 0], &mut [0; 4]);
        st.begin_shutdown();
        let mut out = [0xaau8; 4];
        assert_eq!(st.on_callback(&mut link, sel::START_HARDWARE_BOOT, &[], &mut out), LINK_ERR);
        assert_eq!(out, [0; 4]);
        assert!(st.lifecycle_fault && st.hw_boot.is_none() && st.dart_off_generation.is_none(), "no nested boot, old off evidence void");
        assert!(link.port().seen.is_empty(), "no A385..A465 calls");
        LOG.with(|l| assert!(l.borrow().iter().any(|m| m.contains("during teardown: refused"))));
    }

    #[test]
    fn relay_buffers_map_and_release() {
        let mut out = [0xaau8; 0x1c];
        let mut d451 = [0u8; 0x14];
        put64(&mut d451, 4, 0x4000);
        put32(&mut d451, 0xc, 0x4000);
        assert_eq!(IomfbState::default().answer(Selector::new(b"D451"), &d451, &mut out), LINK_OK);
        assert_eq!(out, [0; 0x1c], "no allocator: nothing allocated");

        // The allocator's IDs 0 and a repeated 7 are unusable: the AP hands out fresh ones.
        let mut st = IomfbState::default();
        let mut n = 0u64;
        st.set_relay_allocator(Box::new(move |_options, size, _align| {
            let k = n;
            n += 1;
            Some(RelayBuffer { iova: 0x100_0600_0000 + k * 0x200_0000, size, id: [0, 7, 7][k as usize] })
        }));
        let mut ids = Vec::new();
        for k in 0..3u64 {
            out.fill(0xaa);
            assert_eq!(st.answer(Selector::new(b"D451"), &d451, &mut out), LINK_OK);
            assert_eq!((u64le(&out, 0), u64le(&out, 8), u64le(&out, 0x10)), (0, 0x100_0600_0000 + k * 0x200_0000, 0x4000));
            ids.push(u32le(&out, 0x18));
        }
        assert_eq!(ids, [1, 7, 8], "distinct non-zero mem_desc IDs");
        assert_eq!(st.answer(Selector::new(b"D451"), &d451[..0x13], &mut out), LINK_BAD_ARGUMENT);
        assert_eq!(st.answer(Selector::new(b"D451"), &d451, &mut out[..0x1b]), LINK_BAD_ARGUMENT);

        // D201: `(id, dva, 0)` for a registered buffer, `(id, 0, 1)` otherwise.
        let piodma = |id: u64, buf_null: bool| {
            let mut input = [0u8; 0xc];
            put64(&mut input, 0, id);
            input[9] = u8::from(buf_null);
            input
        };
        let map = |st: &mut IomfbState, input: &[u8]| {
            let mut out = [0xaau8; 0x10];
            assert_eq!(st.answer(Selector::new(b"D201"), input, &mut out), LINK_OK);
            (u32le(&out, 0), u64le(&out, 4), u32le(&out, 0xc))
        };
        assert_eq!(map(&mut st, &piodma(7, false)), (7, 0x100_0800_0000, 0));
        assert_eq!(map(&mut st, &piodma(7, true)), (7, 0, 1), "null buffer");
        assert_eq!(map(&mut st, &piodma(99, false)), (99, 0, 1), "unknown ID");
        assert_eq!(st.answer(Selector::new(b"D201"), &piodma(7, false)[..0xb], &mut [0; 0x10]), LINK_BAD_ARGUMENT);
        assert_eq!(st.answer(Selector::new(b"D201"), &piodma(7, false), &mut [0; 0xf]), LINK_BAD_ARGUMENT);

        // D202 takes a 0x18-byte unmap request and answers zeroes.
        let mut out4 = [0xaau8; 4];
        assert_eq!(st.answer(Selector::new(b"D202"), &[0; 0x18], &mut out4), LINK_OK);
        assert_eq!(out4, [0; 4]);
        assert_eq!(st.answer(Selector::new(b"D202"), &[0; 0x17], &mut out4), LINK_BAD_ARGUMENT);

        // D450 deregisters the buffer: D201 no longer maps it, the others still do.
        assert_eq!(st.answer(Selector::new(b"D450"), &7u32.to_le_bytes(), &mut out4), LINK_OK);
        assert_eq!(out4, [1, 0, 0, 0]);
        assert_eq!(map(&mut st, &piodma(7, false)), (7, 0, 1));
        assert_eq!(map(&mut st, &piodma(8, false)), (8, 0x100_0a00_0000, 0));
        assert_eq!(st.answer(Selector::new(b"D450"), &[0; 3], &mut out4), LINK_BAD_ARGUMENT);
    }

    #[test]
    fn passthrough_dict_and_d115_answers() {
        let mut st = IomfbState::default();
        let mut input = vec![0u8; 0x1044];
        input[..4].copy_from_slice(b"Key\0");
        for (i, b) in input[0x40..0x1040].iter_mut().enumerate() {
            *b = (i % 251) as u8 + 1;
        }
        let mut out = vec![0xaau8; 0x1004];
        assert_eq!(st.answer(Selector::new(b"D114"), &input, &mut out), LINK_OK);
        assert_eq!(&out[..0x1000], &input[0x40..0x1040], "the value comes back as sent");
        assert_eq!(&out[0x1000..], &[0; 4]);
        input[0x1040] = 1;
        out.fill(0xaa);
        assert_eq!(st.answer(Selector::new(b"D114"), &input, &mut out), LINK_OK);
        assert!(out.iter().all(|&b| b == 0), "a null value passes nothing through");
        assert_eq!(st.answer(Selector::new(b"D114"), &input[..0x1043], &mut out), LINK_BAD_ARGUMENT);
        assert_eq!(st.answer(Selector::new(b"D114"), &input, &mut out[..0x1003]), LINK_BAD_ARGUMENT);

        let mut out = [0xaau8; 8];
        assert_eq!(st.answer(Selector::new(b"D115"), &[0; 0x10], &mut out), LINK_OK);
        assert_eq!((u32le(&out, 0), u32le(&out, 4)), (0, 1));
        assert_eq!(st.answer(Selector::new(b"D115"), &[0; 0xf], &mut out), LINK_BAD_ARGUMENT);
        assert_eq!(st.answer(Selector::new(b"D115"), &[0; 0x10], &mut out[..7]), LINK_BAD_ARGUMENT);
    }

    #[test]
    fn t8132_swap_submit_layout() {
        let s = SurfaceContents::try_linear(1, 1920, 1080, FOURCC_BGRA).unwrap();
        let mut rec = SwapRec::single(2, 1, 1920, 1080);
        rec.completed = 1;
        rec.map_dcp = false;
        let (ts, nulls) = (0x0123_4567_89ab_cdef, [0, 0, 1, 1, 1, 0, 1, 0]);
        let layout = SwapLayout::for_crc(0x413e_de0c).unwrap();
        assert_eq!((layout, layout.input_len(), SwapLayout::for_crc(0)), (SwapLayout::DCP_1041_61, 0xe74, None));
        let b = try_swap_submit_input(layout, &rec, &[Some(s), None, None, None], [0x100_0100_0000, 0, 0, 0], [0x10f_e400_0000, 0, 0, 0], nulls, ts).unwrap();
        assert_eq!(b.len(), 0xe74);
        assert_eq!([u64le(&b, 0), u64le(&b, 8), u64le(&b, 0x10)], [ts; 3]);
        assert_eq!((u32le(&b, 0x98), u32le(&b, 0x9c), u32le(&b, SwapRec::ENABLED), u32le(&b, 0x150), b[SwapRec::MAP_DCP]), (2, 1, 1, 1, 0));
        for (at, n) in SWAP_REC_FF_HEAD {
            assert!(b[at..at + n].iter().all(|&x| x == 0xff), "{at:#x}");
        }
        let mut tail = [0u8; 0x60];
        for (at, n) in [(0x504, 0x10), (0x515, 8), (0x51e, 8), (0x527, 8)] {
            tail[at - 0x500..at - 0x500 + n].fill(0xff);
        }
        assert_eq!(&b[0x500..0x560], &tail[..], "the record ends at 0x560 with its own 0xff spans");
        assert_eq!(&b[0x560..0x560 + SURFACE_LEN], &s.encode()[..]);
        assert!(b[0x560 + SURFACE_LEN..0xe10].iter().all(|&x| x == 0), "surface slots 1..3 empty");
        assert_eq!([u64le(&b, 0xe10), u64le(&b, 0xe18), u64le(&b, 0xe30), u64le(&b, 0xe38)], [0x100_0100_0000, 0, 0x10f_e400_0000, 0]);
        assert_eq!(&b[0xe6a..0xe72], &nulls);
        assert!(b[0xe50..0xe6a].iter().chain(&b[0xe72..]).all(|&x| x == 0));
    }

    #[test]
    fn swap_submit_posts_a408_or_the_given_selector() {
        let mut st = IomfbState::default();
        let mut link = DcpLink::new(FakeDcp::new(answer), 0, 50_000_000);
        link.start(0x1000_0000).unwrap();
        let input = vec![0u8; SwapLayout::DCP_1041_61.input_len()];
        let mut posted = false;
        assert_eq!(st.call_swap_submit(&mut link, 1, st.mode_generation, &input, SWAP_SUBMIT_OUT_LEN, &mut posted).map(|o| o.len()), Ok(SWAP_SUBMIT_OUT_LEN));
        assert!(posted);
        posted = false;
        assert_eq!(st.call_swap_submit_sel(&mut link, sel::SWAP_SUBMIT, 2, st.mode_generation, &input, SWAP_SUBMIT_OUT_LEN, &mut posted).map(|o| o.len()), Ok(SWAP_SUBMIT_OUT_LEN));
        assert!(posted && !st.ambiguous_swap_abort);
        let order: Vec<Selector> = link.port().seen.iter().map(|&(s, _, _)| s).collect();
        assert_eq!(order, [sel::SWAP_SUBMIT_MAIN, sel::SWAP_SUBMIT]);
    }

    #[test]
    fn choose_mode_prefers_full_range_8bit_rgb() {
        let t = [Timing { id: 12, width: 1920, height: 1080, refresh_mhz: 60_000, ..Timing::default() }];
        let c = |id, depth, range, dsc| ColorMode { id, depth, range, dsc, ..ColorMode::default() };
        let pick = |colors: &[ColorMode]| choose_mode(&t, colors).map(|(color, timing)| (color.id, timing.id));
        assert_eq!(pick(&[c(80, 8, 1, false), c(81, 8, 0, false), c(82, 8, 0, false)]), Some((81, 12)), "the first range-0 8-bit RGB SDR mode");
        assert_eq!(pick(&[c(90, 10, 0, false), c(83, 8, 0, true), c(80, 8, 1, false)]), Some((80, 12)), "8-bit without DSC beats range 0");
    }
    /// Streams `data` under `key` straight into the callback policy.
    fn feed_property(st: &mut IomfbState, key: &str, data: &[u8]) -> u16 {
        let mut out = [0u8; 4];
        assert_eq!(st.answer(sel::PROP_START, &(data.len() as u32).to_le_bytes(), &mut out), LINK_OK);
        for (i, chunk) in data.chunks(PROP_CHUNK_DATA).enumerate() {
            let mut input = vec![0u8; PROP_CHUNK_DATA + 8];
            input[..chunk.len()].copy_from_slice(chunk);
            put32(&mut input, PROP_CHUNK_DATA, (i * PROP_CHUNK_DATA) as u32);
            put32(&mut input, PROP_CHUNK_DATA + 4, chunk.len() as u32);
            assert_eq!(st.answer(sel::PROP_CHUNK, &input, &mut out), LINK_OK);
        }
        let mut k = [0u8; 0x40];
        k[..key.len()].copy_from_slice(key.as_bytes());
        st.answer(sel::PROP_END, &k, &mut out)
    }

    /// A one-block EDID 1.4: "MKP", product 0x1234, serial 0xC0FFEE01, a 1080p60 preferred
    /// timing of 527 x 296 mm and a name descriptor.
    fn edid_block(name: &[u8]) -> [u8; 128] {
        let mut b = [0u8; 128];
        b[..8].copy_from_slice(&EDID_HEADER);
        b[8..10].copy_from_slice(&((13u16 << 10) | (11 << 5) | 16).to_be_bytes());
        b[10..12].copy_from_slice(&0x1234u16.to_le_bytes());
        b[12..16].copy_from_slice(&0xC0FF_EE01u32.to_le_bytes());
        (b[18], b[19], b[20], b[21], b[22]) = (1, 4, 0xa5, 53, 30);
        b[0x36..0x48].copy_from_slice(&[0x02, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40, 0x58, 0x2c, 0x45, 0x00, 0x0f, 0x28, 0x21, 0, 0, 0x1e]);
        b[0x48..0x4d].copy_from_slice(&[0, 0, 0, 0xfc, 0]);
        b[0x4d..0x5a].fill(b' ');
        b[0x4d..0x4d + name.len()].copy_from_slice(name);
        if name.len() < 13 {
            b[0x4d + name.len()] = b'\n';
        }
        for unused in [0x5a, 0x6c] {
            b[unused + 3] = 0x10;
        }
        b[127] = 0u8.wrapping_sub(b[..127].iter().fold(0u8, |s, &x| s.wrapping_add(x)));
        b
    }

    fn bin_tag(out: &mut Vec<u8>, kind: u32, len: usize) {
        out.extend_from_slice(&(kind << 24 | len as u32).to_le_bytes());
    }

    fn bin_bytes(out: &mut Vec<u8>, kind: u32, bytes: &[u8]) {
        bin_tag(out, kind, bytes.len());
        out.extend_from_slice(bytes);
        out.resize(out.len().next_multiple_of(4), 0);
    }

    #[test]
    fn display_attributes_and_raw_edid_give_the_monitor_identity() {
        LOG.with(|l| l.borrow_mut().clear());
        // XML with the identity keys one dict down and no EDID.
        let xml = br#"<?xml version="1.0"?><plist version="1.0"><dict>
<key>ProductAttributes</key><dict><key>ProductName</key><string> Studio 27 </string><key>ManufacturerID</key><integer>4268</integer>
<key>ProductID</key><integer>41234</integer><key>SerialNumber</key><string>A7</string></dict>
<key>NativeFormatHorizontalPixels</key><integer>3840</integer></dict></plist>"#;
        let mut st = IomfbState::new(log);
        assert_eq!(feed_property(&mut st, "DisplayAttributes", xml), LINK_OK);
        let id = st.identity.clone().unwrap();
        assert_eq!((id.product_name.as_str(), id.manufacturer_id, id.product_id), ("Studio 27", 4268, 41234));
        assert_eq!((id.width_mm, id.height_mm, id.raw_edid_fingerprint), (0, 0, None));
        assert_ne!(id.serial_number, 0, "a text serial still tells two monitors apart");
        assert_eq!(st.other_props.iter().map(|(k, n)| (k.as_str(), *n)).collect::<Vec<_>>(), [("DisplayAttributes", xml.len())]);
        LOG.with(|l| assert!(l.borrow().iter().any(|m| m.contains("schema: ProductAttributes{ProductName,ManufacturerID,ProductID,SerialNumber} NativeFormatHorizontalPixels")), "{:?}", l.borrow()));

        // OSSerializeBinary carrying a raw EDID: the EDID outranks the keys.
        let edid = edid_block(b"MKP HDMI");
        let mut bin = vec![0xd3, 0, 0, 0];
        bin_tag(&mut bin, 1, 2);
        bin_bytes(&mut bin, 9, b"ProductAttributes");
        bin_tag(&mut bin, 1, 1);
        bin_bytes(&mut bin, 9, b"ProductName");
        bin_bytes(&mut bin, 9, b"Other");
        bin_bytes(&mut bin, 9, b"EDID");
        bin_bytes(&mut bin, 10, &edid);
        assert_eq!(feed_property(&mut st, "DisplayAttributes", &bin), LINK_OK);
        let id = st.identity.clone().unwrap();
        assert_eq!((id.product_name.as_str(), id.manufacturer_id, id.product_id, id.serial_number), ("MKP HDMI", 13 << 10 | 11 << 5 | 16, 0x1234, 0xC0FF_EE01));
        assert_eq!((id.width_mm, id.height_mm), (527, 296));
        assert_eq!(id.raw_edid_fingerprint, Some(makepad_os_core::edid::edid_fingerprint(&edid)));
        assert_eq!(display_fingerprint(Some(&id), &[]), id.raw_edid_fingerprint.unwrap());

        // An EDID whose checksum fails is not trusted: the keys name the monitor.
        let last = bin.len() - 1;
        bin[last] ^= 1;
        assert_eq!(feed_property(&mut st, "DisplayAttributes", &bin), LINK_OK);
        let id = st.identity.clone().unwrap();
        assert_eq!((id.product_name.as_str(), id.raw_edid_fingerprint), ("Other", None));

        // A raw EDID streamed as its own property; a nameless one falls back to its PNP id.
        let mut raw = IomfbState::new(log);
        assert_eq!(feed_property(&mut raw, "EDID", &edid_block(b"")), LINK_OK);
        let id = raw.identity.clone().unwrap();
        assert!(id.product_name.starts_with("MKP") && id.raw_edid_fingerprint.is_some(), "{id:?}");

        // A broken or nameless DisplayAttributes is acknowledged like any other property and
        // leaves the identity alone.
        for attributes in [&b"<plist><dict><key>"[..], b"<plist><dict><key>Other</key><integer>1</integer></dict></plist>"] {
            assert_eq!(feed_property(&mut raw, "DisplayAttributes", attributes), LINK_OK);
            assert_eq!(raw.identity.as_ref(), Some(&id));
        }
        assert_eq!(identity_from_plist(&plist::parse(b"<plist><dict><key>Other</key><integer>1</integer></dict></plist>").unwrap()), None);
    }

    #[test]
    fn enumerated_modes_list_each_size_and_rate_once() {
        let t = |id, width, height, refresh_mhz| Timing { id, width, height, refresh_mhz, ..Timing::default() };
        let timings = [
            t(1, 1920, 1080, 60_000),
            Timing { is_preferred: true, ..t(2, 3840, 2160, 60_000) },
            t(3, 1920, 1080, 119_880),
            Timing { score: 9, ..t(4, 1920, 1080, 60_000) },
            Timing { interlaced: true, ..t(5, 1920, 1080, 50_000) },
            Timing { is_virtual: true, ..t(6, 3840, 2160, 30_000) },
            t(7, 0, 0, 60_000),
            t(8, 1600, 1200, 0),
        ];
        let colors = [ColorMode { id: 40, depth: 8, ..ColorMode::default() }];
        let modes = enumerated_modes(&timings, &[], &colors);
        assert_eq!(
            modes.iter().map(|m| (m.timing_id, m.color_id, m.width, m.height, m.refresh_mhz, m.preferred)).collect::<Vec<_>>(),
            [(2, 40, 3840, 2160, 60_000, true), (3, 40, 1920, 1080, 119_880, false), (4, 40, 1920, 1080, 60_000, false), (8, 40, 1600, 1200, 0, false)],
            "virtual, interlaced and empty timings dropped; the better-scored 1080p60 kept once"
        );
        let mut st = IomfbState::default();
        st.timings = timings.to_vec();
        st.colors = colors.to_vec();
        assert_eq!(st.enumerated_modes(), modes);
        assert!(enumerated_modes(&timings, &[], &[]).is_empty());
        // Only interlaced timings: they are all there is to offer.
        assert_eq!(enumerated_modes(&timings[4..5], &[], &colors).len(), 1);

        // Without an EDID the fingerprint follows the identity and the mode list.
        let id = DisplayIdentity { product_name: "Studio 27".into(), manufacturer_id: 4268, ..DisplayIdentity::default() };
        let fp = display_fingerprint(Some(&id), &modes);
        assert_eq!(fp, display_fingerprint(Some(&id), &modes));
        assert_ne!(fp, display_fingerprint(Some(&id), &modes[1..]));
        assert_ne!(fp, display_fingerprint(None, &modes));
        assert_ne!(display_fingerprint(None, &[]), 0);
    }

    #[test]
    fn scanout_exchange_withdraws_offers_only_when_idle() {
        let x = ScanoutExchange::<4>::empty();
        assert!(x.offer(1) && x.offer(2));
        assert_eq!(x.acquire(), Some(1));
        assert!(!x.withdraw(), "the renderer is drawing");
        assert!(x.queue(1));
        assert!(!x.withdraw(), "a frame waits to be posted");
        assert_eq!(x.take_queued(), Some(1));
        assert!(!x.withdraw(), "the service holds a claim");
        assert!(x.finish(1));
        assert!(x.withdraw());
        assert_eq!(x.acquire(), None, "no slot is offered until the service offers again");
        assert!(x.offer(0));
        assert_eq!(x.acquire(), Some(0));
    }

    const PREVIOUS: ModeIds = ModeIds { color_id: 4, timing_id: 63 };
    const TARGET: ModeIds = ModeIds { color_id: 4, timing_id: 64 };

    /// A switch that has drained and sent `A413` for the target.
    fn switch_at_target(resized: bool) -> ModeSwitch {
        let mut sw = ModeSwitch::new(PREVIOUS, TARGET, resized, 300, 1_000);
        assert_eq!(sw.step(0, 0), ModeSwitchStep::SetMode(TARGET));
        sw
    }

    /// Accepts the pending `A413` at `now` and steps through its settle time to the frame.
    fn settle_to_frame(sw: &mut ModeSwitch, now: u64, target: bool) {
        sw.mode_set(true, now);
        assert_eq!(sw.step(now + 299, 0), ModeSwitchStep::Wait, "the link settles first");
        assert_eq!(sw.step(now + 300, 0), ModeSwitchStep::PostFrame { target });
    }

    #[test]
    fn mode_switch_applies_after_a_displayed_frame() {
        let mut sw = ModeSwitch::new(PREVIOUS, TARGET, false, 300, 1_000);
        assert_eq!(sw.step(10, 1), ModeSwitchStep::Wait, "a swap is still in flight");
        assert_eq!(sw.step(500, 0), ModeSwitchStep::SetMode(TARGET));
        assert_eq!(sw.step(501, 0), ModeSwitchStep::Wait, "the A413 verdict is owed");
        settle_to_frame(&mut sw, 510, true);
        assert_eq!(sw.step(811, 0), ModeSwitchStep::Wait, "the swap is owed");
        sw.frame_posted(Some(9), 820);
        sw.swap_event(8, true);
        assert_eq!(sw.step(900, 1), ModeSwitchStep::Wait, "another swap's D590 proves nothing");
        sw.swap_event(9, true);
        assert_eq!(sw.step(901, 0), ModeSwitchStep::Done(ModeSwitchResult::Applied));
        assert_eq!(sw.step(9_000, 0), ModeSwitchStep::Done(ModeSwitchResult::Applied));

        // Swaps that never drain: the mode is never touched.
        let mut busy = ModeSwitch::new(PREVIOUS, TARGET, true, 300, 1_000);
        assert_eq!(busy.step(0, 1), ModeSwitchStep::Wait);
        assert_eq!(busy.step(999, 1), ModeSwitchStep::Wait);
        assert_eq!(busy.step(1_000, 1), ModeSwitchStep::Done(ModeSwitchResult::RolledBack(ModeSwitchCause::Busy)));
    }

    #[test]
    fn mode_switch_rolls_back_a_refused_mode() {
        let mut sw = switch_at_target(false);
        sw.mode_set(false, 5);
        assert_eq!(sw.step(6, 0), ModeSwitchStep::SetMode(PREVIOUS));
        settle_to_frame(&mut sw, 10, false);
        sw.frame_posted(Some(21), 320);
        sw.swap_event(21, true);
        assert_eq!(sw.step(330, 0), ModeSwitchStep::Done(ModeSwitchResult::RolledBack(ModeSwitchCause::Refused)));

        // The previous mode refused as well: nothing proves the display.
        let mut lost = switch_at_target(false);
        lost.mode_set(false, 5);
        assert_eq!(lost.step(6, 0), ModeSwitchStep::SetMode(PREVIOUS));
        lost.mode_set(false, 7);
        assert_eq!(lost.step(8, 0), ModeSwitchStep::Done(ModeSwitchResult::Lost(ModeSwitchCause::Refused)));

        // The target frame could not be posted at all.
        let mut unposted = switch_at_target(true);
        settle_to_frame(&mut unposted, 0, true);
        unposted.frame_posted(None, 301);
        assert_eq!(unposted.step(302, 0), ModeSwitchStep::SetMode(PREVIOUS));
        settle_to_frame(&mut unposted, 310, false);
        unposted.frame_posted(None, 611);
        assert_eq!(unposted.step(612, 0), ModeSwitchStep::Done(ModeSwitchResult::Lost(ModeSwitchCause::NoSignal)));
    }

    #[test]
    fn mode_switch_rolls_back_when_no_frame_is_displayed() {
        // The frame completes undisplayed: the previous mode needs a frame of its own.
        let mut sw = switch_at_target(false);
        settle_to_frame(&mut sw, 0, true);
        sw.frame_posted(Some(9), 300);
        sw.swap_event(9, false);
        assert_eq!(sw.step(400, 0), ModeSwitchStep::SetMode(PREVIOUS));
        settle_to_frame(&mut sw, 400, false);
        sw.frame_posted(Some(10), 700);
        assert_eq!(sw.step(701, 1), ModeSwitchStep::Wait);
        sw.swap_event(10, true);
        assert_eq!(sw.step(702, 0), ModeSwitchStep::Done(ModeSwitchResult::RolledBack(ModeSwitchCause::NoSignal)));

        // No D590 in time on the same swapchain: the late frame, shown in the restored mode, proves it.
        let mut late = switch_at_target(false);
        settle_to_frame(&mut late, 0, true);
        late.frame_posted(Some(9), 300);
        assert_eq!(late.step(1_299, 1), ModeSwitchStep::Wait);
        assert_eq!(late.step(1_300, 1), ModeSwitchStep::SetMode(PREVIOUS));
        assert_eq!(late.stale_swap(), Some(9));
        late.mode_set(true, 1_310);
        assert_eq!(late.step(1_610, 1), ModeSwitchStep::Wait, "no second frame while the DCP owes swap 9");
        late.swap_event(9, true);
        assert_eq!(late.step(1_620, 0), ModeSwitchStep::Done(ModeSwitchResult::RolledBack(ModeSwitchCause::NoSignal)));
        assert_eq!(late.stale_swap(), None);

        // On another swapchain the late frame has the wrong size: a previous-chain frame replaces it.
        let mut resized = switch_at_target(true);
        settle_to_frame(&mut resized, 0, true);
        resized.frame_posted(Some(9), 300);
        assert_eq!(resized.step(1_300, 1), ModeSwitchStep::SetMode(PREVIOUS));
        resized.mode_set(true, 1_310);
        assert_eq!(resized.step(1_610, 1), ModeSwitchStep::Wait);
        resized.swap_event(9, true);
        assert_eq!(resized.step(1_620, 0), ModeSwitchStep::PostFrame { target: false });
        resized.frame_posted(Some(10), 1_630);
        resized.swap_event(10, true);
        assert_eq!(resized.step(1_640, 0), ModeSwitchStep::Done(ModeSwitchResult::RolledBack(ModeSwitchCause::NoSignal)));

        // The late swap resolves during the settle: a previous-chain frame is posted after it.
        let mut early = switch_at_target(false);
        settle_to_frame(&mut early, 0, true);
        early.frame_posted(Some(9), 300);
        assert_eq!(early.step(1_300, 1), ModeSwitchStep::SetMode(PREVIOUS));
        early.mode_set(true, 1_310);
        early.swap_event(9, false);
        assert_eq!(early.step(1_610, 0), ModeSwitchStep::PostFrame { target: false });

        // The DCP never answers the stale swap: the display is lost and the swap stays with it.
        let mut dead = switch_at_target(false);
        settle_to_frame(&mut dead, 0, true);
        dead.frame_posted(Some(9), 300);
        assert_eq!(dead.step(1_300, 1), ModeSwitchStep::SetMode(PREVIOUS));
        dead.mode_set(true, 1_310);
        assert_eq!(dead.step(1_610, 1), ModeSwitchStep::Wait);
        assert_eq!(dead.step(2_610, 1), ModeSwitchStep::Done(ModeSwitchResult::Lost(ModeSwitchCause::NoSignal)));
        assert_eq!(dead.stale_swap(), Some(9));
    }
}
