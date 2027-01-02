//! The USB audio streams of this instrument for programs the resident image compiles, and the
//! monitor that plays one of them from `GEN OUT` and on a sound card.
//!
//! One C function, `mkp_usb_audio_call`, carries the operations of
//! `makepad_os_dwc3_gadget::audio_monitor`. The rear port's streams live in the kernel, which has
//! no wait for them: `usb-audio-hub` copies them into rings here while somebody asks, and every
//! reader and output has a cursor of its own on those.
//!
//! **The generator** belongs either to the app's waveform (`afg_afe`) or to the monitor. The
//! app's entry points pass through [`configure`] and its siblings, so that switching its output
//! on or off ends the monitor, and what the monitor did to the wave table is undone. Relay and
//! output lines share GPIO banks with the front ends' SPI bus: they only move under the
//! acquisition bridge's lock. The thread that refills the table never takes a lock.

use super::afg_afe::{self, AfgSettings, Generator, LevelCal, SocGpio, Wave};
use super::{barred, leased, use_bridge, ACQ_PAL, BRIDGE_STATE};
use crate::hal_mali::{PalClock, PalMmio};
use dho900_fpga::bus::{Fpga, FpgaBus, GpioBus, MmioFpga, Pin};
use dho900_fpga::periph_blocks::{
    afg, afg_probe_half, afg_probe_judge, afg_relay_code, Afg, AfgProbe, AfgStream, AfgStreamLevel, AfgStreamMode, AFG_HALF,
};
use makepad_os_core::abi::{
    KernelPalTable, UsbAudioDeviceInfo, UsbAudioStreamCfg, UsbXferReq, CORE_PREF_PREFER_BIG, SCHED_CLASS_UI,
    USB_AUDIO_DIR_CAPTURE, USB_AUDIO_DIR_PLAYBACK, USB_DEV_GADGET, USB_XFER_GADGET,
};
use makepad_os_core::drv::Clock;
use makepad_os_core::rt::{CoreClass, RtThreadConfig, SmtPolicy};
use makepad_os_dwc3_gadget::audio_monitor::*;
use makepad_os_dwc3_gadget::audio_tap::*;
use makepad_os_dwc3_gadget::port::{AudioLink, GadgetLink};
use rk3399_pcie_xdma::xdma::Bar1Bus;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const EPERM: i32 = -1;
const ENOENT: i32 = -2;
const EINTR: i32 = -4;
const EIO: i32 = -5;
const EAGAIN: i32 = -11;
const EFAULT: i32 = -14;
const ENODEV: i32 = -19;
const EINVAL: i32 = -22;
const ENOSYS: i32 = -38;
const ENODATA: i32 = -61;
const ETIMEDOUT: i32 = -110;

/// Ids of the streams that begin here; the kernel counts its own from 1.
const LOCAL_ID: u32 = 1 << 31;
const LIST_NS: u64 = 50_000_000;
/// The hub stops when nobody has asked for this long.
const HUB_IDLE_NS: u64 = 5_000_000_000;
/// An output that found no signal for this long is muted and switched off.
const SILENCE_NS: u64 = 200_000_000;
const PROBE_RATE: u32 = 48_000;
const PROBE_NS: u64 = 3_000_000_000;
const CARD_FRAMES: usize = 256;

/// The FPGA's mapped BAR1; 0 before the attach.
static BAR1: AtomicU64 = AtomicU64::new(0);
type LiveFpga = Fpga<MmioFpga<Bar1Bus<PalMmio>>>;

pub(super) fn publish_fpga(bar1_va: u64) {
    BAR1.store(bar1_va, std::sync::atomic::Ordering::Release);
}

fn pal() -> Option<&'static KernelPalTable> {
    // SAFETY: init publishes a static kernel PAL with Release ordering.
    unsafe { ACQ_PAL.load(std::sync::atomic::Ordering::Acquire).as_ref() }
}
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn spawn<T: Send + 'static>(name: &str, run: impl FnOnce() -> T + Send + 'static) -> Result<JoinHandle<T>, i32> {
    thread::Builder::new().name(name.into()).spawn(run).map_err(|e| e.raw_os_error().map_or(EIO, |errno| -errno))
}
fn favour(pal: &KernelPalTable) {
    if pal.version >= 10 {
        (pal.thread_set_sched)(SCHED_CLASS_UI, CORE_PREF_PREFER_BIG);
    }
}

// --- streams --------------------------------------------------------------------------------------

struct Listed {
    stream: Arc<AudioMonitorStream>,
    /// What the kernel says about a stream of the rear port.
    kernel: Option<StreamInfo>,
}
impl Listed {
    fn info(&self) -> StreamInfo {
        let here = self.stream.info();
        let Some(k) = self.kernel else { return here };
        StreamInfo { tail: here.tail, t_ns: here.t_ns, closed: here.closed, dropped: k.dropped.wrapping_add(here.dropped), ..k }
    }
}
/// Held only to look something up or change an entry.
static LISTED: Mutex<Vec<Listed>> = Mutex::new(Vec::new());
static LOCAL_IDS: AtomicU32 = AtomicU32::new(0);
/// When somebody last asked, and whether the hub's thread runs.
static ASKED_NS: AtomicU64 = AtomicU64::new(0);
static HUB_RUNS: Mutex<bool> = Mutex::new(false);

fn stream(id: u32) -> Option<Arc<AudioMonitorStream>> {
    lock(&LISTED).iter().find(|l| l.stream.id == id).map(|l| l.stream.clone())
}

struct Kernel(&'static KernelPalTable);
impl GadgetLink for Kernel {
    fn call(&mut self, op: u32, arg: u32, data: &mut [u8]) -> i64 {
        let mut setup = [0; 8];
        setup[..4].copy_from_slice(&op.to_le_bytes());
        setup[4..].copy_from_slice(&arg.to_le_bytes());
        let mut req = UsbXferReq { kind: USB_XFER_GADGET, setup, data: data.as_mut_ptr() as u64, len: data.len() as u32, ..Default::default() };
        match (self.0.usb_device_xfer)(USB_DEV_GADGET, &mut req) {
            0 => req.actual.into(),
            error => error.into(),
        }
    }
}

/// Keeps the hub's thread running for the next while.
fn ask(pal: &'static KernelPalTable) {
    ASKED_NS.store((pal.monotonic_ns)(), Relaxed);
    let mut runs = lock(&HUB_RUNS);
    if !*runs {
        *runs = spawn("usb-audio-hub", move || copy_streams(pal)).is_ok();
    }
}

/// A stream of the kernel's with its ring here, and the next frame to fetch.
struct Mirror {
    tap: TapWriter,
    next: u64,
}

fn copy_streams(pal: &'static KernelPalTable) {
    favour(pal);
    let mut link = Kernel(pal);
    let mut mirrors: Vec<Mirror> = Vec::new();
    let mut block = [0; 1016];
    let mut listed_ns = 0;
    loop {
        let now = (pal.monotonic_ns)();
        if now.saturating_sub(listed_ns) >= LIST_NS {
            listed_ns = now;
            follow_list(&mut link, &mut mirrors);
            let mut runs = lock(&HUB_RUNS);
            if now.saturating_sub(ASKED_NS.load(Relaxed)) > HUB_IDLE_NS && lock(&MONITOR).is_none() {
                *runs = false;
                drop(mirrors);
                lock(&LISTED).retain(|l| l.kernel.is_none());
                return;
            }
        }
        for m in &mut mirrors {
            let s = m.tap.stream();
            let (id, channels, rate) = (s.id, usize::from(s.channels), u64::from(s.sample_rate().max(1)));
            // No more than one ring a turn, so that one stream cannot starve another.
            for _ in 0..RING_FRAMES * channels / block.len() + 1 {
                let whole = block.len() / channels * channels;
                let Some(head) = link.read_audio(id, &mut m.next, &mut block[..whole]) else { break };
                if head.skipped != 0 {
                    m.tap.dropped(head.skipped.min(u32::MAX.into()) as u32);
                }
                if head.frames == 0 {
                    break;
                }
                let end_ns = head.t_ns + u64::from(head.frames) * 1_000_000_000 / rate;
                m.tap.samples(&block[..head.frames as usize * channels], end_ns);
            }
        }
        thread::sleep(Duration::from_millis(if mirrors.is_empty() { 50 } else { 2 }));
    }
}

fn follow_list(link: &mut Kernel, mirrors: &mut Vec<Mirror>) {
    let mut infos = [StreamInfo::default(); STREAMS];
    let n = link.audio_streams(&mut infos);
    let infos = &infos[..n];
    let live = |id: u32| infos.iter().any(|i| i.id == id && !i.closed);
    mirrors.retain(|m| live(m.tap.stream().id));
    for info in infos.iter().filter(|i| !i.closed) {
        if let Some(m) = mirrors.iter().find(|m| m.tap.stream().id == info.id) {
            m.tap.describe(&info.format);
            if let Some(l) = lock(&LISTED).iter_mut().find(|l| l.stream.id == info.id) {
                l.kernel = Some(*info);
            }
        } else if let Some(tap) = TapWriter::new(info.id, info.device_id, info.source, &info.format, info.interval_ns) {
            lock(&LISTED).push(Listed { stream: tap.stream().clone(), kernel: Some(*info) });
            mirrors.push(Mirror { tap, next: info.tail });
        }
    }
    lock(&LISTED).retain(|l| l.kernel.is_none() || live(l.stream.id));
}

/// A stream that begins here, listed until [`LocalTap`] is dropped.
struct LocalTap(TapWriter);
impl LocalTap {
    fn new(device: &UsbAudioDeviceInfo, source: StreamSource, channels: u8, bits: u8, rate: u32) -> Option<Self> {
        let id = LOCAL_ID | LOCAL_IDS.fetch_add(1, Relaxed);
        let format = StreamFormat {
            uac: device.uac_version, endpoint: 0, channels, bit_depth: bits, subslot: 4, sample_rate: rate,
            rate_known: true, muted: false, volume_q8: None,
        };
        let interval_ns = CARD_FRAMES as u64 * 1_000_000_000 / u64::from(rate);
        let tap = TapWriter::new(id, device.dev_id, source, &format, interval_ns as u32)?;
        lock(&LISTED).push(Listed { stream: tap.stream().clone(), kernel: None });
        Some(Self(tap))
    }
}
impl Drop for LocalTap {
    fn drop(&mut self) {
        let id = self.0.stream().id;
        lock(&LISTED).retain(|l| l.stream.id != id);
    }
}

// --- sound cards ----------------------------------------------------------------------------------

fn sound_cards(pal: &KernelPalTable) -> Vec<UsbAudioDeviceInfo> {
    let mut cards = vec![UsbAudioDeviceInfo::default(); 32];
    let n = (pal.usb_audio_list)(cards.as_mut_ptr(), cards.len());
    cards.truncate(n);
    cards
}
/// The rate asked for, or without a wish 48 kHz or else the highest the card has.
fn rate_for(card: &UsbAudioDeviceInfo, wanted: u32) -> Result<u32, i32> {
    let has = |rate: u32| AudioDevice::RATES.iter().position(|&r| r == rate).is_some_and(|bit| card.rates & (1 << bit) != 0);
    match wanted {
        0 if has(48_000) => Ok(48_000),
        0 => AudioDevice::RATES.into_iter().rev().find(|&r| has(r)).ok_or(EINVAL),
        rate if has(rate) => Ok(rate),
        _ => Err(EINVAL),
    }
}
/// An open direction of a sound card.
struct CardStream {
    pal: &'static KernelPalTable,
    handle: u32,
}
impl CardStream {
    fn open(pal: &'static KernelPalTable, dev_id: u32, dir: u32, rate: u32, channels: u8) -> Result<Self, i32> {
        let cfg = UsbAudioStreamCfg { dir, sample_rate: rate, channels: channels.into(), ..Default::default() };
        match (pal.usb_audio_open)(dev_id, &cfg) {
            0 => Err(EIO),
            handle if handle < 0 => Err(handle),
            handle => Ok(Self { pal, handle: handle as u32 }),
        }
    }
    /// Moves whole frames; 0 when none moved in time.
    fn io(&self, samples: &mut [f32], channels: usize) -> Result<usize, i32> {
        let frames = samples.len() / channels;
        match (self.pal.usb_audio_io)(self.handle, samples.as_mut_ptr(), frames, 100_000_000) {
            n if n == i64::from(ETIMEDOUT) || n == i64::from(EAGAIN) || n == i64::from(EINTR) => Ok(0),
            n if n < 0 => Err(n as i32),
            n if n == 0 || n as usize > frames => Err(EIO),
            n => Ok(n as usize),
        }
    }
}
impl Drop for CardStream {
    fn drop(&mut self) {
        (self.pal.usb_audio_close)(self.handle);
    }
}
fn to_i32(v: f32) -> i32 {
    // The cast saturates at full scale.
    (v * 2_147_483_648.0) as i32
}
fn to_f32(v: i32) -> f32 {
    v as f32 / 2_147_483_648.0
}

struct Capture {
    dev_id: u32,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}
static CAPTURES: Mutex<Vec<Capture>> = Mutex::new(Vec::new());

/// The new stream's id.
fn start_capture(pal: &'static KernelPalTable, dev_id: u32, rate: u32) -> Result<u32, i32> {
    let card = sound_cards(pal).into_iter().find(|c| c.dev_id == dev_id).ok_or(ENODEV)?;
    if card.capture_channels == 0 {
        return Err(EINVAL);
    }
    let rate = rate_for(&card, rate)?;
    let mut captures = lock(&CAPTURES);
    if let Some(at) = captures.iter().position(|c| c.dev_id == dev_id) {
        end_capture(captures.swap_remove(at));
    }
    let input = CardStream::open(pal, dev_id, USB_AUDIO_DIR_CAPTURE, rate, card.capture_channels)?;
    let tap = LocalTap::new(&card, StreamSource::FrontCapture, card.capture_channels, card.capture_bits, rate).ok_or(EIO)?;
    let id = tap.0.stream().id;
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = spawn("usb-audio-capture", move || {
        favour(pal);
        let channels = usize::from(card.capture_channels);
        let mut samples = vec![0.0; CARD_FRAMES * channels];
        let mut whole = vec![0; CARD_FRAMES * channels];
        while !stopped.load(Relaxed) {
            match input.io(&mut samples, channels) {
                Ok(0) => tap.0.underrun(1),
                Ok(n) => {
                    let n = n * channels;
                    for (to, &v) in whole[..n].iter_mut().zip(&samples) {
                        *to = to_i32(v)
                    }
                    tap.0.samples(&whole[..n], (pal.monotonic_ns)());
                }
                Err(_) => break,
            }
        }
    })?;
    captures.push(Capture { dev_id, stop, thread });
    Ok(id)
}
fn end_capture(c: Capture) {
    c.stop.store(true, Relaxed);
    let _ = c.thread.join();
}

// --- the generator between its two users ----------------------------------------------------------

/// The wave table as the app's own generator last wrote it.
#[derive(Default)]
struct TableCopy {
    samples: Vec<i16>,
    at: usize,
}
impl FpgaBus for TableCopy {
    fn rd(&mut self, _: u32) -> u32 {
        0
    }
    fn wr(&mut self, reg: u32, v: u32) {
        match reg {
            afg::WAVE_START => self.at = v as usize,
            afg::WAVE_DATA => {
                self.samples.resize(afg::WAVE_LEN, 0);
                if let Some(s) = self.samples.get_mut(self.at) {
                    *s = v as i16;
                }
                self.at += 1;
            }
            _ => {}
        }
    }
}
struct NoLines;
impl GpioBus for NoLines {
    fn set(&mut self, _: Pin, _: bool) {}
    fn get(&mut self, _: Pin) -> bool {
        false
    }
}
struct NoTime;
impl Clock for NoTime {
    fn now_ns(&self) -> u64 {
        0
    }
    fn wait(&self, _: u64) {}
}

/// The app's generator again, without hardware. It gets every command the real one took, so it
/// knows the table the real one believes to be in the FPGA.
struct Double {
    generator: Generator,
    fpga: Fpga<TableCopy>,
}
struct Ownership {
    double: Option<Double>,
    /// The monitor wrote the wave table since the app's generator did.
    dirty: bool,
    cal: [Option<LevelCal>; 32],
    session: Option<Session>,
}
/// Taken before the acquisition bridge, never while holding it.
static OWNERSHIP: Mutex<Ownership> = Mutex::new(Ownership { double: None, dirty: false, cal: [None; 32], session: None });
/// The monitor for `HUB_STATUS`, which must not wait for a change of ownership.
static MONITOR: Mutex<Option<Arc<Shared>>> = Mutex::new(None);

/// `run` on the real generator, then `again` on its double if the real one took the command or
/// refused it for its content.
fn command(own: &mut Ownership, run: impl FnOnce() -> i32, again: impl FnOnce(&mut Double) -> i32) -> i32 {
    let answer = run();
    if matches!(answer, 0 | EINVAL | ENODATA) {
        let double = own.double.get_or_insert_with(|| Double { generator: Generator::new(), fpga: Fpga::new(TableCopy::default()) });
        again(double);
    }
    answer
}

pub(super) extern "C" fn configure(wave: u32, hz: f64, vpp: f64, offset_v: f64, phase_deg: f64, percent: f64) -> i32 {
    let own = &mut *lock(&OWNERSHIP);
    command(own, || afg_afe::__mkp_dho900_afg_configure(wave, hz, vpp, offset_v, phase_deg, percent), |d| {
        let Some(wave) = Wave::from_abi(wave, percent) else { return EINVAL };
        d.generator.configure(&mut d.fpga, &mut NoLines, &NoTime, AfgSettings { wave, hz, vpp, offset_v, phase_deg })
    })
}
pub(super) extern "C" fn load_wave(samples: *const i16, len: usize) -> i32 {
    let own = &mut *lock(&OWNERSHIP);
    command(own, || afg_afe::__mkp_dho900_afg_load_wave(samples, len), |d| {
        if samples.is_null() || !samples.is_aligned() || !(2..=afg::WAVE_LEN).contains(&len) {
            return EINVAL;
        }
        // SAFETY: the caller passes `len` readable samples; null, alignment and size are checked.
        let samples = unsafe { std::slice::from_raw_parts(samples, len) };
        d.generator.load_wave(&mut d.fpga, &mut NoLines, &NoTime, samples)
    })
}
pub(super) extern "C" fn set_level_cal(range: u32, amp_per_v: f64, offset_zero: f64, offset_per_v: f64) -> i32 {
    let own = &mut *lock(&OWNERSHIP);
    let cal = LevelCal { amp_per_v, offset_zero, offset_per_v };
    let answer = command(own, || afg_afe::__mkp_dho900_afg_set_level_cal(range, amp_per_v, offset_zero, offset_per_v), |d| {
        d.generator.set_level_cal(&mut d.fpga, &mut NoLines, &NoTime, range, cal)
    });
    if let Some(slot) = own.cal.get_mut(range as usize).filter(|_| answer == 0) {
        *slot = Some(cal);
    }
    answer
}
pub(super) extern "C" fn output(on: u8) -> i32 {
    if barred() {
        return EPERM;
    }
    let own = &mut *lock(&OWNERSHIP);
    give_back(own);
    command(own, || afg_afe::__mkp_dho900_afg_output(on), |d| d.generator.output(&mut d.fpga, &mut NoLines, &NoTime, on != 0))
}
pub(super) extern "C" fn safe_off() -> i32 {
    if leased() {
        return EPERM;
    }
    let own = &mut *lock(&OWNERSHIP);
    give_back(own);
    generator_off(own)
}
fn generator_off(own: &mut Ownership) -> i32 {
    command(own, || afg_afe::__mkp_dho900_afg_safe_off(), |d| {
        d.generator.off(&mut d.fpga, &mut NoLines, &NoTime);
        0
    })
}

/// Ends a monitor on the generator and puts the app's wave table back.
fn give_back(own: &mut Ownership) {
    if own.session.as_ref().is_some_and(|s| s.shared.takes_generator()) {
        end_session(own);
    }
    let bar1 = BAR1.load(std::sync::atomic::Ordering::Acquire);
    if !own.dirty || bar1 == 0 {
        return;
    }
    own.dirty = false;
    let Some(table) = own.double.as_ref().map(|d| &d.fpga.bus.samples).filter(|t| !t.is_empty()) else { return };
    let _bridge = use_bridge();
    Afg::new().upload_wave(&mut fpga(bar1), table);
}
fn fpga(bar1: u64) -> LiveFpga {
    Fpga::new(MmioFpga(Bar1Bus::new(PalMmio::from_va(bar1))))
}

// --- the monitor ----------------------------------------------------------------------------------

/// One output's state, written by its thread.
#[derive(Default)]
struct Live {
    playing: AtomicBool,
    error: AtomicI32,
    rate: AtomicU32,
    ppm: AtomicI32,
    backlog: AtomicU32,
    underruns: AtomicU32,
}
impl Live {
    fn status(&self) -> OutputStatus {
        OutputStatus {
            playing: self.playing.load(Relaxed),
            error: self.error.load(Relaxed),
            rate: self.rate.load(Relaxed),
            ppm: self.ppm.load(Relaxed),
            backlog: self.backlog.load(Relaxed),
            underruns: self.underruns.load(Relaxed),
        }
    }
    fn ended(&self) {
        self.playing.store(false, Relaxed);
        self.ppm.store(0, Relaxed);
        self.backlog.store(0, Relaxed);
    }
}
struct Shared {
    pal: &'static KernelPalTable,
    request: MonitorRequest,
    /// The test tone instead of a stream.
    probe: bool,
    stop: AtomicBool,
    /// The stream that plays now.
    stream: AtomicU32,
    generator: Live,
    card: Live,
    pinned: AtomicBool,
    late: AtomicU32,
    anchors: AtomicU32,
}
impl Shared {
    fn takes_generator(&self) -> bool {
        self.probe || self.request.vpp_mv != 0
    }
    fn stopped(&self) -> bool {
        self.stop.load(Relaxed)
    }
    /// Sleeps a little; false once the monitor has to end.
    fn pause(&self) -> bool {
        thread::sleep(Duration::from_millis(5));
        !self.stopped()
    }
}
struct Session {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}
/// The last verdict of the test tone, as `MonitorStatus::probe` numbers it.
static PROBE: AtomicU8 = AtomicU8::new(0);

fn end_session(own: &mut Ownership) {
    *lock(&MONITOR) = None;
    if let Some(session) = own.session.take() {
        session.shared.stop.store(true, Relaxed);
        for t in session.threads {
            let _ = t.join();
        }
    }
}

/// The generator's range and codes for a full scale of `vpp_mv`.
fn level_for(own: &Ownership, vpp_mv: u32, mode: AfgStreamMode) -> Result<AfgStreamLevel, i32> {
    if vpp_mv > 10_000 {
        return Err(EINVAL);
    }
    let peak_mv = vpp_mv.div_ceil(2);
    let relay = match mode {
        AfgStreamMode::PingPong => afg_relay_code(peak_mv, 0, false),
        AfgStreamMode::Direct => afg_relay_code(0, peak_mv as i32, true),
    };
    let cal = own.cal[usize::from(relay)].ok_or(ENODATA)?;
    let volts = f64::from(vpp_mv) / 2000.0;
    let (amp, offset) = ((volts * cal.amp_per_v).round(), (volts * cal.offset_per_v).round());
    let reach = match mode {
        AfgStreamMode::PingPong => amp <= 65535.0,
        AfgStreamMode::Direct => cal.offset_zero - offset.abs() >= 0.0 && cal.offset_zero + offset.abs() <= 65535.0,
    };
    // Each mode keeps the DAC it does not use at 0 V.
    reach.then_some(AfgStreamLevel { relay, amp: amp as u16, offset_zero: cal.offset_zero.round() as u16, offset_peak: offset as i32 }).ok_or(EINVAL)
}

fn start_session(pal: &'static KernelPalTable, request: MonitorRequest, probe: bool) -> Result<(), i32> {
    let own = &mut *lock(&OWNERSHIP);
    let mut request = request;
    // An FPGA that does not take table updates leaves only the offset DAC.
    request.direct |= !probe && matches!(PROBE.load(Relaxed), 2 | 3);
    let mode = if request.direct { AfgStreamMode::Direct } else { AfgStreamMode::PingPong };
    let generator = if probe || request.vpp_mv != 0 {
        let status = BRIDGE_STATE.get().status();
        if status != 0 {
            return Err(status);
        }
        Some(level_for(own, request.vpp_mv, mode)?)
    } else {
        None
    };
    let source = if probe { None } else { Some(stream(request.stream).ok_or(ENOENT)?) };
    let card = if request.card != 0 {
        let card = sound_cards(pal).into_iter().find(|c| c.dev_id == request.card).ok_or(ENODEV)?;
        if card.playback_channels == 0 {
            return Err(EINVAL);
        }
        Some(card)
    } else {
        None
    };
    if generator.is_none() && card.is_none() {
        return Err(EINVAL);
    }
    end_session(own);
    if generator.is_some() {
        // This also sets up the generator's lines at their first use.
        let answer = generator_off(own);
        if answer != 0 {
            return Err(answer);
        }
        own.dirty = true;
    }
    let shared = Arc::new(Shared {
        pal, request, probe, stop: AtomicBool::new(false), stream: AtomicU32::new(request.stream), generator: Live::default(),
        card: Live::default(), pinned: AtomicBool::new(false), late: AtomicU32::new(0), anchors: AtomicU32::new(0),
    });
    let mut threads = Vec::new();
    let mut begin = || -> Result<(), i32> {
        if let Some(level) = generator {
            let (shared, source) = (shared.clone(), source.clone());
            threads.push(spawn("usb-audio-afg", move || play_on_generator(&shared, source, mode, level))?);
        }
        if let Some((card, source)) = card.zip(source.clone()) {
            let shared = shared.clone();
            threads.push(spawn("usb-audio-dac", move || play_on_card(&shared, source, &card))?);
        }
        Ok(())
    };
    let begun = begin();
    own.session = Some(Session { shared: shared.clone(), threads });
    if begun.is_ok() {
        *lock(&MONITOR) = Some(shared);
    } else {
        end_session(own);
    }
    begun
}

/// The stream itself, or the one that its endpoint started after it ended.
fn follow(shared: &Shared, current: &mut Arc<AudioMonitorStream>) -> bool {
    if current.closed() {
        let same = |s: &AudioMonitorStream| !s.closed() && (s.source, s.device_id, s.endpoint) == (current.source, current.device_id, current.endpoint);
        let Some(next) = lock(&LISTED).iter().find(|l| same(&l.stream)).map(|l| l.stream.clone()) else { return false };
        *current = next;
        shared.stream.store(current.id, Relaxed);
    }
    true
}

enum Signal {
    Stream(MonitorFeed),
    /// The test tone: the next half, and when it ends.
    Probe(u64, u64),
}
/// What the thread that refills the generator owns.
struct Chase {
    shared: Arc<Shared>,
    fpga: LiveFpga,
    afg: AfgStream,
    signal: Signal,
}
impl Chase {
    /// Until the monitor stops, the signal ends or its rate changes. Takes no lock, allocates
    /// nothing and calls the kernel only for the time, so it can own a core.
    fn run(&mut self, own_core: bool) {
        let (shared, clock) = (&*self.shared, PalClock::new(self.shared.pal));
        let (live, rate) = (&shared.generator, shared.generator.rate.load(Relaxed));
        // The table still plays for this long after its last sample was written.
        let silence_ns = SILENCE_NS.max(afg::WAVE_LEN as u64 * 1_000_000_000 / u64::from(rate));
        let mut heard_ns = clock.now_ns();
        while !shared.stopped() {
            let mut heard = true;
            let signal = &mut self.signal;
            let filled = self.afg.service(&mut self.fpga, &clock, &mut |out| match signal {
                Signal::Stream(feed) => heard = feed.fill(out),
                Signal::Probe(half, _) => {
                    afg_probe_half(*half, out);
                    *half += 1;
                }
            });
            let now = clock.now_ns();
            if filled {
                shared.late.store(self.afg.late, Relaxed);
                shared.anchors.store(self.afg.anchors, Relaxed);
                if heard {
                    heard_ns = now;
                }
                if let Signal::Stream(feed) = &self.signal {
                    let ppm = feed.ppm();
                    self.afg.trim(&mut self.fpga, now, ppm);
                    live.ppm.store(ppm, Relaxed);
                    live.backlog.store(feed.backlog(), Relaxed);
                    live.underruns.store(feed.underruns(), Relaxed);
                }
            }
            let over = match &self.signal {
                Signal::Stream(feed) => filled && !heard && now.saturating_sub(heard_ns) > silence_ns || feed.stream().sample_rate() != rate,
                Signal::Probe(_, end) => now >= *end,
            };
            if over {
                return;
            }
            let left = self.afg.next_ns().saturating_sub(now);
            if own_core {
                std::hint::spin_loop();
            } else if left > 200_000 {
                thread::sleep(Duration::from_nanos((left - 100_000).min(5_000_000)));
            } else {
                thread::yield_now();
            }
        }
    }
}
extern "C" fn chase_on_own_core(chase: *mut u8) {
    // SAFETY: `play_on_generator` lends its `Chase` to this thread alone until it has joined it.
    unsafe { &mut *chase.cast::<Chase>() }.run(true)
}

fn play_on_generator(shared: &Arc<Shared>, source: Option<Arc<AudioMonitorStream>>, mode: AfgStreamMode, level: AfgStreamLevel) {
    let (pal, live) = (shared.pal, &shared.generator);
    favour(pal);
    let clock = PalClock::new(pal);
    let bar1 = BAR1.load(std::sync::atomic::Ordering::Acquire);
    let block = if mode == AfgStreamMode::PingPong { AFG_HALF as u64 } else { 64 };
    let mut current = source;
    while !shared.stopped() {
        // A signal first: until then the output stays off.
        let signal = if let Some(stream) = &mut current {
            if !follow(shared, stream) {
                shared.pause();
                continue;
            }
            let feed = MonitorFeed::new(stream.clone(), shared.request.mix);
            loop {
                if u64::from(feed.backlog()) >= RESERVE + block {
                    break Some(Signal::Stream(feed));
                }
                if stream.closed() || !shared.pause() {
                    break None;
                }
            }
        } else {
            Some(Signal::Probe(0, clock.now_ns() + PROBE_NS))
        };
        let Some(signal) = signal else { continue };
        let rate = current.as_ref().map_or(PROBE_RATE, |s| s.sample_rate());
        let Some(afg) = AfgStream::new(mode, rate, level) else {
            live.error.store(EINVAL, Relaxed);
            shared.pause();
            continue;
        };
        live.error.store(0, Relaxed);
        live.rate.store(rate, Relaxed);
        let mut chase = Box::new(Chase { shared: shared.clone(), fpga: fpga(bar1), afg, signal });
        let mut gpio = SocGpio::new(PalMmio::from_pa);
        {
            let _bridge = use_bridge();
            let Chase { afg, fpga, signal, .. } = &mut *chase;
            // The stream begins with the table's second half: its reserve is one half's worth.
            let mut first = true;
            afg.start(fpga, &mut gpio, &clock, &mut |out| match signal {
                Signal::Stream(_) if std::mem::take(&mut first) => out.fill(0),
                Signal::Stream(feed) => {
                    feed.fill(out);
                }
                Signal::Probe(half, _) => {
                    afg_probe_half(*half, out);
                    *half += 1;
                }
            });
        }
        live.playing.store(true, Relaxed);
        // The refill has its deadline from here on, on a core of its own if there is one.
        let config = RtThreadConfig { core_class: CoreClass::Big as u8, ..RtThreadConfig::new(SmtPolicy::ParkSibling) };
        let core = if shared.request.shared_core || pal.version < 5 {
            0
        } else {
            (pal.rt_thread_spawn)(&config, chase_on_own_core, (&raw mut *chase).cast())
        };
        shared.pinned.store(core != 0, Relaxed);
        if core == 0 {
            chase.run(false);
        } else {
            while (pal.rt_thread_join)(core, -1) == EINTR {}
            while (pal.rt_thread_destroy)(core) == EINTR {}
        }
        shared.pinned.store(false, Relaxed);
        {
            let _bridge = use_bridge();
            chase.afg.stop(&mut chase.fpga, &mut gpio, &clock);
        }
        live.ended();
        if shared.probe {
            shared.stop.store(true, Relaxed);
        }
    }
}

fn play_on_card(shared: &Shared, source: Arc<AudioMonitorStream>, card: &UsbAudioDeviceInfo) {
    let (pal, live, request) = (shared.pal, &shared.card, &shared.request);
    favour(pal);
    let channels = usize::from(card.playback_channels);
    let mix = (!request.card_stereo).then_some(request.mix);
    let mut current = source;
    let mut frames = [[0; 2]; CARD_FRAMES];
    let mut whole = vec![0; CARD_FRAMES * channels];
    let mut samples = vec![0.0; CARD_FRAMES * channels];
    while !shared.stopped() {
        if !follow(shared, &mut current) || current.tail() < RESERVE {
            shared.pause();
            continue;
        }
        let from = current.sample_rate();
        let opened = rate_for(card, from).or_else(|_| rate_for(card, 0)).and_then(|rate| {
            let output = CardStream::open(pal, card.dev_id, USB_AUDIO_DIR_PLAYBACK, rate, card.playback_channels)?;
            let tap = LocalTap::new(card, StreamSource::FrontPlayback, card.playback_channels, card.playback_bits, rate).ok_or(EIO)?;
            Ok((rate, output, tap))
        });
        let (rate, output, tap) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                // Unplugged, or another program plays on it: try again until it is free.
                live.error.store(error, Relaxed);
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        live.error.store(0, Relaxed);
        live.rate.store(rate, Relaxed);
        let mut feed = CardFeed::new(current.clone(), mix, rate);
        let mut heard_ns = (pal.monotonic_ns)();
        while !shared.stopped() && current.sample_rate() == from {
            let playing = feed.fill(&mut frames);
            live.playing.store(playing, Relaxed);
            live.ppm.store(feed.ppm(), Relaxed);
            live.backlog.store(feed.backlog(), Relaxed);
            live.underruns.store(feed.underruns(), Relaxed);
            for (to, frame) in whole.chunks_exact_mut(channels).zip(&frames) {
                match to {
                    // One speaker plays both.
                    [one] => *one = frame[0] / 2 + frame[1] / 2,
                    [left, right, ..] => (*left, *right) = (frame[0], frame[1]),
                    [] => {}
                }
            }
            for (to, &v) in samples.iter_mut().zip(&whole) {
                *to = to_f32(v)
            }
            // A short write keeps its tail.
            let mut at = 0;
            let sent = loop {
                match output.io(&mut samples[at * channels..], channels) {
                    Ok(0) => tap.0.underrun(1),
                    Ok(n) => at += n,
                    Err(e) => break Err(e),
                }
                if at == CARD_FRAMES || shared.stopped() {
                    break Ok(());
                }
            };
            let now = (pal.monotonic_ns)();
            tap.0.samples(&whole[..at * channels], now);
            if let Err(e) = sent {
                live.error.store(e, Relaxed);
                break;
            }
            if playing {
                heard_ns = now;
            }
            // The ended stream has played out: its successor may have another format.
            if current.closed() && now.saturating_sub(heard_ns) > SILENCE_NS {
                break;
            }
        }
        live.ended();
    }
}

fn status() -> MonitorStatus {
    let probe = PROBE.load(Relaxed);
    // The test tone ends by itself.
    let Some(shared) = lock(&MONITOR).clone().filter(|s| !s.stopped()) else { return MonitorStatus { probe, ..Default::default() } };
    MonitorStatus {
        request: MonitorRequest { stream: shared.stream.load(Relaxed), ..shared.request },
        generator: shared.generator.status(),
        card: shared.card.status(),
        pinned: shared.pinned.load(Relaxed),
        probing: shared.probe,
        probe,
        late: shared.late.load(Relaxed),
        anchors: shared.anchors.load(Relaxed),
    }
}

// --- the host symbol ------------------------------------------------------------------------------

/// Answers a byte count or a stream id, or a negative errno. `HUB_MONITOR`, `HUB_MONITOR_STOP`,
/// `HUB_PROBE` and `HUB_CAPTURE*` wait for threads and for a capture in progress: like the
/// generator's entry points they belong on a worker, not on the UI thread.
pub(super) extern "C" fn mkp_usb_audio_call(op: u32, arg: u32, data: *mut u8, len: usize) -> i64 {
    // An app that a newer one replaced may still end what it began.
    let ends = matches!(op, HUB_MONITOR_STOP | HUB_CAPTURE_STOP);
    if leased() || !ends && barred() {
        return EPERM.into();
    }
    let data = if len == 0 {
        &mut []
    } else if data.is_null() || len > isize::MAX as usize {
        return EFAULT.into();
    } else {
        // SAFETY: the caller lends `len` bytes for the length of the call.
        unsafe { std::slice::from_raw_parts_mut(data, len) }
    };
    let Some(pal) = pal() else { return ENODEV.into() };
    call(pal, op, arg, data).unwrap_or_else(i64::from)
}

fn call(pal: &'static KernelPalTable, op: u32, arg: u32, data: &mut [u8]) -> Result<i64, i32> {
    match op {
        HUB_VERSION => Ok(HUB_VERSION_1),
        HUB_STREAMS => {
            ask(pal);
            let mut n = 0;
            for (to, l) in data.chunks_exact_mut(StreamInfo::BYTES).zip(lock(&LISTED).iter()) {
                to.copy_from_slice(&l.info().bytes());
                n += StreamInfo::BYTES;
            }
            Ok(n as i64)
        }
        HUB_READ => {
            ask(pal);
            read(&*stream(arg).ok_or(ENODEV)?, data)
        }
        HUB_DEVICES => {
            let capturing: Vec<u32> = lock(&LISTED).iter().filter(|l| l.stream.source == StreamSource::FrontCapture).map(|l| l.stream.device_id).collect();
            let mut n = 0;
            for (to, c) in data.chunks_exact_mut(AudioDevice::BYTES).zip(sound_cards(pal)) {
                let device = AudioDevice {
                    dev_id: c.dev_id, vendor: c.vendor, product: c.product, uac: c.uac_version,
                    playback_channels: c.playback_channels, playback_bits: c.playback_bits,
                    capture_channels: c.capture_channels, capture_bits: c.capture_bits,
                    capturing: capturing.contains(&c.dev_id), rates: c.rates, name: c.name,
                };
                to.copy_from_slice(&device.bytes());
                n += AudioDevice::BYTES;
            }
            Ok(n as i64)
        }
        HUB_CAPTURE => {
            let rate = u32::from_le_bytes(*data.first_chunk().ok_or(EINVAL)?);
            start_capture(pal, arg, rate).map(i64::from)
        }
        HUB_CAPTURE_STOP => {
            let mut captures = lock(&CAPTURES);
            let at = captures.iter().position(|c| c.dev_id == arg).ok_or(ENOENT)?;
            end_capture(captures.swap_remove(at));
            Ok(0)
        }
        HUB_MONITOR => {
            ask(pal);
            let request = MonitorRequest::parse(data.first_chunk().ok_or(EINVAL)?).ok_or(EINVAL)?;
            start_session(pal, request, false).map(|()| 0)
        }
        HUB_MONITOR_STOP => {
            end_session(&mut lock(&OWNERSHIP));
            Ok(0)
        }
        HUB_STATUS => {
            let to = data.first_chunk_mut().ok_or(EINVAL)?;
            *to = status().bytes();
            Ok(to.len() as i64)
        }
        HUB_PROBE if arg == 0 => Err(EINVAL),
        HUB_PROBE => start_session(pal, MonitorRequest { vpp_mv: arg, ..Default::default() }, true).map(|()| 0),
        HUB_PROBE_JUDGE => {
            let samples: Vec<u16> = data.as_chunks().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
            let verdict = match afg_probe_judge(&samples, arg, PROBE_RATE) {
                AfgProbe::Updates => 1,
                AfgProbe::Stuck => 2,
                AfgProbe::Gaps => 3,
                AfgProbe::NoSignal => 4,
            };
            PROBE.store(verdict, Relaxed);
            Ok(verdict.into())
        }
        _ => Err(ENOSYS),
    }
}

/// `data` begins with the cursor; the header and `f32` samples replace it.
fn read(stream: &AudioMonitorStream, data: &mut [u8]) -> Result<i64, i32> {
    let mut cursor = u64::from_le_bytes(*data.first_chunk().ok_or(EINVAL)?);
    let (head, body) = data.split_first_chunk_mut::<{ ReadHeader::BYTES }>().ok_or(EINVAL)?;
    let channels = usize::from(stream.channels);
    let mut block = [0; 1024];
    let room = (body.len() / 4).min(block.len()) / channels * channels;
    let got = stream.read(&mut cursor, &mut block[..room]);
    *head = ReadHeader {
        start: got.start, t_ns: stream.time_of(got.start), skipped: got.skipped, frames: got.frames as u32, channels: channels as u32,
    }.bytes();
    let samples = got.frames * channels;
    for (to, &v) in body.as_chunks_mut::<4>().0.iter_mut().zip(&block[..samples]) {
        *to = to_f32(v).to_le_bytes()
    }
    Ok((ReadHeader::BYTES + samples * 4) as i64)
}
