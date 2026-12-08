//! The PAL callers' side: the devices bound right now, what each class shares with the
//! controller thread, and the safe functions behind the version 8 table entries (`raw` turns
//! the table's pointers into the slices these take).
//!
//! Locks are spin locks held for a few field copies (never across a transfer or a wait).
//! A caller that must wait sleeps on its class's futex word, which the controller thread bumps
//! when it moved something for that class; a job's caller sleeps on `JOB_SEQ`. Queues that a
//! slow reader could grow without end keep their newest entries and count what they dropped
//! (MIDI input, Ethernet input); queues a writer fills take what fits and say how much.

use super::Platform;
#[path = "records.rs"]
mod records;
pub use records::*;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::*};
use makepad_os_core::abi::*;
use makepad_os_core::sync::TicketSpinLock as Lock;
use usb_audio::pcm::AudioRing;
use usb_cdc_acm::TtyPort;

pub const EPERM: i32 = 1;
pub const EIO: i32 = 5;
pub const EBADF: i32 = 9;
pub const EAGAIN: i32 = 11;
pub const EBUSY: i32 = 16;
pub const ENODEV: i32 = 19;
pub const EINVAL: i32 = 22;
pub const ENOSPC: i32 = 28;
pub const EROFS: i32 = 30;
pub const EPIPE: i32 = 32;
pub const EOVERFLOW: i32 = 75;
pub const ETIMEDOUT: i32 = 110;

/// Bytes of a `usb_blk_*` block (the mass-storage driver's `BlockDevice` blocks).
pub const BLK_BLOCK: usize = makepad_os_core::store::STORE_BLOCK_SIZE;
/// A block read or write larger than this is split into jobs of this size.
const BLK_JOB_BYTES: usize = 256 << 10;
/// MIDI input events kept for a reader that does not read; older ones are dropped and counted.
const MIDI_KEEP: usize = 4096;
/// Ethernet frames kept each way.
const NET_KEEP: usize = 256;
/// MIDI output packets queued per device.
const MIDI_TX_KEEP: usize = 4096;

pub static JOB_SEQ: AtomicU32 = AtomicU32::new(0);
pub static AUDIO_SEQ: AtomicU32 = AtomicU32::new(0);
pub static MIDI_SEQ: AtomicU32 = AtomicU32::new(0);
pub static VIDEO_SEQ: AtomicU32 = AtomicU32::new(0);
pub static SERIAL_SEQ: AtomicU32 = AtomicU32::new(0);
pub static NET_SEQ: AtomicU32 = AtomicU32::new(0);
/// MIDI input events and Ethernet frames dropped because nobody read them in time.
pub static MIDI_DROPPED: AtomicU32 = AtomicU32::new(0);
pub static NET_DROPPED: AtomicU32 = AtomicU32::new(0);

pub fn bump<P: Platform>(word: &AtomicU32) {
    word.fetch_add(1, Release);
    P::wake(word);
}

/// Waits on `word` until `ready` gives an answer. `timeout_ns` -1: no limit; 0: one look
/// (-EAGAIN); else -ETIMEDOUT when it runs out.
fn wait_for<P: Platform, T>(word: &AtomicU32, timeout_ns: i64, mut ready: impl FnMut() -> Option<T>) -> Result<T, i32> {
    let deadline = u64::try_from(timeout_ns).ok().map(|t| P::now_ns().saturating_add(t));
    loop {
        let seen = word.load(Acquire);
        if let Some(v) = ready() {
            return Ok(v);
        }
        let left = match deadline {
            None => None,
            Some(end) => {
                let now = P::now_ns();
                if now >= end {
                    return Err(if timeout_ns == 0 { -EAGAIN } else { -ETIMEDOUT });
                }
                Some(end - now)
            }
        };
        P::wait(word, seen, left);
    }
}

// --- jobs: work only the controller thread can do ----------------------------------------------

pub enum Req {
    BlkRead { block: u64, buf: Vec<u8> },
    BlkWrite { block: u64, buf: Vec<u8>, flush: bool },
    SerialConfig { index: u8, cfg: UsbSerialConfig },
    AudioOpen { cfg: UsbAudioStreamCfg },
    AudioClose { capture: bool },
    VideoOpen { cfg: UsbVideoStreamCfg },
    VideoClose,
    Xfer { req: UsbXferReq, buf: Vec<u8> },
}

pub struct Job {
    pub req: Lock<Option<Req>>,
    result: AtomicI64,
    done: AtomicBool,
}

impl Job {
    pub fn finish<P: Platform>(&self, result: i64) {
        self.result.store(result, Relaxed);
        self.done.store(true, Release);
        bump::<P>(&JOB_SEQ);
    }
}

/// A device's job queue; closed (every later post refused) when it is unplugged.
pub struct Jobs(Lock<(bool, VecDeque<Arc<Job>>)>);

impl Jobs {
    pub fn new() -> Self {
        Self(Lock::new((false, VecDeque::new())))
    }
    fn post(&self, job: Arc<Job>) -> bool {
        let mut q = self.0.lock();
        if q.0 {
            return false;
        }
        q.1.push_back(job);
        true
    }
    pub fn take(&self) -> Option<Arc<Job>> {
        self.0.lock().1.pop_front()
    }
    pub fn close(&self) -> Vec<Arc<Job>> {
        let mut q = self.0.lock();
        q.0 = true;
        q.1.drain(..).collect()
    }
}

impl Default for Jobs {
    fn default() -> Self {
        Self::new()
    }
}

/// Queues `req` on `dev_id`'s controller thread and waits for it: the result and the request
/// with its buffers.
fn run_job<P: Platform>(dev_id: u32, req: Req) -> (i64, Option<Req>) {
    let Some((jobs, wake)) = with_dev(dev_id, |d| (d.jobs.clone(), d.wake)) else { return (-i64::from(ENODEV), None) };
    let job = Arc::new(Job { req: Lock::new(Some(req)), result: AtomicI64::new(0), done: AtomicBool::new(false) });
    if !jobs.post(job.clone()) {
        return (-i64::from(ENODEV), None);
    }
    bump::<P>(wake);
    let _ = wait_for::<P, ()>(&JOB_SEQ, -1, || job.done.load(Acquire).then_some(()));
    let req = job.req.lock().take();
    (job.result.load(Relaxed), req)
}

// --- what each class shares --------------------------------------------------------------------

/// A device's open audio streams: `[playback, capture]`, each ring with its channel count.
pub struct AudioStreams(Lock<[Option<(Arc<AudioRing>, u8)>; 2]>);

impl AudioStreams {
    fn new() -> Self {
        Self(Lock::new([None, None]))
    }
    pub fn set(&self, capture: bool, stream: Option<(Arc<AudioRing>, u8)>) {
        self.0.lock()[usize::from(capture)] = stream;
    }
    fn get(&self, capture: bool) -> Option<(Arc<AudioRing>, u8)> {
        self.0.lock()[usize::from(capture)].clone()
    }
    pub fn any_open(&self) -> bool {
        self.0.lock().iter().any(Option::is_some)
    }
}

pub struct MidiTx(Lock<VecDeque<[u8; 4]>>);

impl MidiTx {
    fn new() -> Self {
        Self(Lock::new(VecDeque::new()))
    }
    pub fn pop(&self) -> Option<[u8; 4]> {
        self.0.lock().pop_front()
    }
}

/// The newest complete frame of a camera's stream.
pub struct VideoShared {
    frame: Lock<(UsbVideoFrameMeta, Vec<u8>)>,
    /// The last sequence a reader took.
    read: AtomicU64,
    streaming: AtomicBool,
}

impl VideoShared {
    pub fn new() -> Self {
        Self { frame: Lock::new((UsbVideoFrameMeta::default(), Vec::new())), read: AtomicU64::new(0), streaming: AtomicBool::new(false) }
    }
    pub fn start(&self, format: u32, width: u16, height: u16) {
        let mut f = self.frame.lock();
        let stride = match format {
            USB_VIDEO_FMT_YUY2 => u32::from(width) * 2,
            USB_VIDEO_FMT_NV12 => u32::from(width),
            _ => 0,
        };
        f.0 = UsbVideoFrameMeta { format, width, height, stride, ..UsbVideoFrameMeta::default() };
        self.read.store(0, Relaxed);
        self.streaming.store(true, Release);
    }
    pub fn stop(&self) {
        self.streaming.store(false, Release);
    }
    /// The controller thread's copy of a frame the stream completed. The buffer is reused, so
    /// steady streaming allocates nothing.
    pub fn publish<P: Platform>(&self, data: &[u8], seq: u64) {
        {
            let mut f = self.frame.lock();
            f.1.clear();
            f.1.extend_from_slice(data);
            f.0.bytes = data.len() as u32;
            f.0.sequence = seq;
            f.0.timestamp_ns = P::now_ns();
        }
        bump::<P>(&VIDEO_SEQ);
    }
}

impl Default for VideoShared {
    fn default() -> Self {
        Self::new()
    }
}

/// One CDC-ACM port: the driver's rings, a byte a readiness poll took, the line state.
pub struct SerialShared {
    port: Lock<TtyPort>,
    stash: Lock<Vec<u8>>,
    state: AtomicU32,
    gone: AtomicBool,
    pub index: u8,
}

impl SerialShared {
    pub fn new(port: TtyPort, index: u8) -> Self {
        Self { port: Lock::new(port), stash: Lock::new(Vec::new()), state: AtomicU32::new(0), gone: AtomicBool::new(false), index }
    }
    pub fn set_state(&self, state: u16) {
        self.state.store(u32::from(state), Relaxed);
    }
    pub fn gone(&self) {
        self.gone.store(true, Release);
    }
    fn read(&self, dst: &mut [u8]) -> Result<usize, i32> {
        {
            let mut stash = self.stash.lock();
            if !stash.is_empty() {
                let n = stash.len().min(dst.len());
                dst[..n].copy_from_slice(&stash[..n]);
                stash.drain(..n);
                return Ok(n);
            }
        }
        self.port.lock().read(dst).map_err(|_| -ENODEV)
    }
}

/// The USB Ethernet adapter `dev::net` sends and receives on when no other NIC is up.
pub struct NetShared {
    mac: [u8; 6],
    rx: Lock<VecDeque<Vec<u8>>>,
    tx: Lock<VecDeque<Vec<u8>>>,
    wake: &'static AtomicU32,
}

impl NetShared {
    pub fn new(mac: [u8; 6], wake: &'static AtomicU32) -> Self {
        Self { mac, rx: Lock::new(VecDeque::new()), tx: Lock::new(VecDeque::new()), wake }
    }
    pub fn take_tx(&self) -> Option<Vec<u8>> {
        self.tx.lock().pop_front()
    }
    pub fn push_rx(&self, frame: &[u8]) {
        let mut q = self.rx.lock();
        if q.len() == NET_KEEP {
            q.pop_front();
            NET_DROPPED.fetch_add(1, Relaxed);
        }
        q.push_back(frame.to_vec());
    }
}

static NET: Lock<Option<Arc<NetShared>>> = Lock::new(None);

/// Makes `shared` the USB Ethernet device unless one is already; false then.
pub fn net_attach<P: Platform>(shared: &Arc<NetShared>) -> bool {
    let mut net = NET.lock();
    if net.is_some() {
        return false;
    }
    *net = Some(shared.clone());
    drop(net);
    bump::<P>(&NET_SEQ);
    true
}

pub fn net_detach<P: Platform>(shared: &Arc<NetShared>) {
    let mut net = NET.lock();
    if net.as_ref().is_some_and(|n| Arc::ptr_eq(n, shared)) {
        *net = None;
    }
    drop(net);
    bump::<P>(&NET_SEQ);
}

fn net() -> Option<Arc<NetShared>> {
    NET.lock().clone()
}

pub fn net_is_up() -> bool {
    NET.lock().is_some()
}

pub fn net_mac() -> [u8; 6] {
    net().map_or([0; 6], |n| n.mac)
}

/// Queues a frame for the adapter; false when there is none or its queue is full (a datagram
/// sender repeats, as with any NIC whose buffers are out).
pub fn net_send<P: Platform>(frame: &[u8]) -> bool {
    let Some(n) = net() else { return false };
    {
        let mut q = n.tx.lock();
        if q.len() >= NET_KEEP {
            return false;
        }
        q.push_back(frame.to_vec());
    }
    bump::<P>(n.wake);
    true
}

/// The oldest received frame, copied into `out` (cut to fit). Never waits.
pub fn net_recv(out: &mut [u8]) -> Option<usize> {
    let frame = net()?.rx.lock().pop_front()?;
    let n = frame.len().min(out.len());
    out[..n].copy_from_slice(&frame[..n]);
    Some(n)
}

pub fn net_rx_seq() -> u32 {
    NET_SEQ.load(Acquire)
}

pub fn net_wait_rx<P: Platform>(seq: u32, timeout_ns: u64) {
    P::wait(&NET_SEQ, seq, Some(timeout_ns));
}

// --- the registry ------------------------------------------------------------------------------

pub struct DevEntry {
    pub id: u32,
    pub summary: UsbDeviceSummary,
    pub wake: &'static AtomicU32,
    pub jobs: Arc<Jobs>,
    pub audio: Option<UsbAudioDeviceInfo>,
    pub audio_streams: Arc<AudioStreams>,
    pub midi: Vec<UsbMidiPortInfo>,
    pub midi_tx: Arc<MidiTx>,
    pub video: Option<(UsbVideoDeviceInfo, Arc<VideoShared>)>,
    pub blk: Option<UsbBlkDeviceInfo>,
    pub serial: Vec<(UsbSerialPortInfo, Arc<SerialShared>)>,
}

impl DevEntry {
    pub fn new(id: u32, summary: UsbDeviceSummary, wake: &'static AtomicU32, jobs: Arc<Jobs>) -> Self {
        Self {
            id,
            summary,
            wake,
            jobs,
            audio: None,
            audio_streams: Arc::new(AudioStreams::new()),
            midi: Vec::new(),
            midi_tx: Arc::new(MidiTx::new()),
            video: None,
            blk: None,
            serial: Vec::new(),
        }
    }
}

static DEVICES: Lock<Vec<DevEntry>> = Lock::new(Vec::new());
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
static MIDI_RX: Lock<VecDeque<UsbMidiEvent>> = Lock::new(VecDeque::new());

/// A new device id: never reused, and small enough that `id << 4 | cable` and `id << 1 | dir`
/// stay positive in an `i32`.
pub fn alloc_id() -> u32 {
    NEXT_ID.fetch_add(1, Relaxed) & 0x07FF_FFFF
}

pub fn insert<P: Platform>(entry: DevEntry) {
    DEVICES.lock().push(entry);
    wake_all::<P>();
}

pub fn remove<P: Platform>(id: u32) {
    let gone = {
        let mut devs = DEVICES.lock();
        devs.iter().position(|d| d.id == id).map(|at| devs.remove(at))
    };
    // Dropped outside the lock: the last references to the shared state may go here.
    drop(gone);
    wake_all::<P>();
}

fn wake_all<P: Platform>() {
    for word in [&JOB_SEQ, &AUDIO_SEQ, &MIDI_SEQ, &VIDEO_SEQ, &SERIAL_SEQ, &NET_SEQ] {
        bump::<P>(word);
    }
}

fn with_dev<T>(id: u32, f: impl FnOnce(&DevEntry) -> T) -> Option<T> {
    DEVICES.lock().iter().find(|d| d.id == id).map(f)
}

/// Fills `out` with the records `each` gives per device; returns how many there are in all.
fn list<T: Copy>(out: &mut [T], mut each: impl FnMut(&DevEntry, &mut dyn FnMut(T))) -> usize {
    let mut n = 0;
    for d in DEVICES.lock().iter() {
        each(d, &mut |rec| {
            if let Some(slot) = out.get_mut(n) {
                *slot = rec;
            }
            n += 1;
        });
    }
    n
}

pub fn midi_push(port_id: u32, packets: &[[u8; 4]]) {
    let mut q = MIDI_RX.lock();
    for &packet in packets {
        if q.len() == MIDI_KEEP {
            q.pop_front();
            MIDI_DROPPED.fetch_add(1, Relaxed);
        }
        q.push_back(UsbMidiEvent { timestamp_ns: 0, port_id, packet });
    }
}

// --- the table's entries, as safe functions -----------------------------------------------------

pub fn audio_list(out: &mut [UsbAudioDeviceInfo]) -> usize {
    list(out, |d, put| {
        if let Some(info) = d.audio {
            put(info)
        }
    })
}

/// A stream handle: `dev_id << 1 | capture`.
pub fn audio_open<P: Platform>(dev_id: u32, cfg: &UsbAudioStreamCfg) -> i32 {
    let capture = match cfg.dir {
        USB_AUDIO_DIR_PLAYBACK => false,
        USB_AUDIO_DIR_CAPTURE => true,
        _ => return -EINVAL,
    };
    let mut cfg = *cfg;
    if cfg.channels == 0 {
        cfg.channels = with_dev(dev_id, |d| d.audio.map_or(0, |a| if capture { a.capture_channels } else { a.playback_channels })).unwrap_or(0).into();
    }
    match run_job::<P>(dev_id, Req::AudioOpen { cfg }).0 {
        0 => (dev_id << 1 | u32::from(capture)) as i32,
        e => e as i32,
    }
}

/// The channels of an open stream: what one frame of `usb_audio_io` holds.
pub fn audio_channels(handle: u32) -> Result<u8, i32> {
    match with_dev(handle >> 1, |d| d.audio_streams.get(handle & 1 != 0)) {
        None => Err(-ENODEV),
        Some(None) => Err(-EBADF),
        Some(Some((_, channels))) => Ok(channels.max(1)),
    }
}

pub fn audio_close<P: Platform>(handle: u32) -> i32 {
    run_job::<P>(handle >> 1, Req::AudioClose { capture: handle & 1 != 0 }).0 as i32
}

/// Playback takes `buf`'s frames, capture fills them: `buf` holds interleaved `f32` bit
/// patterns, `buf.len() / channels` frames at most. Converted with integer arithmetic only.
pub fn audio_io<P: Platform>(handle: u32, buf: &mut [u32], timeout_ns: i64) -> i64 {
    let capture = handle & 1 != 0;
    let Some(stream) = with_dev(handle >> 1, |d| d.audio_streams.get(capture)) else { return -i64::from(ENODEV) };
    let Some((ring, channels)) = stream else { return -i64::from(EBADF) };
    let ch = usize::from(channels.max(1));
    let frames = buf.len() / ch;
    if frames == 0 {
        return 0;
    }
    let mut tmp = [0i32; 256];
    let chunk = tmp.len() / ch * ch;
    let moved = wait_for::<P, i64>(&AUDIO_SEQ, timeout_ns, || {
        if ring.is_closed() {
            return Some(-i64::from(ENODEV));
        }
        let mut done = 0usize;
        while done < frames {
            let samples = &mut buf[done * ch..frames * ch];
            let take = samples.len().min(chunk);
            let n = if capture {
                let got = ring.pop(&mut tmp[..take]);
                for (o, &s) in samples.iter_mut().zip(&tmp[..got * ch]) {
                    *o = s32_to_f32_bits(s);
                }
                got
            } else {
                for (t, &s) in tmp.iter_mut().zip(&samples[..take]) {
                    *t = f32_bits_to_s32(s);
                }
                ring.push(&tmp[..take])
            };
            done += n;
            if n * ch < take {
                break;
            }
        }
        (done > 0).then_some(done as i64)
    });
    moved.unwrap_or_else(i64::from)
}

pub fn midi_list(out: &mut [UsbMidiPortInfo]) -> usize {
    list(out, |d, put| d.midi.iter().for_each(|&p| put(p)))
}

pub fn midi_recv<P: Platform>(out: &mut [UsbMidiEvent], timeout_ns: i64) -> i64 {
    if out.is_empty() {
        return 0;
    }
    wait_for::<P, i64>(&MIDI_SEQ, timeout_ns, || {
        let mut q = MIDI_RX.lock();
        let n = q.len().min(out.len());
        for (o, e) in out.iter_mut().zip(q.drain(..n)) {
            *o = e;
        }
        (n > 0).then_some(n as i64)
    })
    .unwrap_or_else(i64::from)
}

pub fn midi_send<P: Platform>(port_id: u32, packets: &[[u8; 4]]) -> i64 {
    let cable = (port_id & 15) as u8;
    let Some(found) = with_dev(port_id >> 4, |d| d.midi.iter().any(|p| p.port_id == port_id && p.dirs & USB_MIDI_DIR_OUT != 0).then(|| (d.midi_tx.clone(), d.wake))) else {
        return -i64::from(ENODEV);
    };
    let Some((tx, wake)) = found else { return -i64::from(EINVAL) };
    let n = {
        let mut q = tx.0.lock();
        let n = packets.len().min(MIDI_TX_KEEP.saturating_sub(q.len()));
        q.extend(packets[..n].iter().map(|p| [cable << 4 | p[0] & 15, p[1], p[2], p[3]]));
        n
    };
    bump::<P>(wake);
    n as i64
}

pub fn video_list(out: &mut [UsbVideoDeviceInfo]) -> usize {
    list(out, |d, put| {
        if let Some((info, _)) = d.video {
            put(info)
        }
    })
}

/// The handle is the camera's `dev_id`: one stream per camera.
pub fn video_open<P: Platform>(dev_id: u32, cfg: &UsbVideoStreamCfg) -> i32 {
    match run_job::<P>(dev_id, Req::VideoOpen { cfg: *cfg }).0 {
        0 => dev_id as i32,
        e => e as i32,
    }
}

pub fn video_close<P: Platform>(handle: u32) -> i32 {
    run_job::<P>(handle, Req::VideoClose).0 as i32
}

pub fn video_read_frame<P: Platform>(handle: u32, meta: &mut UsbVideoFrameMeta, dst: &mut [u8], timeout_ns: i64) -> i64 {
    wait_for::<P, i64>(&VIDEO_SEQ, timeout_ns, || {
        let Some(video) = with_dev(handle, |d| d.video.as_ref().map(|v| v.1.clone())) else { return Some(-i64::from(ENODEV)) };
        let Some(v) = video else { return Some(-i64::from(EINVAL)) };
        if !v.streaming.load(Acquire) {
            return Some(-i64::from(EBADF));
        }
        let f = v.frame.lock();
        if f.0.sequence <= v.read.load(Relaxed) {
            return None;
        }
        *meta = f.0;
        if f.1.len() > dst.len() {
            return Some(-i64::from(ENOSPC));
        }
        dst[..f.1.len()].copy_from_slice(&f.1);
        v.read.store(f.0.sequence, Relaxed);
        Some(f.1.len() as i64)
    })
    .unwrap_or_else(i64::from)
}

pub fn blk_list(out: &mut [UsbBlkDeviceInfo]) -> usize {
    list(out, |d, put| {
        if let Some(info) = d.blk {
            put(info)
        }
    })
}

fn blk_check(dev_id: u32, block: u64, bytes: usize) -> Result<UsbBlkDeviceInfo, i32> {
    let info = with_dev(dev_id, |d| d.blk).ok_or(-ENODEV)?.ok_or(-ENODEV)?;
    let count = (bytes / BLK_BLOCK) as u64;
    if bytes == 0 || bytes % BLK_BLOCK != 0 || block.checked_add(count).is_none_or(|end| end > info.blocks) {
        return Err(-EINVAL);
    }
    Ok(info)
}

pub fn blk_read<P: Platform>(dev_id: u32, block: u64, dst: &mut [u8]) -> i32 {
    if let Err(e) = blk_check(dev_id, block, dst.len()) {
        return e;
    }
    let mut at = block;
    for chunk in dst.chunks_mut(BLK_JOB_BYTES) {
        match run_job::<P>(dev_id, Req::BlkRead { block: at, buf: vec![0; chunk.len()] }) {
            (0, Some(Req::BlkRead { buf, .. })) => chunk.copy_from_slice(&buf),
            (0, _) => return -EIO,
            (e, _) => return e as i32,
        }
        at += (chunk.len() / BLK_BLOCK) as u64;
    }
    0
}

pub fn blk_write<P: Platform>(dev_id: u32, block: u64, src: &[u8], flags: u32) -> i32 {
    let info = match blk_check(dev_id, block, src.len()) {
        Ok(info) => info,
        // A flush alone (no bytes) is a valid write.
        Err(e) if !(src.is_empty() && e == -EINVAL) => return e,
        Err(_) => match with_dev(dev_id, |d| d.blk) {
            Some(Some(info)) => info,
            _ => return -ENODEV,
        },
    };
    if flags & USB_BLK_WRITE_ALLOW == 0 || info.flags & USB_BLK_WRITE_PROTECTED != 0 {
        return -EROFS;
    }
    let flush = flags & USB_BLK_WRITE_FLUSH != 0;
    let chunks = src.len().div_ceil(BLK_JOB_BYTES).max(1);
    let mut at = block;
    for i in 0..chunks {
        let chunk = &src[(i * BLK_JOB_BYTES).min(src.len())..((i + 1) * BLK_JOB_BYTES).min(src.len())];
        let last = i + 1 == chunks;
        match run_job::<P>(dev_id, Req::BlkWrite { block: at, buf: chunk.to_vec(), flush: flush && last }).0 {
            0 => {}
            e => return e as i32,
        }
        at += (chunk.len() / BLK_BLOCK) as u64;
    }
    0
}

pub fn serial_list(out: &mut [UsbSerialPortInfo]) -> usize {
    list(out, |d, put| {
        for (info, shared) in &d.serial {
            put(UsbSerialPortInfo { state: shared.state.load(Relaxed) as u16, ..*info })
        }
    })
}

fn serial_port(port_id: u32) -> Result<(Arc<SerialShared>, &'static AtomicU32), i32> {
    with_dev(port_id >> 4, |d| d.serial.iter().find(|(i, _)| i.port_id == port_id).map(|(_, s)| (s.clone(), d.wake)))
        .flatten()
        .ok_or(-ENODEV)
}

pub fn serial_config<P: Platform>(port_id: u32, cfg: &UsbSerialConfig) -> i32 {
    let index = match serial_port(port_id) {
        Ok((s, _)) => s.index,
        Err(e) => return e,
    };
    run_job::<P>(port_id >> 4, Req::SerialConfig { index, cfg: *cfg }).0 as i32
}

pub fn serial_read<P: Platform>(port_id: u32, dst: &mut [u8], timeout_ns: i64) -> i64 {
    let (port, _) = match serial_port(port_id) {
        Ok(p) => p,
        Err(e) => return i64::from(e),
    };
    if dst.is_empty() {
        return 0;
    }
    wait_for::<P, i64>(&SERIAL_SEQ, timeout_ns, || match port.read(dst) {
        Ok(0) if port.gone.load(Acquire) => Some(-i64::from(ENODEV)),
        Ok(0) => None,
        Ok(n) => Some(n as i64),
        Err(e) => Some(i64::from(e)),
    })
    .unwrap_or_else(i64::from)
}

pub fn serial_write<P: Platform>(port_id: u32, src: &[u8], timeout_ns: i64) -> i64 {
    let (port, wake) = match serial_port(port_id) {
        Ok(p) => p,
        Err(e) => return i64::from(e),
    };
    if src.is_empty() {
        return 0;
    }
    let r = wait_for::<P, i64>(&SERIAL_SEQ, timeout_ns, || match port.port.lock().write(src) {
        Ok(0) => None,
        Ok(n) => Some(n as i64),
        Err(_) => Some(-i64::from(ENODEV)),
    })
    .unwrap_or_else(i64::from);
    if r > 0 {
        bump::<P>(wake);
    }
    r
}

/// `USB_SERIAL_READY_*` bits, waiting up to `timeout_ns` for one of them to be set.
pub fn serial_poll<P: Platform>(port_id: u32, timeout_ns: i64) -> i64 {
    let (port, _) = match serial_port(port_id) {
        Ok(p) => p,
        Err(_) => return USB_SERIAL_READY_HANGUP,
    };
    wait_for::<P, i64>(&SERIAL_SEQ, timeout_ns, || {
        if port.gone.load(Acquire) {
            return Some(USB_SERIAL_READY_HANGUP);
        }
        let mut stash = port.stash.lock();
        if stash.is_empty() {
            let mut b = [0u8; 256];
            if let Ok(n) = port.port.lock().read(&mut b) {
                stash.extend_from_slice(&b[..n]);
            }
        }
        let mut ready = USB_SERIAL_READY_WRITE;
        if !stash.is_empty() {
            ready |= USB_SERIAL_READY_READ;
        }
        Some(ready)
    })
    .unwrap_or(0)
}

pub fn device_list(out: &mut [UsbDeviceSummary]) -> usize {
    list(out, |d, put| put(d.summary))
}

/// One raw transfer; `data` is the caller's buffer. Fills `req.actual` and `req.status`.
pub fn device_xfer<P: Platform>(dev_id: u32, req: &mut UsbXferReq, data: &mut [u8]) -> i32 {
    req.actual = 0;
    let r = device_xfer_inner::<P>(dev_id, req, data);
    req.status = r;
    r
}

fn device_xfer_inner<P: Platform>(dev_id: u32, req: &mut UsbXferReq, data: &mut [u8]) -> i32 {
    let Some(bound) = with_dev(dev_id, |d| d.summary.bound) else { return -ENODEV };
    if bound != 0 {
        return -EBUSY;
    }
    if req.kind == USB_XFER_CONTROL && req.setup[0] & 0x7F == 0 && matches!(req.setup[1], 0x05 | 0x09) {
        return -EPERM;
    }
    let dir_in = match req.kind {
        USB_XFER_CONTROL => req.setup[0] & 0x80 != 0,
        USB_XFER_BULK | USB_XFER_INTERRUPT => req.endpoint & 0x80 != 0,
        _ => return -EINVAL,
    };
    let buf = if dir_in { vec![0; data.len()] } else { data.to_vec() };
    match run_job::<P>(dev_id, Req::Xfer { req: *req, buf }) {
        (0, Some(Req::Xfer { req: done, buf })) => {
            req.actual = done.actual.min(data.len() as u32);
            if dir_in {
                let n = req.actual as usize;
                data[..n].copy_from_slice(&buf[..n]);
            }
            0
        }
        (0, _) => -EIO,
        (e, _) => e as i32,
    }
}
