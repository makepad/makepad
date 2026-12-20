// SPDX-License-Identifier: MIT OR Apache-2.0
//! The monitor's modes and the HDMI modeset that lights one of them, from
//! os/docs/hw/nvidia/gb202-display.md "HDMI modeset above 60 Hz (TMDS and FRL)".
//! GSP-RM reads the EDID, trains the link and drives the clocks and the SOR. This side keeps what
//! the monitor offers, chooses the link that carries a mode, and goes back to the mode before,
//! else to the firmware's, when the monitor does not follow.
#![forbid(unsafe_code)]

use super::*;
use crate::surface::SurfaceLayout;
use crate::disp_gb202::{
    window_fetch_bound, window_off, Connector, DisplayInventory, DisplayPolicy, ModesetOutcome, ScanoutMode, SorProtocol, WindowFormat,
    GET_CONNECTOR_DATA, GET_SUPPORTED,
};
use crate::gsp_boot::gb202::boot::log_gfw_boot_progress;
use makepad_os_core::edid::{parse_edid_slice, DisplayMode, ModeFilter, ParsedEdid, MAX_EDID_MODES};

const DISP_SW: u32 = 34;

const GET_CAPS_V2: u32 = 0x73_0101;
const GET_EDID_V2: u32 = 0x73_0245;
const SET_HDMI_ENABLE: u32 = 0x73_0273;
const SPECIFIC_CTRL_HDMI: u32 = 0x73_0274;
const SET_HDMI_SINK_CAPS: u32 = 0x73_0293;
const SET_HDMI_FRL_CONFIG: u32 = 0x73_029A;
const GET_HDMI_GPU_CAPS: u32 = 0x73_02A2;
const GET_HDMI_SCDC_DATA: u32 = 0x73_02A6;
const SPECIFIC_DISPLAY_CHANGE: u32 = 0x73_02A4;
const FRL_CAPACITY: u32 = 0x73_02A8;
const ASSIGN_SOR: u32 = 0x73_1152;
const IS_MODE_POSSIBLE: u32 = 0xC372_0101;
const EDID_BYTES: usize = 2048;

const SOR_CAP: u32 = 0x64_0144;
const SOR_CLK_CAP: u32 = 0x64_0608;
const SOR_CAP_FRL: u32 = 1 << 28;
// The head's packets: the AVI InfoFrame and the General Control Packet.
const AVI_INFOFRAME: u32 = 0x6F_0000;
const GCP_CONTROL: u32 = 0x6F_0040;
const GCP_SB0: u32 = 0x6F_004C;
const PACKET_STRIDE: u32 = 0x400;
/// The header and the subpacks, behind the control and status words.
const AVI_WORDS: [u32; 6] = [0x08, 0x0C, 0x10, 0x14, 0x18, 0x1C];
const AVI_CHKSUM_HW: u32 = 1 << 9;
const GCP_SET_AVMUTE: u32 = 0x01;
const GCP_CLEAR_AVMUTE: u32 = 0x10;
type AviFrame = [u32; 1 + AVI_WORDS.len()];

const TMDS_UNSCRAMBLED_HZ: u64 = 340_000_000;
const TMDS_MAX_HZ: u64 = 600_000_000;
const TRIES: usize = 2;
const TRAININGS: u32 = 6;
const RETRAIN_US: u64 = 200_000;
const SINK_POLL_US: u64 = 25_000;
/// Half a second for the monitor to be ready to train.
const READY_POLLS: u32 = 20;
/// 750 ms for the monitor to descramble a link that is armed and has its packets.
const SETTLE_POLLS: u32 = 30;
const TRAINING_RECORDS: u8 = 1;

// The monitor's end of the link, read over SCDC.
const SCDC_SOURCE_CONFIG: u8 = 0x20;
const SCDC_SCRAMBLER: u8 = 0x21;
const SCDC_STATUS: u8 = 0x40;
const SCDC_FLT_READY: u8 = 1 << 6;
const SCDC_LINK: [u8; 9] = [0x01, 0x02, 0x10, 0x20, 0x21, 0x31, 0x40, 0x41, 0x42];
/// The link's configuration, the scrambler's state, and the clock and lane locks.
const SCDC_SETTLED: [u8; 4] = [SCDC_SOURCE_CONFIG, SCDC_SCRAMBLER, SCDC_STATUS, 0x41];
const BUDGET_NS: u64 = 20_000_000_000;
/// A switch at run time gives up on further modes sooner: the screen is black meanwhile.
const SWITCH_BUDGET_NS: u64 = 8_000_000_000;
const COMMIT_TIMEOUT_NS: u64 = 3_000_000_000;
const FLIP_TIMEOUT_NS: u64 = 200_000_000;
const HEARTBEAT_FLIPS: u64 = 8;

// --- What a link carries ---

/// `SET_HDMI_FRL_CONFIG`'s rate code, 1 to 6.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrlRate(u8);

impl FrlRate {
    fn lanes_gbps(self) -> (u32, u32) {
        [(3, 3), (3, 6), (4, 6), (4, 8), (4, 10), (4, 12)][usize::from(self.0) - 1]
    }

    /// Uncompressed RGB at eight bits per colour with two channels of sound. The active part of
    /// a line may use time of its blanking, within what the sink buffers.
    fn carries(self, mode: &DisplayMode) -> bool {
        let (lanes, gbps) = self.lanes_gbps();
        let (lanes, hblank, hactive) = (f64::from(lanes), f64::from(mode.htotal() - mode.hactive), f64::from(mode.hactive));
        let clock = mode.pixel_hz as f64 * 1.005;
        let chars = lanes * f64::from(gbps) * 1e9 * (1.0 - 300e-6) / 18.0;
        let overhead = (lanes + 32.0 + 2.5) / (4.0 * 510.0 + lanes) + 0.003;
        let payload = chars * (1.0 - overhead) / clock;
        let borrowed = (1.5 * hactive - hactive * payload).max(0.0);
        let saved = (7.0 / 8.0 * (hblank - 64.0 - 7.0).max(0.0) - 4.0).max(0.0).floor();
        let line = (f64::from(mode.htotal()) * chars / clock).floor();
        hblank >= 64.0 && borrowed <= 400.0 && hblank * payload - borrowed >= hblank
            && (1.5 * hactive + hblank - saved) / line + overhead <= 1.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Link {
    Tmds,
    Frl(FrlRate),
}

impl core::fmt::Display for Link {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Tmds => write!(f, "TMDS"),
            Self::Frl(rate) => {
                let (lanes, gbps) = rate.lanes_gbps();
                write!(f, "FRL {lanes}x{gbps}")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HdmiMode {
    timing: DisplayMode,
    link: Link,
}

impl core::fmt::Display for HdmiMode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mhz = self.timing.refresh_mhz();
        write!(f, "{}x{}@{}.{:03} over {}", self.timing.hactive, self.timing.vactive, mhz / 1000, mhz % 1000, self.link)
    }
}

/// What the GPU's output and the monitor both do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LinkLimits {
    tmds_hz: u64,
    frl: u8,
}

/// The slowest link that carries `mode`: TMDS up to its limit, FRL above.
fn link_for(mode: &DisplayMode, limits: LinkLimits) -> Option<Link> {
    if mode.pixel_hz <= limits.tmds_hz {
        Some(Link::Tmds)
    } else {
        (1..=limits.frl.min(6)).map(FrlRate).find(|rate| rate.carries(mode)).map(Link::Frl)
    }
}

/// The firmware's mode stands for a listed one of its size whose rate is within half a hertz.
fn same_mode(a: &DisplayMode, b: &DisplayMode) -> bool {
    (a.hactive, a.vactive) == (b.hactive, b.vactive) && a.refresh_mhz().abs_diff(b.refresh_mhz()) <= 500
}

/// Every progressive mode of the monitor that a link carries uncompressed, largest first, then
/// fastest. The firmware's own is not among them: that one is lit as the firmware left it.
fn catalog(edid: &ParsedEdid, firmware: &DisplayMode, limits: LinkLimits) -> Vec<HdmiMode> {
    let mut listed = [DisplayMode::default(); MAX_EDID_MODES];
    let n = edid.filtered_modes(ModeFilter::default(), |mode| mode.refresh_mhz() != 0 && !same_mode(mode, firmware), &mut listed);
    listed[..n].iter().filter_map(|timing| Some(HdmiMode { timing: *timing, link: link_for(timing, limits)? })).collect()
}

/// Of the catalog, the modes of the firmware's size that are faster than the firmware's, fastest first.
fn faster_modes(catalog: &[HdmiMode], firmware: &DisplayMode) -> Vec<HdmiMode> {
    let firmware_mhz = firmware.refresh_mhz();
    let mut modes: Vec<HdmiMode> = catalog.iter().copied().filter(|mode| {
        firmware_mhz != 0 && (mode.timing.hactive, mode.timing.vactive) == (firmware.hactive, firmware.vactive)
            && mode.timing.refresh_mhz() > firmware_mhz
    }).collect();
    modes.sort_by_key(|mode| core::cmp::Reverse(mode.timing.refresh_mhz()));
    modes
}

// --- The monitor on the output ---

/// The monitor, what the output can show on it, and what it shows.
pub(super) struct DispInventory {
    connector: String,
    bus: String,
    edid: Option<Box<ParsedEdid>>,
    limits: LinkLimits,
    /// The head as the firmware lit it: the mode that always comes back.
    firmware: HeadMirrorSnapshot,
    firmware_mode: DisplayMode,
    firmware_avi: Option<AviFrame>,
    /// Every other mode, largest first, then fastest. None on a link this driver does not switch.
    modes: Vec<HdmiMode>,
    /// The mode on the screen, `None` for the firmware's.
    active: Option<HdmiMode>,
}

impl DispInventory {
    fn scanout(&self, mode: Option<HdmiMode>) -> ScanoutMode {
        ScanoutMode::of(&mode.map_or(self.firmware_mode, |mode| mode.timing))
    }

    /// The listed mode of that size nearest to `refresh_mhz`, within a hertz. `Some(None)`: the
    /// firmware's.
    fn find(&self, width: u32, height: u32, refresh_mhz: u32) -> Option<Option<HdmiMode>> {
        [(self.firmware_mode, None)].into_iter().chain(self.modes.iter().map(|mode| (mode.timing, Some(*mode))))
            .filter(|(timing, _)| (timing.hactive, timing.vactive) == (width, height))
            .map(|(timing, mode)| (timing.refresh_mhz().abs_diff(refresh_mhz), mode))
            .filter(|&(off, _)| off <= 1000)
            .min_by_key(|&(off, _)| off)
            .map(|(_, mode)| mode)
    }

    pub(super) fn snapshot(&self) -> DisplayInventory {
        let firmware = ScanoutMode::of(&self.firmware_mode);
        let rank = |mode: &ScanoutMode| (u64::from(mode.width) * u64::from(mode.height), mode.refresh_mhz);
        let mut modes: Vec<ScanoutMode> = self.modes.iter().map(|mode| ScanoutMode::of(&mode.timing)).collect();
        modes.insert(modes.partition_point(|mode| rank(mode) > rank(&firmware)), firmware);
        let native = self.edid.as_ref().map(|edid| edid.preferred_mode)
            .and_then(|mode| self.find(mode.hactive, mode.vactive, mode.refresh_mhz()))
            .map(|mode| self.scanout(mode));
        DisplayInventory {
            connector: self.connector.clone(),
            bus: self.bus.clone(),
            monitor: self.edid.as_ref().map_or_else(String::new, |edid| edid.display_name().to_owned()),
            fingerprint: self.edid.as_ref().map_or(0, |edid| edid.edid_fingerprint),
            active: self.scanout(self.active),
            native,
            modes,
        }
    }
}

/// A picture in VRAM the window can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ScanSurface {
    pub(super) phys: u64,
    pub(super) w: u32,
    pub(super) h: u32,
    pub(super) pitch: u32,
    pub(super) format: WindowFormat,
    pub(super) layout: SurfaceLayout,
}

impl ScanSurface {
    pub(super) fn flip(&self, notifier: Option<DispAddress>, interlock_core: bool) -> WindowFlip {
        WindowFlip {
            surface: DispAddress { address: self.phys, target: AddressTarget::PhysicalNvm },
            width: self.w, height: self.h, pitch: self.pitch,
            format: self.format, layout: self.layout,
            notifier, release: None, interlock_core,
        }
    }
}

// --- The order of a modeset ---

trait HdmiPort {
    /// Takes the head off its link, which then carries no picture.
    fn detach(&mut self) -> Result<(), NvError>;
    /// Routes the monitor to an output, stages the mode (`None`: the firmware's) and brings its
    /// link up. False: the link did not come up, and nothing of the mode stays staged.
    fn bring_up(&mut self, mode: Option<&HdmiMode>) -> Result<bool, NvError>;
    /// Drives the mode brought up last. False: the monitor does not show it.
    fn attach(&mut self, mode: Option<&HdmiMode>) -> Result<bool, NvError>;
    fn out_of_time(&self) -> bool;
}

/// The first of `modes` the monitor follows, else `None` with the firmware's mode back. A link
/// that did not come up is never driven, nor tried for a slower mode.
fn light_first(port: &mut impl HdmiPort, modes: &[HdmiMode]) -> Result<Option<HdmiMode>, NvError> {
    let mut down = Vec::new();
    for mode in modes {
        for _ in 0..TRIES {
            if down.contains(&mode.link) || port.out_of_time() {
                break;
            }
            port.detach()?;
            if !port.bring_up(Some(mode))? {
                down.push(mode.link);
            } else if port.attach(Some(mode))? {
                return Ok(Some(*mode));
            }
        }
    }
    port.detach()?;
    if port.bring_up(None)? && port.attach(None)? {
        Ok(None)
    } else {
        Err(NvError::FirmwareBad("the monitor did not go back to the firmware's mode"))
    }
}

/// The modes a switch to `target` tries in turn: the wanted one, then the one it leaves. The
/// firmware's (`None`) needs no other before it and follows every other.
fn switch_order(target: Option<HdmiMode>, before: Option<HdmiMode>) -> Vec<HdmiMode> {
    match target {
        Some(target) => [Some(target), before].into_iter().flatten().collect(),
        None => Vec::new(),
    }
}

// --- RM parameter blocks ---

fn words<const N: usize>(values: &[(usize, u32)]) -> [u8; N] {
    let mut p = [0; N];
    for &(at, v) in values {
        p[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    p
}

/// A display and one flag byte set: `SET_HDMI_ENABLE` and `SPECIFIC_CTRL_HDMI`.
fn switched_on(display_id: u32) -> [u8; 12] {
    let mut p = words(&[(4, display_id)]);
    p[8] = 1;
    p
}

/// The EDID of a `GET_EDID_V2` reply.
fn edid_from_reply(reply: &[u8]) -> Option<ParsedEdid> {
    (reply.len() == 16 + EDID_BYTES).then_some(())?;
    parse_edid_slice(&reply[16..16 + (le32(reply, 8) as usize).min(EDID_BYTES)]).ok()
}

/// The monitor's HDMI Forum block as RM takes it, once per connection.
fn sink_caps(display_id: u32, edid: &ParsedEdid) -> [u8; 12] {
    let caps = u32::from(edid.hdmi_20_max_tmds_mhz > 0) | u32::from(edid.hdmi_lte_340mcsc_scramble) << 1
        | u32::from(edid.hdmi_scdc_present) << 2 | u32::from(edid.hdmi_21_max_frl_rate.min(6)) << 3;
    words(&[(4, display_id), (8, caps)])
}

/// `fake`: RM sets the GPU's side up for the rate and trains nothing.
fn frl_config(display_id: u32, link: Link, fake: bool) -> [u8; 16] {
    let rate = match link {
        Link::Tmds => 0,
        Link::Frl(rate) => rate.0,
    };
    let mut p = words(&[(4, display_id), (8, u32::from(rate))]);
    p[0x0C] = u8::from(fake);
    p
}

/// Announces a change of the outputs to RM, and its end.
fn display_change(display_id: u32, begins: bool) -> [u8; 16] {
    words(&[(4, display_id), (0x0C, u32::from(begins))])
}

/// The SOR the reply routes `display_id` to.
fn assigned_sor(reply: &[u8], display_id: u32) -> Option<u32> {
    (reply.len() == 80).then_some(())?;
    (0..4).find(|&sor| le32(reply, 0x28 + sor * 8) & display_id != 0).map(|sor| sor as u32)
}

fn capacity_request(mode: &DisplayMode, rate: FrlRate) -> [u8; 132] {
    let (lanes, gbps) = rate.lanes_gbps();
    words(&[
        (0, 1), (0x04, lanes), (0x08, gbps), (0x0C, mode.pixel_hz.div_ceil(10_000) as u32),
        (0x10, mode.htotal()), (0x14, mode.hactive), (0x18, 8), (0x24, 2), (0x28, 48),
    ])
}

/// One head and one window, unscaled, as Core is about to be armed.
fn possible_request(head: &HeadMirrorSnapshot, window: u32, format: u32, usage: u32) -> Vec<u8> {
    use nvca7d::*;
    const ONE: u32 = 0x400;
    let t = head.timing();
    let bounds = head.word(HEAD_SET_HEAD_USAGE_BOUNDS);
    let idle = head.word(HEAD_SET_MIN_FRAME_IDLE);
    let mut p = words::<0x800>(&[
        // head[0]
        (0x08, head.head()), (0x0C, (t.pixel_clock_hz / 1000) as u32),
        (0x10, t.raster_size[0]), (0x14, t.raster_size[1]), (0x18, t.blank_start[0]), (0x1C, t.blank_start[1]),
        (0x20, t.blank_end[0]), (0x24, t.blank_end[1]), (0x34, 0x10), (0x3C, 0x10), (0x40, ONE), (0x44, ONE), (0x4C, idle),
        // window[0]
        (0x2E8, window), (0x2EC, head.head()), (0x2F0, format), (0x2F8, usage & 0x7FFF), (0x2FC, ONE), (0x300, ONE),
    ]).to_vec();
    (p[4], p[5]) = (1, 1);
    p[0x48] = 2; // output scaler taps
    p[0x50] = if bounds & 1 << 4 != 0 { 2 } else { 0 };
    p[0x51] = if bounds & 7 != 0 { 8 } else { 0 };
    p[0x304] = 2; // input scaler taps
    p[0x307] = if usage & 1 << 16 != 0 { 2 } else { 0 };
    p[0x308] = if usage & 1 << 28 != 0 { 2 } else { 0 };
    p
}

/// A refusal is an answer; a lost or broken exchange is not.
fn answered(reply: Result<Vec<u8>, NvError>) -> Result<Option<Vec<u8>>, NvError> {
    match reply {
        Ok(reply) => Ok(Some(reply)),
        Err(NvError::GspRpc { status, .. }) if status != crate::regs::NV_OK => Ok(None),
        Err(err) => Err(err),
    }
}

/// The firmware's AVI InfoFrame for another mode of the same colour format: the mode's CTA
/// code and picture shape, no pixel repetition, and the checksum where the hardware adds none.
fn avi_for(frame: AviFrame, mode: &DisplayMode) -> AviFrame {
    let [control, header, low0, high0, low1, high1, low2] = frame;
    let (mut hb, mut pb) = (header.to_le_bytes(), [0u8; 14]);
    pb[..4].copy_from_slice(&low0.to_le_bytes());
    pb[4..7].copy_from_slice(&high0.to_le_bytes()[..3]);
    pb[7..11].copy_from_slice(&low1.to_le_bytes());
    pb[11..].copy_from_slice(&high1.to_le_bytes()[..3]);
    let shape = match (mode.hactive * 3 == mode.vactive * 4, mode.hactive * 9 == mode.vactive * 16) {
        (true, _) => 1,
        (_, true) => 2,
        _ => 0,
    };
    pb[2] = pb[2] & !0x30 | shape << 4;
    pb[4] = mode.vic;
    pb[5] &= !0x0F;
    if mode.vic >= 128 {
        hb[1] = hb[1].max(3);
    }
    if control & AVI_CHKSUM_HW == 0 {
        pb[0] = 0u8.wrapping_sub(hb[..3].iter().chain(&pb[1..]).fold(0u8, |sum, &byte| sum.wrapping_add(byte)));
    }
    let word = |bytes: &[u8], keep: u32| bytes.iter().rev().fold(0u32, |word, &byte| word << 8 | u32::from(byte)) | keep;
    [
        control, word(&hb[..3], header & 0xFF00_0000), word(&pb[..4], 0), word(&pb[4..7], high0 & 0xFF00_0000),
        word(&pb[7..11], 0), word(&pb[11..], high1 & 0xFF00_0000), low2,
    ]
}

// --- The port ---

struct Port<'r, 'a, T: NvTransport> {
    rt: &'r mut Gb202Runtime<'a, T>,
    /// The head and its output as the firmware lit them.
    firmware: HeadMirrorSnapshot,
    /// The firmware's InfoFrame, where it sent one.
    avi: Option<AviFrame>,
    /// The monitor has SCDC to be asked over.
    sink_scdc: bool,
    /// The link that carries the picture, `None` while the head is detached.
    link: Option<Link>,
    /// The pictures at hand, the wanted mode's first: a mode shows the first one of its size.
    pictures: Vec<ScanSurface>,
    /// The picture on the window.
    shown: Option<ScanSurface>,
    /// What the first mode that was not lit failed on.
    why: Option<String>,
    /// The interval between the flips of the mode lit last.
    beat_ns: Option<u64>,
    deadline_ns: u64,
}

impl<T: NvTransport> HdmiPort for Port<'_, '_, T> {
    fn detach(&mut self) -> Result<(), NvError> {
        let Some(old) = self.link.take() else { return Ok(()) };
        let off = self.rt.disp.snapshot.detached();
        self.rt.commit_core(&off, &window_off()?)?;
        self.rt.disp.snapshot = off;
        self.shown = None;
        if let Link::Frl(_) = old {
            self.train(Link::Tmds, false)?;
        }
        Ok(())
    }

    fn bring_up(&mut self, mode: Option<&HdmiMode>) -> Result<bool, NvError> {
        if !self.enable(mode.map_or(Link::Tmds, |mode| mode.link))? {
            return self.failed("RM refused the HDMI output".into());
        }
        let Some(mode @ HdmiMode { link: link @ Link::Frl(_), .. }) = mode else { return Ok(true) };
        // RM trains the link of the head staged on the output, before the update arms it.
        let head = self.head(Some(mode))?;
        self.rt.stage_core(&head)?;
        self.sink_reports(SCDC_STATUS, SCDC_FLT_READY, READY_POLLS)?;
        for n in 0..TRAININGS {
            if n != 0 {
                self.rt.tx.delay_us(RETRAIN_US);
            }
            if self.train(*link, false)? {
                return Ok(true);
            }
            self.log_sink()?;
        }
        self.unstage()?;
        self.failed(format!("the {link} link did not train"))
    }

    fn attach(&mut self, mode: Option<&HdmiMode>) -> Result<bool, NvError> {
        let sor = self.rt.disp.sor;
        let head = self.head(mode)?;
        let Some(picture) = self.pictures.iter().copied().find(|picture| (picture.w, picture.h) == head.viewport()) else {
            return self.failed("no picture of the mode's size".into());
        };
        match self.rt.commit_core(&head, &picture.flip(None, true).pushbuf()?) {
            Ok(()) => {}
            // Another mode may still arm: the one before, or the firmware's.
            Err(NvError::FirmwareBad(why)) if mode.is_some() => return self.failed(why.into()),
            Err(err) => return Err(err),
        }
        self.rt.disp.snapshot = head;
        self.link = Some(mode.map_or(Link::Tmds, |mode| mode.link));
        self.shown = Some(picture);
        self.send_packets(mode)?;
        let armed = HeadMirrorSnapshot::read(head.head(), sor, |off| bar0_checked(self.rt.tx, off))?;
        if armed.timing() != head.timing() || armed.sor_control != head.sor_control {
            return self.failed(format!("the display armed {:?} on SOR {sor} ({:#x})", armed.timing(), armed.sor_control));
        }
        Ok(self.sink_follows(head.timing().pixel_clock_hz)? && self.beats(&head, picture, mode.is_some())?)
    }

    fn out_of_time(&self) -> bool {
        self.rt.tx.monotonic_ns() >= self.deadline_ns
    }
}

impl<T: NvTransport> Port<'_, '_, T> {
    /// The firmware's head with `mode` (`None`: its own) on the routed SOR.
    fn head(&self, mode: Option<&HdmiMode>) -> Result<HeadMirrorSnapshot, NvError> {
        let sor = self.rt.disp.sor;
        match mode {
            Some(HdmiMode { timing, link: Link::Tmds }) => self.firmware.with_mode(timing, sor, SorProtocol::SingleTmdsA),
            Some(HdmiMode { timing, link: Link::Frl(_) }) => self.firmware.with_mode(timing, sor, SorProtocol::HdmiFrl),
            None => self.firmware.on_sor(sor),
        }
    }

    fn log(&self, line: &str) {
        if let Some(log) = self.rt.log {
            log(&format!("[nv-rt] {line}"));
        }
    }

    /// A mode that is not lit, and why the first of them was not.
    fn failed(&mut self, why: String) -> Result<bool, NvError> {
        self.log(&why);
        if self.why.is_none() {
            self.why = Some(why);
        }
        Ok(false)
    }

    /// Routes the monitor to an SOR that carries `link` and has RM drive it as HDMI.
    fn enable(&mut self, link: Link) -> Result<bool, NvError> {
        self.route(link)?;
        let id = self.rt.disp.display_id;
        Ok(self.rt.disp_control(SET_HDMI_ENABLE, &switched_on(id))?.is_some())
    }

    /// Takes a head that was staged and not armed back off the output, and the rate off its link.
    fn unstage(&mut self) -> Result<(), NvError> {
        self.train(Link::Tmds, false)?;
        let detached = self.rt.disp.snapshot;
        self.rt.stage_core(&detached)
    }

    /// Keeps the monitor on its SOR where that one carries the link.
    fn route(&mut self, link: Link) -> Result<(), NvError> {
        let crossbar = self.rt.disp_control(GET_CAPS_V2, &[0; 2])?.is_some_and(|caps| caps.len() == 2 && caps[1] & 8 != 0);
        if !crossbar {
            return Ok(());
        }
        let (id, sor) = (self.rt.disp.display_id, self.rt.disp.sor);
        let fits = link == Link::Tmds || bar0_checked(self.rt.tx, SOR_CAP + sor * 8).is_ok_and(|caps| caps & SOR_CAP_FRL != 0);
        for exclude in [if fits { !(1u8 << sor) } else { 1 << sor }, 0] {
            let mut request = words::<80>(&[(4, id)]);
            request[8] = exclude;
            let reply = self.rt.disp_control(ASSIGN_SOR, &request)?;
            if let Some(assigned) = reply.and_then(|reply| assigned_sor(&reply, id)) {
                if assigned != sor {
                    self.log(&format!("SOR {sor} -> {assigned}"));
                }
                self.rt.disp.sor = assigned;
                return Ok(());
            }
        }
        Ok(())
    }

    /// Sets the link's rate; RM trains an FRL link unless `fake`. A failed training may come back
    /// as success with no rate. The first record the firmware posts while it configures a FRL
    /// link is logged whole: it names the failed check.
    fn train(&mut self, link: Link, fake: bool) -> Result<bool, NvError> {
        let request = frl_config(self.rt.disp.display_id, link, fake);
        let frl = matches!(link, Link::Frl(_));
        if frl {
            log_gfw_boot_progress("pre-frl", self.rt.tx, self.rt.log);
        }
        let start = self.rt.tx.monotonic_ns();
        self.rt.guard.rpc_mut().dump_records(if frl { TRAINING_RECORDS } else { 0 });
        let reply = self.rt.disp_control(SET_HDMI_FRL_CONFIG, &request);
        self.rt.guard.rpc_mut().dump_records(0);
        let reply = reply?;
        let ms = (self.rt.tx.monotonic_ns() - start) / 1_000_000;
        let got = reply.as_ref().filter(|reply| reply.len() == request.len()).map(|reply| (le32(reply, 8) & 7, reply[13] != 0));
        let up = got.is_some_and(|(rate, _)| rate == le32(&request, 8));
        // The check a refusal's records name: the boot firmware's progress, in bits 7:0.
        let progress = self.rt.tx.bar0_read32(crate::regs::NV_PGC6_AON_SECURE_SCRATCH_GROUP_05);
        let untrained = if fake { ", not trained" } else { "" };
        self.log(&match got {
            Some((rate, kept)) => format!("link {link}{untrained}: rate {rate}{} after {ms} ms", if kept { ", as it was" } else { "" }),
            None => format!("link {link}{untrained}: refused after {ms} ms, boot firmware progress {progress:#010x}"),
        });
        Ok(up)
    }

    /// One FRL configuration that trains nothing, on a detached head: it tells a wait inside the
    /// training from one in every FRL configuration. Nothing is attached on it, and the link
    /// goes back to no rate.
    fn configure_untrained(&mut self, mode: &HdmiMode) -> Result<(), NvError> {
        if !self.enable(mode.link)? {
            self.log("RM refused the HDMI output");
            return Ok(());
        }
        let head = self.head(Some(mode))?;
        self.rt.stage_core(&head)?;
        self.log_sink()?;
        let up = self.train(mode.link, true)?;
        self.log(&format!("{mode}: the GPU's side of the link {} without a trained monitor", if up { "comes up" } else { "does not come up" }));
        self.log_sink()?;
        self.unstage()
    }

    fn scdc(&mut self, offset: u8) -> Result<Option<u8>, NvError> {
        let mut request = words::<12>(&[(4, self.rt.disp.display_id)]);
        request[8] = offset;
        Ok(self.rt.disp_control(GET_HDMI_SCDC_DATA, &request)?.filter(|reply| reply.len() == 12).map(|reply| reply[9]))
    }

    /// Asks the monitor `polls` times, 25 ms apart, until it reports one of `bits`. `None`: it
    /// does not answer.
    fn sink_reports(&mut self, offset: u8, bits: u8, polls: u32) -> Result<Option<bool>, NvError> {
        for _ in 0..polls {
            match self.scdc(offset)? {
                Some(value) if value & bits != 0 => return Ok(Some(true)),
                Some(_) => self.rt.tx.delay_us(SINK_POLL_US),
                None => return Ok(None),
            }
        }
        Ok(Some(false))
    }

    fn sink_state(&mut self, offsets: &[u8]) -> Result<String, NvError> {
        let mut state = String::new();
        for &offset in offsets {
            state += &self.scdc(offset)?.map_or(format!(" {offset:02x}:--"), |value| format!(" {offset:02x}:{value:02x}"));
        }
        Ok(state)
    }

    fn log_sink(&mut self) -> Result<(), NvError> {
        let state = self.sink_state(&SCDC_LINK)?;
        self.log(&format!("monitor SCDC{state}"));
        Ok(())
    }

    /// Asks the monitor about its end of the link, once the mode is armed and its packets are
    /// sent. A scrambled TMDS link has 750 ms to be descrambled. A trained FRL link is up
    /// already, and a monitor that does not answer is taken to follow.
    fn sink_follows(&mut self, clock_hz: u64) -> Result<bool, NvError> {
        let scrambled = self.link == Some(Link::Tmds) && clock_hz > TMDS_UNSCRAMBLED_HZ;
        if !scrambled && !self.sink_scdc {
            return Ok(true);
        }
        let descrambles = if scrambled { self.sink_reports(SCDC_SCRAMBLER, 1, SETTLE_POLLS)? } else { None };
        let config = if scrambled { self.scdc(SCDC_SOURCE_CONFIG)? } else { None };
        let state = self.sink_state(&SCDC_SETTLED)?;
        if descrambles == Some(false) || config.is_some_and(|config| config & 3 != 3) {
            return self.failed(format!("the monitor does not descramble the link (SCDC{state})"));
        }
        self.log(&format!("monitor SCDC{state}"));
        Ok(true)
    }

    /// Times a few flips of the picture: the head runs at the mode's rate, within a tenth. The
    /// firmware's own mode is the last there is, so its flips are timed and not judged.
    fn beats(&mut self, head: &HeadMirrorSnapshot, picture: ScanSurface, judged: bool) -> Result<bool, NvError> {
        self.beat_ns = self.rt.measured_interval_ns(picture, HEARTBEAT_FLIPS)?;
        if !judged {
            return Ok(true);
        }
        match (self.beat_ns, head.timing().frame_interval_ns()) {
            (Some(ns), Some(mode_ns)) if ns.abs_diff(mode_ns) * 10 <= mode_ns => Ok(true),
            (Some(ns), Some(mode_ns)) => self.failed(format!("a flip takes {ns} ns, a frame of the mode {mode_ns} ns")),
            _ => self.failed("the display takes no flips in the mode".into()),
        }
    }

    fn packet(&self, offset: u32) -> u32 {
        offset + self.rt.disp.head * PACKET_STRIDE
    }

    /// The mode's AVI InfoFrame, AVMUTE cleared where it was left set, and RM told that the
    /// packets are on: all before the monitor is asked whether it follows.
    fn send_packets(&mut self, mode: Option<&HdmiMode>) -> Result<(), NvError> {
        let Some(frame) = self.avi else { return Ok(()) };
        let [control, body @ ..] = mode.map_or(frame, |mode| avi_for(frame, &mode.timing));
        let tx = self.rt.tx;
        tx.bar0_write32(self.packet(AVI_INFOFRAME), control & !1);
        for (offset, word) in AVI_WORDS.into_iter().zip(body) {
            tx.bar0_write32(self.packet(AVI_INFOFRAME + offset), word);
        }
        tx.bar0_write32(self.packet(AVI_INFOFRAME), control);
        if let (Ok(control), Ok(flags)) = (bar0_checked(tx, self.packet(GCP_CONTROL)), bar0_checked(tx, self.packet(GCP_SB0))) {
            if flags & GCP_SET_AVMUTE != 0 {
                self.log(&format!("clearing AVMUTE (control packet {control:#x}, flags {flags:#x})"));
                tx.bar0_write32(self.packet(GCP_CONTROL), control & !1);
                tx.bar0_write32(self.packet(GCP_SB0), flags & !0xFF | GCP_CLEAR_AVMUTE);
                tx.bar0_write32(self.packet(GCP_CONTROL), control | 1);
            }
        }
        let id = self.rt.disp.display_id;
        if self.rt.disp_control(SPECIFIC_CTRL_HDMI, &switched_on(id))?.is_none() {
            self.log("RM refused the HDMI packet control");
        }
        Ok(())
    }
}

impl<'a, T: NvTransport> Gb202Runtime<'a, T> {
    fn disp_control(&mut self, cmd: u32, params: &[u8]) -> Result<Option<Vec<u8>>, NvError> {
        self.rm.with_rpc(self.guard.rpc_mut(), |objs| answered(objs.control(DISP_COMMON, cmd, params)))
    }

    fn log_display(&self, line: &str) {
        if let Some(log) = self.log {
            log(&format!("[nv-rt] {line}"));
        }
    }

    /// The firmware's surface.
    pub(super) fn gop_surface(&self) -> ScanSurface {
        let disp = &self.disp;
        ScanSurface { phys: disp.gop_addr, w: disp.gop_w, h: disp.gop_h, pitch: disp.gop_pitch, format: WindowFormat::A8R8G8B8, layout: SurfaceLayout::Pitch }
    }

    /// Hands the display the head's methods without an update: they wait to be armed.
    fn stage_core(&mut self, head: &HeadMirrorSnapshot) -> Result<(), NvError> {
        let mut core = DispPushBuf::new();
        head.arm(&mut core)?;
        core.window_owner(self.disp.window, Some(self.disp.head))?;
        let wstride = self.disp.window * nvca7d::WINDOW_STRIDE;
        core.method(nvca7d::WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS + wstride, &[self.disp.pre_core_fmt])?;
        core.method(nvca7d::WINDOW_SET_WINDOW_USAGE_BOUNDS + wstride, &[window_fetch_bound(self.disp.pre_core_use, head.viewport().0)])?;
        if self.disp.pre_core_phys != 0 {
            core.window_physical(self.disp.window, self.disp.pre_core_phys)?;
        }
        let shared = self.disp_core.as_mut().ok_or(NvError::InvalidArg("GB202 display core not open"))?;
        shared.put = write_disp_words_ring(&shared.pb, shared.put, &core.words)?;
        fence(Ordering::SeqCst);
        self.tx.bar0_write32(shared.put_reg, shared.put);
        Ok(())
    }

    /// Arms the head and the window together and waits until the display has taken both.
    fn commit_core(&mut self, head: &HeadMirrorSnapshot, window: &DispPushBuf) -> Result<(), NvError> {
        self.stage_core(head)?;
        self.commit_window(DispPushBuf::new(), window)
    }

    pub(super) fn restore_unbound_window(&mut self) -> Result<(), NvError> {
        let owner = (self.disp.restore == WindowRestore::Unbound).then_some(self.disp.head);
        let mut core = DispPushBuf::new();
        core.window_owner(self.disp.window, owner)?;
        self.commit_window(core, &window_off()?)
    }

    fn commit_window(&mut self, mut core: DispPushBuf, window: &DispPushBuf) -> Result<(), NvError> {
        let ch = self.disp.channels.as_mut().ok_or(NvError::InvalidArg("GB202 scanout channels not open"))?;
        let notifier = DispAddress { address: ch.core_notif.dma(), target: AddressTarget::PhysicalPciCoherent };
        core.method(nvca7d::SET_SURFACE_ADDRESS_HI_NOTIFIER, &notifier.words()?)?;
        core.method(nvca7d::SET_NOTIFIER_CONTROL, &[nvca7d::NOTIFY_ENABLE])?;
        core.method(nvca7d::SET_INTERLOCK_FLAGS, &[0, 1 << self.disp.window])?;
        core.method(nvca7d::UPDATE, &[nvca7d::RELEASE_ELV])?;

        let mut idle = [0u8; 16];
        DispNotifier::arm_not_begun(&mut idle);
        ch.core_notif.write(0, &idle)?;
        ch.core_notif.sync_range(0, 16)?;
        ch.win_put = write_disp_words_ring(&ch.win_pb, ch.win_put, &window.words)?;
        let shared = self.disp_core.as_mut().ok_or(NvError::InvalidArg("GB202 display core not open"))?;
        shared.put = write_disp_words_ring(&shared.pb, shared.put, &core.words)?;
        fence(Ordering::SeqCst);
        self.tx.bar0_write32(ch.win_put_reg, ch.win_put);
        self.tx.bar0_write32(shared.put_reg, shared.put);

        let deadline = self.tx.monotonic_ns() + COMMIT_TIMEOUT_NS;
        loop {
            self.rm.with_rpc(self.guard.rpc_mut(), |objs| objs.check_channel_events())?;
            let Some(ch) = self.disp.channels.as_ref() else { unreachable!() };
            if read_notifier_at(&ch.core_notif, 0)?.status == NotifierStatus::Finished {
                return Ok(());
            }
            if self.tx.monotonic_ns() >= deadline {
                return Err(NvError::FirmwareBad("the display did not take a modeset"));
            }
            self.tx.delay_us(200);
        }
    }

    /// The interval between refreshes, timed over `flips` flips of `picture` that take one
    /// refresh each.
    fn measured_interval_ns(&mut self, picture: ScanSurface, flips: u64) -> Result<Option<u64>, NvError> {
        let mut first = 0;
        for n in 0..=flips {
            let slot = (n & 1) as usize;
            let Some(ch) = self.disp.channels.as_mut() else { return Ok(None) };
            let notifier = DispAddress { address: ch.win_sync.dma() + WIN_NOTIF_OFF[slot] as u64, target: AddressTarget::PhysicalPciCoherent };
            let words = picture.flip(Some(notifier), false).pushbuf()?.words;
            let mut idle = [0u8; 16];
            DispNotifier::arm_not_begun(&mut idle);
            ch.win_sync.write(WIN_NOTIF_OFF[slot], &idle)?;
            ch.win_sync.sync_range(WIN_NOTIF_OFF[slot], 16)?;
            ch.win_put = write_disp_words_ring(&ch.win_pb, ch.win_put, &words)?;
            fence(Ordering::SeqCst);
            self.tx.bar0_write32(ch.win_put_reg, ch.win_put);
            let deadline = self.tx.monotonic_ns() + FLIP_TIMEOUT_NS;
            while read_notifier_at(&ch.win_sync, WIN_NOTIF_OFF[slot])?.status == NotifierStatus::NotBegun {
                if self.tx.monotonic_ns() >= deadline {
                    return Ok(None);
                }
                self.tx.delay_us(20);
            }
            if n == 0 {
                first = self.tx.monotonic_ns();
            }
        }
        Ok(Some((self.tx.monotonic_ns() - first) / flips.max(1)))
    }

    /// RM's own word on a mode, where it gives one: the link's capacity and the display's
    /// bandwidth for the head as it would be armed.
    fn possible(&mut self, firmware: &HeadMirrorSnapshot, mode: &HdmiMode) -> Result<bool, NvError> {
        if let Link::Frl(rate) = mode.link {
            if let Some(reply) = self.disp_control(FRL_CAPACITY, &capacity_request(&mode.timing, rate))?.filter(|reply| reply.len() == 132) {
                self.log_display(&format!("{mode}: link capacity video={} audio={}", reply[0x48], reply[0x45]));
                if reply[0x48] == 0 {
                    return Ok(false);
                }
            }
        }
        let disp = &self.disp;
        let Ok(head) = firmware.with_mode(&mode.timing, disp.sor, SorProtocol::SingleTmdsA) else { return Ok(false) };
        let usage = window_fetch_bound(disp.pre_core_use, mode.timing.hactive);
        let request = possible_request(&head, disp.window, disp.pre_core_fmt, usage);
        let reply = self.rm.with_rpc(self.guard.rpc_mut(), |objs| answered(objs.control(DISP_SW, IS_MODE_POSSIBLE, &request)))?;
        let Some(reply) = reply.filter(|reply| reply.len() == request.len()) else { return Ok(true) };
        let possible = reply[0x770] != 0 && reply[0x7DC] <= 1;
        if !possible || mode.timing.pixel_hz > TMDS_UNSCRAMBLED_HZ {
            self.log_display(&format!(
                "{mode}: possible={} display clock {} kHz, {} of {} tiles", reply[0x770], le32(&reply, 0x7D4), reply[0x7DC], le32(&reply, 0x7D8)
            ));
        }
        Ok(possible)
    }

    /// The output's name from its connector and its place among the connectors of that kind.
    fn connector_name(&mut self, dp: bool) -> Result<String, NvError> {
        let id = self.disp.display_id;
        let connector = |rt: &mut Self, display: u32| -> Result<Option<Connector>, NvError> {
            Ok(rt.disp_control(GET_CONNECTOR_DATA, &Connector::request(display))?.and_then(|reply| Connector::parse(&reply, display)))
        };
        let own = connector(self, id)?;
        let mut all = Vec::new();
        if own.is_some() {
            let supported = self.disp_control(GET_SUPPORTED, &[0; 12])?.filter(|reply| reply.len() == 12).map_or(0, |reply| le32(&reply, 4));
            for display in (0..32).map(|bit| 1u32 << bit).filter(|&display| supported & display != 0 && display != id) {
                all.extend(connector(self, display)?);
            }
        }
        Ok(Connector::name(own, &all, dp))
    }

    fn firmware_avi(&self) -> Option<AviFrame> {
        let mut frame = [0; 1 + AVI_WORDS.len()];
        let read = [0].into_iter().chain(AVI_WORDS).zip(&mut frame)
            .try_for_each(|(offset, word)| bar0_checked(self.tx, AVI_INFOFRAME + self.disp.head * PACKET_STRIDE + offset).map(|v| *word = v));
        (read.is_ok() && frame[0] & 1 != 0).then_some(frame)
    }

    /// Reads the monitor and what the output can show on it, once and while the firmware's mode
    /// is on the screen. That mode is always one of them. A monitor without a readable EDID, or
    /// a link this driver does not switch, has that mode alone.
    pub(super) fn probe_display_inventory(&mut self) -> Result<(), NvError> {
        if self.disp.inventory.is_some() {
            return Ok(());
        }
        let firmware = self.disp.snapshot;
        let (id, sor) = (self.disp.display_id, self.disp.sor);
        let protocol = firmware.sor_control >> 8 & 0xF;
        let dp = protocol == SorProtocol::DpA as u32 || protocol == SorProtocol::DpB as u32;
        let switched = protocol == SorProtocol::SingleTmdsA as u32
            && self.disp.restore == WindowRestore::Surface && self.disp.gop_addr & 15 == 0;
        let edid = self.disp_control(GET_EDID_V2, &words::<{ 16 + EDID_BYTES }>(&[(4, id), (8, EDID_BYTES as u32)]))?
            .and_then(|reply| edid_from_reply(&reply)).map(Box::new);
        let connector = self.connector_name(dp)?;
        let pci = self.tx.pci_desc().addr;
        let firmware_mode = firmware.timing().display_mode();
        let mut inventory = DispInventory {
            connector, bus: format!("{:04x}:{:02x}:{:02x}.{:x}", pci.segment, pci.bus, pci.dev, pci.func),
            edid, limits: LinkLimits { tmds_hz: 0, frl: 0 }, firmware, firmware_mode,
            firmware_avi: self.firmware_avi(), modes: Vec::new(), active: None,
        };
        let listed = inventory.edid.as_ref().map_or(0, |edid| edid.modes().len());
        if let Some(edid) = inventory.edid.as_deref().filter(|_| switched) {
            let gpu_frl = self.disp_control(GET_HDMI_GPU_CAPS, &[0; 8])?.filter(|reply| reply.len() == 8).map_or(0, |reply| (le32(&reply, 4) & 7) as u8);
            let gpu_tmds = bar0_checked(self.tx, SOR_CLK_CAP + sor * 4).map_or(0, |caps| u64::from(caps >> 16 & 0xFF) * 10_000_000);
            inventory.limits = LinkLimits {
                tmds_hz: TMDS_UNSCRAMBLED_HZ.max(u64::from(edid.hdmi_20_max_tmds_mhz) * 1_000_000)
                    .min(if gpu_tmds == 0 { TMDS_UNSCRAMBLED_HZ } else { gpu_tmds }).min(TMDS_MAX_HZ),
                frl: edid.hdmi_21_max_frl_rate.min(gpu_frl),
            };
            self.disp_control(SET_HDMI_SINK_CAPS, &sink_caps(id, edid))?;
            let asked = self.rm.with_rpc(self.guard.rpc_mut(), |objs| Ok(objs.alloc(DEVICE, DISP_SW, Allocation::DisplaySw).is_ok()))?;
            if !asked {
                self.log_display("no display bandwidth query");
            }
            for mode in catalog(edid, &firmware_mode, inventory.limits) {
                if self.possible(&firmware, &mode)? {
                    inventory.modes.push(mode);
                }
            }
            self.log_display(&format!(
                "monitor TMDS {} MHz, FRL {}, SCDC {}, scrambling below 340 MHz {} (GPU TMDS {} MHz, FRL {gpu_frl})",
                edid.hdmi_20_max_tmds_mhz, edid.hdmi_21_max_frl_rate, edid.hdmi_scdc_present, edid.hdmi_lte_340mcsc_scramble, gpu_tmds / 1_000_000
            ));
        }
        let shown = inventory.snapshot();
        self.log_display(&format!(
            "display {} on {}: \"{}\" EDID {:016x}, {listed} modes listed, {} to show, now {}x{}@{}.{:03}",
            shown.connector, shown.bus, shown.monitor, shown.fingerprint, shown.modes.len(),
            shown.active.width, shown.active.height, shown.active.refresh_mhz / 1000, shown.active.refresh_mhz % 1000
        ));
        self.disp.inventory = Some(inventory);
        Ok(())
    }

    pub(super) fn display_inventory(&self) -> Option<DisplayInventory> {
        self.disp.inventory.as_ref().map(DispInventory::snapshot)
    }

    /// A port on the monitor as it is now. `wanted`: the picture a mode of another size starts with.
    fn port(&mut self, wanted: Option<ScanSurface>, budget_ns: u64) -> Option<Port<'_, 'a, T>> {
        let inventory = self.disp.inventory.as_ref()?;
        let shown = self.disp.channels.as_ref()?.shown;
        Some(Port {
            firmware: inventory.firmware,
            avi: inventory.firmware_avi,
            sink_scdc: inventory.edid.as_ref().is_some_and(|edid| edid.hdmi_scdc_present),
            link: Some(inventory.active.map_or(Link::Tmds, |mode| mode.link)),
            pictures: wanted.into_iter().chain(shown).chain([self.gop_surface()]).collect(),
            shown, why: None, beat_ns: None,
            deadline_ns: self.tx.monotonic_ns() + budget_ns,
            rt: self,
        })
    }

    /// Lights the first of `modes` the monitor follows, else the firmware's (`None`), and keeps
    /// what is on the screen then. With it: why the first mode that was not lit failed.
    fn switch(&mut self, wanted: Option<ScanSurface>, modes: &[HdmiMode], budget_ns: u64) -> Result<(Option<HdmiMode>, Option<String>), NvError> {
        let id = self.disp.display_id;
        let mut port = self.port(wanted, budget_ns).ok_or(NvError::InvalidArg("GB202 scanout channels not open"))?;
        port.rt.disp_control(SPECIFIC_DISPLAY_CHANGE, &display_change(id, true))?;
        let lit = light_first(&mut port, modes);
        let (shown, why, beat_ns) = (port.shown, port.why.take(), port.beat_ns);
        self.disp_control(SPECIFIC_DISPLAY_CHANGE, &display_change(id, false))?;
        (self.disp.vp_w, self.disp.vp_h) = self.disp.snapshot.viewport();
        let mut mode = self.disp.snapshot.timing().display_mode();
        (mode.hactive, mode.vactive) = (self.disp.vp_w, self.disp.vp_h);
        self.layout.set_head_mode(0, mode, None);
        if let Some(ch) = self.disp.channels.as_mut() {
            (ch.shown, ch.fresh) = (shown, true);
        }
        let lit = lit?;
        if let Some(inventory) = self.disp.inventory.as_mut() {
            inventory.active = lit;
        }
        let mode = lit.map_or_else(|| format!("{}x{} as the firmware lit it", self.disp.vp_w, self.disp.vp_h), |mode| mode.to_string());
        let hz = beat_ns.map_or("no flips".into(), |ns| format!("{:.2} Hz", 1e9 / ns.max(1) as f64));
        self.log_display(&format!("physical scanout {mode}, measured {hz}"));
        Ok((lit, why))
    }

    /// What the caller asked for at setup, beyond the firmware's mode.
    pub(super) fn light_at_setup(&mut self, policy: DisplayPolicy) -> Result<(), NvError> {
        let Some(inventory) = self.disp.inventory.as_ref().filter(|inventory| inventory.active.is_none()) else { return Ok(()) };
        let faster = faster_modes(&inventory.modes, &inventory.firmware_mode);
        let frl = inventory.modes.iter().filter(|mode| matches!(mode.link, Link::Frl(_))).max_by_key(|mode| mode.timing.refresh_mhz()).copied();
        if policy.frl_diagnostic {
            match frl {
                Some(mode) => self.diagnose_frl(&mode)?,
                None => self.log_display("no FRL mode to diagnose"),
            }
        }
        if policy.auto_fastest && !faster.is_empty() {
            self.switch(None, &faster, BUDGET_NS)?;
        }
        Ok(())
    }

    /// Configures the link of `mode` once without training it, the head detached throughout, and
    /// puts the firmware's mode back.
    fn diagnose_frl(&mut self, mode: &HdmiMode) -> Result<(), NvError> {
        let id = self.disp.display_id;
        let mut port = self.port(None, BUDGET_NS).ok_or(NvError::InvalidArg("GB202 scanout channels not open"))?;
        port.rt.disp_control(SPECIFIC_DISPLAY_CHANGE, &display_change(id, true))?;
        port.detach()?;
        port.configure_untrained(mode)?;
        let back = port.bring_up(None)? && port.attach(None)?;
        let shown = port.shown;
        self.disp_control(SPECIFIC_DISPLAY_CHANGE, &display_change(id, false))?;
        if let Some(ch) = self.disp.channels.as_mut() {
            (ch.shown, ch.fresh) = (shown, true);
        }
        if back { Ok(()) } else { Err(NvError::FirmwareBad("the monitor did not go back to the firmware's mode")) }
    }

    /// Switches the monitor to its listed mode of that size nearest to `refresh_mhz`. `first`: the
    /// cleared picture a mode of another size starts with; a mode of the size on the screen
    /// keeps the picture it shows. The caller's last flip has latched. Waits for the monitor:
    /// a fraction of a second where it follows, seconds where a link does not train. When it
    /// does not follow, the mode before comes back with its picture, else the firmware's.
    pub(super) fn set_display_mode(&mut self, width: u32, height: u32, refresh_mhz: u32, first: Option<&Surface3d>) -> Result<ModesetOutcome, NvError> {
        let refused = |why: &str| Ok(ModesetOutcome::Refused(why.into()));
        let Some(inventory) = self.disp.inventory.as_ref() else { return refused("the display was not set up") };
        let Some(target) = inventory.find(width, height, refresh_mhz) else { return refused("the monitor lists no such mode") };
        let before = inventory.active;
        if target == before {
            return Ok(ModesetOutcome::Applied(inventory.scanout(before)));
        }
        match self.disp.channels.as_ref() {
            None => return refused("the display was not set up"),
            Some(ch) if ch.in_flight.is_some() => return refused("a flip is still on its way to the monitor"),
            Some(_) => {}
        }
        if !matches!(self.disp.state, ScanoutState::Firmware | ScanoutState::Live) {
            return refused("the display is not taking flips");
        }
        let wanted = first.map(|surface| self.scan_surface(surface)).transpose()?;
        if (width, height) != (self.disp.vp_w, self.disp.vp_h) && wanted.is_none_or(|picture| (picture.w, picture.h) != (width, height)) {
            return Err(NvError::InvalidArg("a mode of another size starts with a picture of its size"));
        }
        let (lit, why) = self.switch(wanted, &switch_order(target, before), SWITCH_BUDGET_NS)?;
        let Some(inventory) = self.disp.inventory.as_ref() else { unreachable!() };
        let now = inventory.scanout(lit);
        Ok(if lit == target {
            ModesetOutcome::Applied(now)
        } else {
            ModesetOutcome::RolledBack(now, why.unwrap_or_else(|| "the monitor did not follow".into()))
        })
    }

    /// A caller's block-linear colour surface in the VRAM heap, as the window shows it.
    pub(super) fn scan_surface(&self, surface: &Surface3d) -> Result<ScanSurface, NvError> {
        let format = match surface.format {
            SurfaceFormat::Bgra8 => WindowFormat::A8R8G8B8,
            SurfaceFormat::Rgba8 => WindowFormat::A8B8G8R8,
            _ => return Err(NvError::InvalidArg("GB202 flip requires BGRA8 or RGBA8")),
        };
        if *surface != Surface3d::color_blocklinear(surface.ptr, surface.w, surface.h, surface.format)? {
            return Err(NvError::InvalidArg("GB202 flip surface dimensions or layout mismatch"));
        }
        Ok(ScanSurface { phys: self.va_to_vram_phys(surface)?, w: surface.w, h: surface.h, pitch: surface.pitch, format, layout: surface.layout })
    }

    /// Before the screen goes back to the firmware's surface: the firmware's mode.
    pub(super) fn restore_firmware_mode(&mut self) -> Result<(), NvError> {
        if self.disp.inventory.as_ref().is_some_and(|inventory| inventory.active.is_some()) {
            self.switch(None, &[], BUDGET_NS)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timing(khz: u64, [hactive, hfp, hsync, hbp]: [u32; 4], [vactive, vfp, vsync, vbp]: [u32; 4]) -> DisplayMode {
        DisplayMode { pixel_hz: khz * 1000, hactive, hfp, hsync, hbp, vactive, vfp, vsync, vbp, hsync_high: true, ..DisplayMode::default() }
    }

    fn mode(hz: u64, [hfp, hsync, hbp]: [u32; 3], [vfp, vsync, vbp]: [u32; 3]) -> DisplayMode {
        DisplayMode { pixel_hz: hz, hactive: 3440, hfp, hsync, hbp, vactive: 1440, vfp, vsync, vbp, hsync_high: true, ..DisplayMode::default() }
    }

    const FAST: LinkLimits = LinkLimits { tmds_hz: 600_000_000, frl: 6 };
    const FULL_HD: [u32; 4] = [1920, 88, 44, 148];

    /// The 23 modes of an ultrawide 240 Hz monitor, and the 60 Hz one the firmware lit.
    fn ultrawide() -> (ParsedEdid, DisplayMode) {
        let h = [8, 32, 120];
        let m60 = mode(320_010_000, h, [13, 8, 20]);
        let mut edid = ParsedEdid::fixed_panel(m60, 795, 332, b"MONITOR");
        let wide = [2560, 48, 32, 80];
        let subsampled = timing(594_000, [3840, 176, 88, 296], [2160, 8, 10, 72]);
        for m in [
            mode(458_500_000, [48, 32, 80], [3, 10, 46]),
            mode(265_250_000, [48, 32, 80], [3, 10, 21]),
            mode(1_399_310_000, h, [82, 8, 89]),
            mode(659_030_000, h, [35, 8, 42]),
            mode(800_170_000, h, [44, 8, 51]),
            DisplayMode { hactive: 2560, ..mode(1_000_000_000, h, [82, 8, 89]) },
            DisplayMode { interlaced: true, ..mode(900_000_000, h, [82, 8, 89]) },
            subsampled,
            timing(497_750, wide, [1440, 3, 5, 77]),
            timing(241_500, wide, [1440, 3, 5, 33]),
            DisplayMode { vic: 63, ..timing(297_000, FULL_HD, [1080, 4, 5, 36]) },
            DisplayMode { vic: 16, ..timing(148_500, FULL_HD, [1080, 4, 5, 36]) },
            DisplayMode { vic: 31, ..timing(148_500, [1920, 528, 44, 148], [1080, 4, 5, 36]) },
            DisplayMode { vic: 5, interlaced: true, ..timing(74_250, FULL_HD, [540, 2, 5, 15]) },
            timing(108_000, [1280, 48, 112, 248], [1024, 1, 3, 38]),
            DisplayMode { vic: 4, ..timing(74_250, [1280, 110, 40, 220], [720, 5, 5, 20]) },
            DisplayMode { vic: 19, ..timing(74_250, [1280, 440, 40, 220], [720, 5, 5, 20]) },
            timing(65_000, [1024, 24, 136, 160], [768, 3, 6, 29]),
            timing(40_000, [800, 40, 128, 88], [600, 1, 4, 23]),
            DisplayMode { vic: 17, ..timing(27_000, [720, 12, 64, 68], [576, 5, 5, 39]) },
            DisplayMode { vic: 2, ..timing(27_000, [720, 16, 62, 60], [480, 9, 6, 30]) },
            DisplayMode { vic: 1, ..timing(25_175, [640, 16, 96, 48], [480, 10, 2, 33]) },
        ] {
            edid.mode_info[edid.mode_count].ycbcr420_only = m == subsampled;
            edid.modes[edid.mode_count] = m;
            edid.mode_count += 1;
        }
        (edid, m60)
    }

    fn ladder(edid: &ParsedEdid, firmware: &DisplayMode, limits: LinkLimits) -> Vec<(u32, Link)> {
        faster_modes(&catalog(edid, firmware, limits), firmware).iter().map(|m| (m.timing.refresh_mhz() / 1000, m.link)).collect()
    }

    #[test]
    fn the_fastest_mode_takes_the_slowest_link_that_carries_it() {
        let (edid, firmware) = ultrawide();
        let frl = |rate| Link::Frl(FrlRate(rate));
        assert_eq!(ladder(&edid, &firmware, FAST), [(240, frl(5)), (144, frl(3)), (120, frl(3)), (84, Link::Tmds)]);
        assert_eq!(ladder(&edid, &firmware, LinkLimits { frl: 4, ..FAST }), [(144, frl(3)), (120, frl(3)), (84, Link::Tmds)]);
        assert_eq!(ladder(&edid, &firmware, LinkLimits { frl: 0, ..FAST }), [(84, Link::Tmds)]);
        assert_eq!(ladder(&edid, &firmware, LinkLimits { tmds_hz: 340_000_000, frl: 0 }), []);
        let other = DisplayMode { hactive: 1600, vactive: 900, ..firmware };
        assert!(ladder(&edid, &other, FAST).is_empty());
        let stopped = DisplayMode { pixel_hz: 0, ..firmware };
        assert!(ladder(&edid, &stopped, FAST).is_empty());
    }

    #[test]
    fn link_capacity_matches_the_published_reduced_blanking_results() {
        for (hz, vblank, rate) in [(644_160_000, 85, 2), (782_115_000, 103, 3), (1_367_731_000, 179, 5)] {
            let m = mode(hz, [8, 32, 40], [vblank - 14, 8, 6]);
            assert_eq!((1..=6).find(|&r| FrlRate(r).carries(&m)), Some(rate), "{hz}");
        }
        assert!(!FrlRate(6).carries(&mode(320_010_000, [8, 32, 23], [13, 8, 20])));
    }

    /// The monitor of `ultrawide` on the first HDMI connector, its 240 Hz mode preferred.
    fn inventory(limits: LinkLimits) -> DispInventory {
        let (mut edid, firmware_mode) = ultrawide();
        edid.edid_fingerprint = 0x0123_4567_89AB_CDEF;
        edid.preferred_mode = edid.modes[3];
        (edid.hdmi_20_max_tmds_mhz, edid.hdmi_21_max_frl_rate, edid.hdmi_scdc_present) = (600, 6, true);
        let firmware = HeadMirrorSnapshot::read(0, 0, |_| Ok(0)).unwrap().with_mode(&firmware_mode, 0, SorProtocol::SingleTmdsA).unwrap();
        DispInventory {
            connector: "HDMI-A-1".into(), bus: "0000:02:00.0".into(), limits, firmware, firmware_mode, firmware_avi: None,
            modes: catalog(&edid, &firmware_mode, limits), active: None, edid: Some(Box::new(edid)),
        }
    }

    #[test]
    fn the_inventory_lists_every_mode_a_link_carries() {
        let mut inventory = inventory(FAST);
        assert_eq!(inventory.edid.as_ref().unwrap().modes().len(), 23);
        assert_eq!(inventory.firmware.timing().display_mode(), inventory.firmware_mode);
        let shown = inventory.snapshot();
        assert_eq!(
            (shown.connector.as_str(), shown.bus.as_str(), shown.monitor.as_str(), shown.fingerprint),
            ("HDMI-A-1", "0000:02:00.0", "MONITOR", 0x0123_4567_89AB_CDEF)
        );
        // Neither an interlaced mode nor one the monitor takes only subsampled; every size, every rate.
        let listed: Vec<_> = shown.modes.iter().map(|m| (m.width, m.height, (m.refresh_mhz + 500) / 1000)).collect();
        assert_eq!(listed, [
            (3440, 1440, 240), (3440, 1440, 144), (3440, 1440, 120), (3440, 1440, 85), (3440, 1440, 60), (3440, 1440, 50),
            (2560, 1440, 227), (2560, 1440, 120), (2560, 1440, 60),
            (1920, 1080, 120), (1920, 1080, 60), (1920, 1080, 50),
            (1280, 1024, 60), (1280, 720, 60), (1280, 720, 50), (1024, 768, 60), (800, 600, 60),
            (720, 576, 50), (720, 480, 60), (640, 480, 60),
        ]);
        assert_eq!((shown.active.width, shown.active.height, shown.active.refresh_mhz), (3440, 1440, 60_021));
        assert_eq!(Some(shown.active.frame_period_ns), inventory.firmware.timing().frame_interval_ns());
        assert!(shown.modes.contains(&shown.active));
        assert_eq!(shown.native.map(|m| (m.width, m.height, m.refresh_mhz, m.frame_period_ns)), Some((3440, 1440, 240_085, 4_165_196)));

        let frl = |rate| Link::Frl(FrlRate(rate));
        let found = |inventory: &DispInventory, w, h, mhz| {
            inventory.find(w, h, mhz).map(|mode| mode.map(|mode| (mode.timing.refresh_mhz(), mode.link)))
        };
        assert_eq!(found(&inventory, 3440, 1440, 240_000), Some(Some((240_085, frl(5)))));
        assert_eq!(found(&inventory, 3440, 1440, 144_000), Some(Some((144_050, frl(3)))));
        assert_eq!(found(&inventory, 1920, 1080, 60_000), Some(Some((60_000, Link::Tmds))));
        // The firmware's own mode is lit as the firmware left it.
        assert_eq!(found(&inventory, 3440, 1440, 60_000), Some(None));
        for absent in [(3440, 1440, 100_000), (3840, 2160, 60_000), (1920, 1080, 30_000), (1600, 900, 60_000)] {
            assert_eq!(found(&inventory, absent.0, absent.1, absent.2), None, "{absent:?}");
        }

        // The mode on the screen is the active one, whichever it is.
        inventory.active = inventory.find(1920, 1080, 120_000).unwrap();
        let shown = inventory.snapshot();
        assert_eq!((shown.active.width, shown.active.height, shown.active.refresh_mhz, shown.active.frame_period_ns), (1920, 1080, 120_000, 8_333_333));
        assert_eq!(shown.modes.len(), 20);

        // Links that stop at 340 MHz leave the modes they carry, and no preferred mode to offer.
        let slow = self::inventory(LinkLimits { tmds_hz: 340_000_000, frl: 0 }).snapshot();
        assert_eq!(slow.modes.len(), 14);
        assert_eq!(slow.modes[..3].iter().map(|m| (m.width, (m.refresh_mhz + 500) / 1000)).collect::<Vec<_>>(), [(3440, 60), (3440, 50), (2560, 60)]);
        assert_eq!(slow.native, None);

        // A monitor without a readable EDID has the firmware's mode.
        let bare = DispInventory { edid: None, modes: Vec::new(), ..self::inventory(FAST) }.snapshot();
        assert_eq!((bare.monitor.as_str(), bare.fingerprint, bare.native), ("", 0, None));
        assert_eq!(bare.modes, [bare.active]);
    }

    struct Bench {
        steps: Vec<String>,
        trains: fn(Link) -> bool,
        shows: fn(u32) -> bool,
        steps_left: usize,
        link: Option<Link>,
        attached: bool,
    }

    impl HdmiPort for Bench {
        fn detach(&mut self) -> Result<(), NvError> {
            self.steps.push("off".into());
            self.attached = false;
            Ok(())
        }
        fn bring_up(&mut self, mode: Option<&HdmiMode>) -> Result<bool, NvError> {
            assert!(!self.attached, "trained under a picture");
            let link = mode.map_or(Link::Tmds, |mode| mode.link);
            self.steps_left = self.steps_left.saturating_sub(1);
            self.link = (self.trains)(link).then_some(link);
            self.steps.push(format!("{link}{}", if self.link.is_some() { "" } else { " fails" }));
            Ok(self.link.is_some())
        }
        fn attach(&mut self, mode: Option<&HdmiMode>) -> Result<bool, NvError> {
            assert_eq!(self.link, Some(mode.map_or(Link::Tmds, |m| m.link)), "drove a link that is not up");
            self.attached = true;
            let hz = mode.map_or(60, |m| m.timing.refresh_mhz() / 1000);
            self.steps.push(format!("{hz} Hz"));
            Ok((self.shows)(hz))
        }
        fn out_of_time(&self) -> bool {
            self.steps_left == 0
        }
    }

    fn lit_of(modes: &[HdmiMode], trains: fn(Link) -> bool, shows: fn(u32) -> bool, budget: usize) -> (Result<Option<u32>, NvError>, String) {
        let mut bench = Bench { steps: Vec::new(), trains, shows, steps_left: budget, link: Some(Link::Tmds), attached: true };
        let lit = light_first(&mut bench, modes).map(|mode| mode.map(|m| m.timing.refresh_mhz() / 1000));
        (lit, bench.steps.join(", "))
    }

    fn lit(trains: fn(Link) -> bool, shows: fn(u32) -> bool, budget: usize) -> (Result<Option<u32>, NvError>, String) {
        let (edid, firmware) = ultrawide();
        lit_of(&faster_modes(&catalog(&edid, &firmware, FAST), &firmware), trains, shows, budget)
    }

    #[test]
    fn a_monitor_that_does_not_follow_steps_down_to_the_firmwares_mode() {
        assert_eq!(lit(|_| true, |_| true, 99), (Ok(Some(240)), "off, FRL 4x10, 240 Hz".into()));
        assert_eq!(lit(|link| link != Link::Frl(FrlRate(5)), |_| true, 99),
            (Ok(Some(144)), "off, FRL 4x10 fails, off, FRL 4x6, 144 Hz".into()));
        let (mode, steps) = lit(|link| link == Link::Tmds, |hz| hz == 60, 99);
        assert_eq!(mode, Ok(None));
        assert_eq!(steps, "off, FRL 4x10 fails, off, FRL 4x6 fails, off, TMDS, 84 Hz, off, TMDS, 84 Hz, off, TMDS, 60 Hz");
        assert_eq!(lit(|link| link == Link::Tmds, |_| true, 1), (Ok(None), "off, FRL 4x10 fails, off, TMDS, 60 Hz".into()));
        assert!(lit(|_| true, |_| false, 99).0.is_err());
    }

    #[test]
    fn a_switch_that_fails_goes_back_to_the_mode_before_then_to_the_firmwares() {
        let inventory = inventory(FAST);
        let pick = |hz: u32| inventory.find(3440, 1440, hz * 1000).unwrap();
        let (fast, mid, firmware) = (pick(240), pick(85), pick(60));
        assert_eq!(firmware, None);
        assert_eq!(switch_order(fast, mid), [fast.unwrap(), mid.unwrap()]);
        assert_eq!(switch_order(fast, firmware), [fast.unwrap()]);
        assert_eq!(switch_order(firmware, fast), []);
        let switch = |target: Option<HdmiMode>, before: Option<HdmiMode>, trains: fn(Link) -> bool, shows: fn(u32) -> bool| {
            lit_of(&switch_order(target, before), trains, shows, 99)
        };
        let tmds_only: fn(Link) -> bool = |link| link == Link::Tmds;
        let all_links: fn(Link) -> bool = |_| true;
        // The link does not train: the 85 Hz mode it left is back, and never under a picture.
        assert_eq!(switch(fast, mid, tmds_only, |_| true), (Ok(Some(84)), "off, FRL 4x10 fails, off, TMDS, 84 Hz".into()));
        // The monitor does not show 85 Hz, on either try: the firmware's mode is back.
        assert_eq!(switch(mid, firmware, all_links, |hz| hz == 60), (Ok(None), "off, TMDS, 84 Hz, off, TMDS, 84 Hz, off, TMDS, 60 Hz".into()));
        // Neither the wanted mode nor the one before comes up.
        assert_eq!(switch(fast, mid, tmds_only, |hz| hz == 60),
            (Ok(None), "off, FRL 4x10 fails, off, TMDS, 84 Hz, off, TMDS, 84 Hz, off, TMDS, 60 Hz".into()));
        // The firmware's mode needs no other before it.
        assert_eq!(switch(firmware, fast, all_links, |_| true), (Ok(None), "off, TMDS, 60 Hz".into()));
        assert_eq!(switch(fast, firmware, all_links, |_| true), (Ok(Some(240)), "off, FRL 4x10, 240 Hz".into()));
        // Only a monitor that does not take the firmware's mode back is an error.
        assert!(switch(mid, firmware, all_links, |_| false).0.is_err());
    }

    #[test]
    fn rm_blocks_have_the_documented_layout() {
        let (mut edid, firmware) = ultrawide();
        // The monitor's HDMI Forum flags reach RM as they were read, none of them guessed.
        assert_eq!(sink_caps(0x100, &edid), words(&[(4, 0x100)]));
        (edid.hdmi_20_max_tmds_mhz, edid.hdmi_21_max_frl_rate) = (600, 6);
        assert_eq!(sink_caps(0x100, &edid), words(&[(4, 0x100), (8, 1 | 6 << 3)]));
        edid.hdmi_scdc_present = true;
        assert_eq!(sink_caps(0x100, &edid), words(&[(4, 0x100), (8, 1 | 1 << 2 | 6 << 3)]));
        edid.hdmi_lte_340mcsc_scramble = true;
        assert_eq!(sink_caps(0x100, &edid), words(&[(4, 0x100), (8, 1 | 1 << 1 | 1 << 2 | 6 << 3)]));
        (edid.hdmi_20_max_tmds_mhz, edid.hdmi_21_max_frl_rate) = (0, 7);
        assert_eq!(sink_caps(0x100, &edid), words(&[(4, 0x100), (8, 1 << 1 | 1 << 2 | 6 << 3)]));
        assert_eq!(frl_config(0x100, Link::Frl(FrlRate(5)), false), words(&[(4, 0x100), (8, 5)]));
        assert_eq!(frl_config(0x100, Link::Frl(FrlRate(5)), true), words(&[(4, 0x100), (8, 5), (0x0C, 1)]));
        assert_eq!(frl_config(0x100, Link::Tmds, false), words(&[(4, 0x100)]));
        assert_eq!(switched_on(0x100), words(&[(4, 0x100), (8, 1)]));
        assert_eq!(display_change(0x100, true), words(&[(4, 0x100), (0x0C, 1)]));
        assert_eq!(display_change(0x100, false), words(&[(4, 0x100)]));
        assert_eq!(assigned_sor(&words::<80>(&[(0x28, 0x200), (0x38, 0x100), (0x3C, 1)]), 0x100), Some(2));
        assert_eq!(assigned_sor(&[0; 80], 0x100), None);
        assert_eq!(assigned_sor(&[0xFF; 79], 0x100), None);

        let fast = faster_modes(&catalog(&edid, &firmware, FAST), &firmware)[0];
        let request = capacity_request(&fast.timing, FrlRate(5));
        assert_eq!([0x00, 0x04, 0x08, 0x0C, 0x10, 0x14, 0x18, 0x1C, 0x20, 0x24, 0x28].map(|at| le32(&request, at)),
            [1, 4, 10, 139_931, 3600, 3440, 8, 0, 0, 2, 48]);

        let mut head = HeadMirrorSnapshot::read(1, 0, |_| Ok(0)).unwrap().with_mode(&fast.timing, 0, SorProtocol::HdmiFrl).unwrap();
        head.set_word(nvca7d::HEAD_SET_HEAD_USAGE_BOUNDS, 1 << 4 | 4);
        let p = possible_request(&head, 2, 4, 1 << 16 | 3440);
        assert_eq!((p.len(), p[4], p[5], le32(&p, 0x08), le32(&p, 0x0C)), (0x800, 1, 1, 1, 1_399_310));
        assert_eq!([0x10, 0x14, 0x18, 0x1C, 0x20, 0x24].map(|at| le32(&p, at)), [3600, 1619, 3591, 1536, 151, 96]);
        assert_eq!([0x30, 0x34, 0x38, 0x3C, 0x40, 0x44, 0x4C].map(|at| le32(&p, at)), [0, 0x10, 0, 0x10, 0x400, 0x400, 82 << 16 | 97]);
        assert_eq!((p[0x48], p[0x50], p[0x51]), (2, 2, 8));
        assert_eq!([0x2E8, 0x2EC, 0x2F0, 0x2F4, 0x2F8, 0x2FC, 0x300].map(|at| le32(&p, at)), [2, 1, 4, 0, 3440, 0x400, 0x400]);
        assert_eq!(&p[0x304..0x30A], [2, 0, 0, 2, 0, 0]);
        assert!(p[0x30A..].iter().all(|&b| b == 0));
    }

    #[test]
    fn the_edid_comes_out_of_rms_reply() {
        // One block: a 1080p60 monitor that names itself.
        let mut block = [0u8; 128];
        block[..8].copy_from_slice(&[0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0]);
        block[8..10].copy_from_slice(&(1u16 << 10 | 2 << 5 | 3).to_be_bytes());
        (block[18], block[19], block[20], block[24]) = (1, 4, 0x80 | 3 << 4 | 5, 3);
        block[38..54].fill(1);
        block[54..72].copy_from_slice(&[0x02, 0x3A, 0x80, 0x18, 0x71, 0x38, 0x2D, 0x40, 0x58, 0x2C, 0x45, 0, 0x0F, 0x28, 0x21, 0, 0, 0x1E]);
        block[72..90].copy_from_slice(b"\0\0\0\xFC\0PANEL\n       ");
        for unused in [90, 108] {
            block[unused + 3] = 0x10;
        }
        block[127] = 0u8.wrapping_sub(block[..127].iter().fold(0u8, |sum, &byte| sum.wrapping_add(byte)));

        let mut reply = vec![0u8; 16 + EDID_BYTES];
        reply[4..12].copy_from_slice(&words::<8>(&[(0, 0x100), (4, 128)]));
        reply[16..144].copy_from_slice(&block);
        let edid = edid_from_reply(&reply).unwrap();
        let preferred = edid.preferred_mode;
        assert_eq!((edid.display_name(), preferred.hactive, preferred.vactive, preferred.refresh_mhz()), ("PANEL", 1920, 1080, 60_000));
        assert_ne!(edid.edid_fingerprint, 0);
        assert!(!edid.modes().is_empty());
        // A reply of another size, an empty one or a block that does not sum up is no EDID.
        assert!(edid_from_reply(&reply[..reply.len() - 1]).is_none());
        reply[8..12].fill(0);
        assert!(edid_from_reply(&reply).is_none());
        reply[8] = 128;
        reply[16 + 127] ^= 1;
        assert!(edid_from_reply(&reply).is_none());
    }

    #[test]
    fn another_modes_infoframe_keeps_the_firmwares_colour_format() {
        let sum = |frame: AviFrame| {
            frame[1].to_le_bytes()[..3].iter().chain(&frame[2].to_le_bytes()).chain(&frame[3].to_le_bytes()[..3])
                .chain(&frame[4].to_le_bytes()).chain(&frame[5].to_le_bytes()[..3]).fold(0u8, |sum, &byte| sum.wrapping_add(byte))
        };
        // Version 2, 13 bytes, RGB, no CTA code: what a PC timing is sent with.
        let firmware: AviFrame = [1, 0x000D_0282, 0x0008_0067, 0, 0, 0, 0];
        assert_eq!(sum(firmware), 0);
        let (edid, _) = ultrawide();
        // A timing that is no CTA format and neither 4:3 nor 16:9 keeps the frame.
        assert_eq!(avi_for(firmware, &edid.modes[3]), firmware);
        let hd = DisplayMode { vic: 16, ..timing(148_500, FULL_HD, [1080, 4, 5, 36]) };
        assert_eq!(avi_for(firmware, &hd), [1, 0x000D_0282, 0x0028_0037, 0x10, 0, 0, 0]);
        assert_eq!(avi_for(firmware, &timing(65_000, [1024, 24, 136, 160], [768, 3, 6, 29])), [1, 0x000D_0282, 0x0018_0057, 0, 0, 0, 0]);
        // Where the hardware sums, the checksum byte stays; what is not the frame's stays too.
        let summed: AviFrame = [1 | 1 << 9, 0xAB0D_0282, 0x0008_00EE, 0xCD00_0F00, 5, 0xEF00_0000, 7];
        assert_eq!(avi_for(summed, &hd), [1 | 1 << 9, 0xAB0D_0282, 0x0028_00EE, 0xCD00_0010, 5, 0xEF00_0000, 7]);
        // A code past 127 needs version 3 of the frame.
        let late = avi_for(firmware, &DisplayMode { vic: 193, ..hd });
        assert_eq!((late[1], late[3], sum(late)), (0x000D_0382, 193, 0));
    }

    #[test]
    fn only_a_refusal_lets_the_modeset_go_on() {
        assert_eq!(answered(Err(NvError::GspRpc { function: 76, status: 0x56 })), Ok(None));
        assert!(answered(Err(NvError::GspTimeout("an RPC reply"))).is_err());
        assert_eq!(answered(Ok(vec![1])), Ok(Some(vec![1])));
    }
}
