//! Desk Link's encoder thread: the capture's picture texture (its encode surface) goes to
//! `makepad_video::VideoStreamEncoder` with the completion of the frame that rendered it, and each
//! encoded picture to every watching viewer. The UI thread only queues jobs (never waits).
//!
//! A GPU with several encode engines (`EncoderCaps::engines`) runs one stream per engine,
//! each on a worker thread of its own: as tiles (each picture split into bands, encoded at once:
//! the lowest latency, the default) or interleaved (the engines take whole pictures in turn:
//! the most pictures per second at one picture's latency). A picture larger than one stream
//! takes (`VideoStreamEncoder::max_size`, e.g. 4096 wide for H.264 on some GPUs) is cut into columns
//! as well (`TilePlan`); the tiles of a picture spread over all engines. Tiles of two pictures
//! may be in flight at once (each engine encodes its tiles in order), so a picture's encode
//! overlaps the next one's copy and submit.

use makepad_desk_link as proto;
use makepad_desk_link::tiles::{TileDone, TileEncoders, TileSink, TileSpec, TileWork};
#[cfg(any(makepad_os, test))]
use makepad_widgets::makepad_platform::video_file::{SurfaceFormat, SurfaceKind};
#[cfg(makepad_os)]
use makepad_widgets::makepad_platform::video_file::makepados_stream_encoder::SurfacePipeline;
use makepad_widgets::makepad_platform::video_file::{GpuCompletion, StreamTile, SurfaceHandle, StreamTuning, StreamVideoCodec, VideoStreamEncoder, VideoStreamEncoderOptions};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use makepad_desk_link::server::{self, Feed, Out};
pub use super::capture::{InFlight, TilePlan};
pub use super::settings::Split;

/// The viewers a picture goes to: their queue and their feed (backlog, pause, whether the
/// picture goes to them: `Feed::admit`).
pub type Subscribers = Arc<Mutex<Vec<(Sender<Out>, Arc<Feed>)>>>;

/// Hold capture only when all viewers following the stream are late. A
/// momentary write backlog between pictures need not break a decoder's chain.
pub(super) fn hold_capture<'a>(feeds: impl IntoIterator<Item = &'a Feed>) -> bool {
    let mut late = false;
    for feed in feeds {
        if !feed.watching() || feed.skipping() {
            continue;
        }
        if !feed.late() {
            return false;
        }
        late = true;
    }
    late
}

/// True: at least one viewer's session took the picture.
fn send_picture(viewers: &[(Sender<Out>, Arc<Feed>)], frame: u32, key: bool, picture: proto::Video) -> bool {
    // Let a slow viewer go only when a whole picture is ready to skip and
    // another viewer keeps up. A key frame's write may have drained by now.
    if viewers.len() > 1 && viewers.iter().any(|(_, feed)| feed.behind()) {
        server::hold(viewers.iter().map(|(_, feed)| &**feed));
    }
    let mut taken = false;
    for (out, feed) in viewers {
        if !feed.admit(frame, key) {
            continue;
        }
        feed.backlog.fetch_add(1, Ordering::AcqRel);
        // All sessions share the encoded payload. Only the handle is cloned.
        if out.send(Out::Video(picture.clone())).is_err() {
            feed.backlog.fetch_sub(1, Ordering::AcqRel);
        } else {
            taken = true;
        }
    }
    taken
}

pub enum Job {
    /// `refine`: the last picture again at a near-lossless QP (the desktop held still). `held`:
    /// its texture is not drawn over until every engine's read of it is done (dropped then).
    /// `hevc`: H.265 (else H.264); `sharp`: the encoder's best pictures per bit (else its
    /// fastest).
    Picture { surface: SurfaceHandle, held: InFlight, size: [u32; 2], ready: GpuCompletion, built_ns: u64, fps: u32, kbps: u32, split: Split, full_chroma: bool, refine: bool, plan: TilePlan, hevc: bool, sharp: bool },
    Keyframe,
    /// The GPU device was replaced (`Event::GpuReset`): the encoder is opened again on the new
    /// one with the next picture, which starts with a key frame.
    Reset,
}

enum LoopMsg {
    Job(Job),
    Done(Done),
    Stop,
}

pub struct Encoder {
    tx: Sender<LoopMsg>,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.tx.send(LoopMsg::Stop);
    }
}

/// The encoder's side of the per-second timeline (read and reset by the WM each second):
/// pictures whose every part is encoded, refinements among them, the slowest picture's frame
/// submit -> bitstream (µs).
#[derive(Default)]
pub struct EncodeStats {
    pub pictures: AtomicU64,
    pub refined: AtomicU64,
    pub encode_us_max: AtomicU64,
    /// The slowest tile's encode (the push into the encoder until its bitstream, µs) of every
    /// picture, summed, and the pictures: the adaptive rate's encoder-bound test.
    pub tile_us_sum: AtomicU64,
    pub tile_pictures: AtomicU64,
    scanout: Mutex<ScanoutTiming>,
    /// Pictures given to a pipelined scanout encoder, and those that found the one before still
    /// in it: how often both of its slots worked.
    pipelined: AtomicU64,
    overlapped: AtomicU64,
    rate: RateWindow,
    /// The last picture sent out (its frame number): a viewer's `Stats` frame against it is how
    /// far that viewer is behind.
    pub last_frame: std::sync::atomic::AtomicU32,
}

/// Pictures encoded, and given to at least one viewer, since the last line. The line's timer is
/// not exact, so the rates divide by the time that really passed.
#[derive(Default)]
struct RateWindow {
    encoded: AtomicU64,
    queued: AtomicU64,
    /// 0 until the session starts.
    since_ns: AtomicU64,
}

impl RateWindow {
    fn take_line(&self, now_ns: u64) -> String {
        let [encoded, queued] = [&self.encoded, &self.queued].map(|n| n.swap(0, Ordering::Relaxed));
        let since = self.since_ns.swap(now_ns, Ordering::Relaxed);
        let elapsed = now_ns.saturating_sub(since);
        if since == 0 || elapsed == 0 || encoded == 0 { return String::new(); }
        let fps = |n: u64| n as f64 * 1e9 / elapsed as f64;
        format!(" · encode_fps={:.1} send_fps={:.1}", fps(encoded), fps(queued))
    }
}

#[derive(Default)]
struct ScanoutTiming {
    frames: u64,
    queue_us: u64,
    fence_us: u64,
    encode_us: u64,
}

impl EncodeStats {
    // Keep each sample and its count together. Neither the worker nor the UI
    // waits for a timing sample at the one-second boundary.
    fn scanout_sample(&self, built_ns: u64, pushed_ns: u64, push_us: u64, encode_us: u32) {
        let Ok(mut t) = self.scanout.try_lock() else { return };
        let encode_us = u64::from(encode_us).min(push_us);
        t.frames += 1;
        t.queue_us += pushed_ns.saturating_sub(built_ns) / 1000;
        // A pipelined scanout includes the GPU dependency in encode_us.
        // The remainder measures any CPU fence wait and packet return.
        t.fence_us += push_us - encode_us;
        t.encode_us += encode_us;
    }

    #[cfg(any(makepad_os, test))]
    fn pipelined_submit(&self, in_flight: usize) {
        self.pipelined.fetch_add(1, Ordering::Relaxed);
        self.overlapped.fetch_add(u64::from(in_flight > 0), Ordering::Relaxed);
    }

    fn take_overlap(&self) -> String {
        let [pictures, overlapped] = [&self.pipelined, &self.overlapped].map(|n| n.swap(0, Ordering::Relaxed));
        if pictures == 0 { return String::new(); }
        format!(" · overlap {}%", overlapped.min(pictures) * 100 / pictures)
    }

    /// The end of the timeline's line: the picture rates, and a scanout stream's timing.
    pub(super) fn take_scanout_line(&self) -> String {
        self.take_scanout_timing() + &self.take_overlap() + &self.rate.take_line(makepad_hal::clock_ns())
    }

    fn take_scanout_timing(&self) -> String {
        let t = match self.scanout.try_lock() {
            Ok(mut t) => std::mem::take(&mut *t),
            Err(_) => return String::new(),
        };
        if t.frames == 0 { return String::new(); }
        let ms = |us: u64| us as f64 / t.frames as f64 / 1000.0;
        format!(" · scanout frames {} (mean queue {:.1} ms, fence ~{:.1} ms, encode {:.1} ms)",
            t.frames, ms(t.queue_us), ms(t.fence_us), ms(t.encode_us))
    }

    /// A new session's timeline counts from zero. Never waits for a timing sample.
    pub(super) fn reset(&self) {
        for n in [&self.pictures, &self.refined, &self.encode_us_max, &self.tile_us_sum, &self.tile_pictures, &self.pipelined, &self.overlapped, &self.rate.encoded, &self.rate.queued] {
            n.store(0, Ordering::Relaxed);
        }
        self.rate.since_ns.store(makepad_hal::clock_ns(), Ordering::Relaxed);
        if let Ok(mut t) = self.scanout.try_lock() {
            *t = ScanoutTiming::default();
        }
    }
}

/// Puts the calling stream worker in the interactive class: below the desktop's UI, above
/// everything that is not live. Elsewhere the encoder's threads keep the system's default.
fn prioritize_stream_worker() {
    #[cfg(all(makepad_os, target_arch = "aarch64"))]
    {
        use makepad_widgets::makepad_platform::{thread::PriorityStatus, Cx, CxThreadPriority};
        // MakepadOS maps UserInitiated to its INTERACTIVE class.
        if Cx::set_thread_priority(CxThreadPriority::UserInitiated) != PriorityStatus::Applied {
            super::note("desk link: a stream worker keeps the default priority");
        }
    }
}

/// `prioritize_stream_worker`, once per thread: for a callback on a worker spawned elsewhere.
fn prioritize_stream_worker_once() {
    thread_local! { static DONE: Cell<bool> = const { Cell::new(false) }; }
    if !DONE.replace(true) { prioritize_stream_worker(); }
}

impl Encoder {
    /// The thread; `wake` tells the UI about a failure (`note`s carry the text).
    pub fn start(subscribers: Subscribers, wake: Arc<dyn Fn() + Send + Sync>, stats: Arc<EncodeStats>) -> Result<Encoder, String> {
        let (tx, rx) = channel();
        let done_tx = tx.clone();
        std::thread::Builder::new()
            .name("desk-link-encode".into())
            .spawn(move || run(rx, done_tx, subscribers, wake, stats))
            .map_err(|e| e.to_string())?;
        Ok(Encoder { tx })
    }

    pub fn send(&self, job: Job) {
        let _ = self.tx.send(LoopMsg::Job(job));
    }

    /// An encoder without its thread: the jobs sent since the last call.
    #[cfg(test)]
    pub fn tap() -> (Encoder, impl Fn() -> Vec<Job>) {
        let (tx, rx) = channel();
        let jobs = move || rx.try_iter().filter_map(|msg| match msg { LoopMsg::Job(job) => Some(job), _ => None }).collect();
        (Encoder { tx }, jobs)
    }
}

/// One engine's stream: the part of each picture it takes (its worker is the tile fan-out's,
/// `makepad_desk_link::tiles`).
struct Stream {
    /// Its share of the picture's area: of the whole stream's rate.
    share: f64,
    /// Its tile's first column and row (tiles), or 0, 0 (whole pictures).
    x0: u32,
    y0: u32,
}

/// The streams of a shape: their parts and their workers (one tile each).
struct Streams {
    list: Vec<Stream>,
    workers: Workers,
}

enum Workers {
    Tiles(TileEncoders<PictureTag>),
    #[cfg(makepad_os)]
    Scanout(Box<SurfacePipeline<ScanoutFrame>>),
}

#[cfg(makepad_os)]
struct ScanoutFrame {
    held: Arc<dyn Send + Sync>,
    tag: PictureTag,
    key: bool,
    pushed_ns: u64,
}

impl Workers {
    #[cfg(makepad_os)]
    fn is_pipelined(&self) -> bool {
        match self {
            Self::Tiles(_) => false,
            Self::Scanout(_) => true,
        }
    }

    // Number of older whole pictures allowed to remain when submitting the next.
    fn previous_pictures(&self) -> usize {
        match self {
            Self::Tiles(workers) => workers.len().saturating_sub(1),
            #[cfg(makepad_os)]
            Self::Scanout(_) => 1,
        }
    }

    fn accepts(&self, _surface: &SurfaceHandle) -> bool {
        match self {
            Self::Tiles(_) => true,
            #[cfg(makepad_os)]
            Self::Scanout(encoder) => encoder.is_pipelined_surface(_surface),
        }
    }

    fn push(&mut self, i: usize, work: TileWork<PictureTag>) -> bool {
        match self {
            Self::Tiles(workers) => workers.push(i, work),
            #[cfg(makepad_os)]
            Self::Scanout(encoder) => {
                let frame = ScanoutFrame {
                    held: work.held, tag: work.tag, key: work.key, pushed_ns: makepad_hal::clock_ns(),
                };
                encoder.submit_surface(&work.surface, &work.ready, work.pts_100ns, work.key, work.kbps, frame)
            }
        }
    }
}

/// How long a picture waits for its frame's GPU work. A GPU still busy then is late, not broken.
#[cfg(any(makepad_os, test))]
const FRAME_WAIT: Duration = Duration::from_secs(2);

/// Whether the frame behind `ready` is over, failed ones too (their submission reports it), within
/// `limit`. `meanwhile` runs every millisecond of the wait, so the picture before goes out as soon
/// as it is encoded; `None` once it answers false.
#[cfg(any(makepad_os, test))]
fn await_frame(ready: &GpuCompletion, limit: Duration, mut meanwhile: impl FnMut() -> bool) -> Option<bool> {
    let start = Instant::now();
    loop {
        let _ = ready.wait(Duration::from_millis(1));
        if ready.poll().is_some() { return Some(true); }
        if !meanwhile() { return None; }
        if start.elapsed() >= limit { return Some(false); }
    }
}

/// What the streams are opened for: a picture of another shape opens them again.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Shape {
    split: Split,
    full_chroma: bool,
    fps: u32,
    plan: TilePlan,
    hevc: bool,
    sharp: bool,
}

/// Handle zero reads the latest desktop at encode time. Only ordinary
/// pictures from the same whole-picture stream can replace one another.
#[cfg(any(makepad_os, test))]
fn scanout_fence(job: &Job, size: [u32; 2], shape: Shape) -> Option<&GpuCompletion> {
    let Job::Picture { surface, size: source, ready, fps, split, full_chroma, refine: false, plan, hevc, sharp, .. } = job else { return None };
    if surface.kind != SurfaceKind::DirectScanout || surface.id != 0 || surface.format != SurfaceFormat::Bgra8
        || surface.size != size || *source != size || *plan != TilePlan::WHOLE
        || *fps != shape.fps || *split != shape.split || *full_chroma != shape.full_chroma
        || *plan != shape.plan || *hevc != shape.hevc || *sharp != shape.sharp {
        return None;
    }
    Some(ready)
}

/// Queue a job. A single-stream scanout encoder keeps one waiting picture, the latest: a new one
/// takes the place of the one before it, even while its frame is still on the GPU. Encoding the
/// older one first would hold the newest back for a whole encode, longer than its fence takes.
/// A frame that failed on the GPU replaces nothing.
fn queue_job(job: Job, pending: &mut std::collections::VecDeque<Job>, _latest: Option<([u32; 2], Shape)>) {
    #[cfg(any(makepad_os, test))]
    if let Some((size, shape)) = _latest {
        let waits = pending.back().is_some_and(|last| scanout_fence(last, size, shape).is_some());
        if waits && scanout_fence(&job, size, shape).is_some_and(|ready| !matches!(ready.poll(), Some(Err(_)))) {
            // The whole job goes, with its fence, timestamp and encoder hold.
            pending.pop_back();
        }
    }
    pending.push_back(job);
}

/// A tile's answer, kept until every tile of its picture is in: its Annex-B, whether it is a key
/// frame and when it was encoded.
type TileAnswer = (Vec<u8>, bool, u64);
/// The tiles of the pictures in flight, oldest first: each picture's tag, its tiles' answers and
/// the slowest tile's encode (µs).
type Gathering = std::collections::VecDeque<(PictureTag, Vec<Option<TileAnswer>>, u64)>;

/// The UI's still timer requests a single refinement. Keep that decision with
/// the picture through completion, even when another picture is in flight.
#[derive(Clone, Copy)]
struct PictureTag {
    frame: u32,
    built_ns: u64,
    refine: bool,
}

impl PictureTag {
    fn complete(self, stats: &EncodeStats, took_us: u64) {
        stats.pictures.fetch_add(1, Ordering::Relaxed);
        stats.rate.encoded.fetch_add(1, Ordering::Relaxed);
        stats.tile_us_sum.fetch_add(took_us, Ordering::Relaxed);
        stats.tile_pictures.fetch_add(1, Ordering::Relaxed);
        stats.last_frame.store(self.frame, Ordering::Relaxed);
        if self.refine {
            stats.refined.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A worker's answer: (stream, picture, encoded, key, the encode's own time (µs), Annex-B
/// or the failure).
type Done = (usize, PictureTag, u64, bool, u64, Result<Vec<u8>, String>);

/// Sends a worker's answer to the viewers. Pictures are numbered on the wire as they go out
/// (`wire` holds the next number), so an engine that had nothing new (an empty answer for a
/// whole picture) leaves no gap a viewer takes for a lost picture. The submission number stays
/// the encoder's own: the stream's timestamps and the tiles a picture gathers.
fn send_answer(d: Done, list: &[Stream], codec: u8, tiles: bool, gathering: &mut Gathering, wire: &Cell<u32>, stats: &EncodeStats, send: &dyn Fn(u32, bool, proto::Video)) -> Result<(), String> {
    let (i, tag, encoded_ns, key, took_us, out) = d;
    let data = out.map_err(|e| format!("desk link stream: picture {}: {e}; the encoders are opened again", tag.frame))?;
    if data.is_empty() && !tiles {
        return Ok(());
    }
    stats.encode_us_max.fetch_max(encoded_ns.saturating_sub(tag.built_ns) / 1000, Ordering::Relaxed);
    let next = || {
        let frame = wire.get();
        wire.set(frame.wrapping_add(1));
        frame
    };
    let parts = if tiles { list.len() } else { 1 };
    let video = |frame, part: usize, key, built_ns, encoded_ns, data: &[u8]| {
        proto::encode_video(frame, key, built_ns, encoded_ns, 0, (part as u8, parts as u8, list[part].x0, list[part].y0), codec, data)
    };
    if !tiles {
        let frame = next();
        send(frame, key, video(frame, i, key, tag.built_ns, encoded_ns, &data));
        PictureTag { frame, ..tag }.complete(stats, took_us);
        return Ok(());
    }
    // Each engine encodes in order: the oldest picture completes first.
    let Some((_, answers, slowest)) = gathering.iter_mut().find(|(t, ..)| t.frame == tag.frame) else { return Ok(()) };
    answers[i] = Some((data, key, encoded_ns));
    *slowest = (*slowest).max(took_us);
    while gathering.front().is_some_and(|(_, answers, _)| answers.iter().all(Option::is_some)) {
        let (done, answers, slowest) = gathering.pop_front().unwrap();
        let frame = next();
        let all_key = answers.iter().flatten().all(|answer| answer.1);
        let videos = answers.into_iter().flatten().enumerate()
            .map(|(part, (data, key, encoded_ns))| video(frame, part, key, done.built_ns, encoded_ns, &data));
        send(frame, all_key, proto::Video::join(videos));
        PictureTag { frame, ..done }.complete(stats, slowest);
    }
    Ok(())
}

/// `total` kbit/s for a stream of `share` of the picture.
fn share_kbps(total: u32, share: f64) -> u32 {
    if total == 0 { 0 } else { ((total as f64 * share) as u32).max(1) }
}

/// The streams for `size` with `split` on this machine's engines: each a worker thread owning
/// its encoder. Bands are whole macroblock rows except the last, so they cover the picture's rows
/// exactly once (pixel-exact seams).
fn open_streams(size: [u32; 2], fps: u32, kbps: u32, shape: Shape, done: &Sender<LoopMsg>, stats: Arc<EncodeStats>, _surface: &SurfaceHandle) -> Result<(Streams, bool), String> {
    let Shape { split, full_chroma, plan, hevc, sharp, .. } = shape;
    let engines = VideoStreamEncoder::caps().engines.max(1);
    // tiles: one stream per tile, the engines in turn; whole pictures interleaved over the
    // engines, or one stream
    let tiles = plan.tiles() > 1;
    let n = if tiles { plan.tiles() } else if split == Split::Interleave && size[1] >= 64 { engines } else { 1 } as usize;
    let cols = TilePlan::columns(size[0], plan.cols);
    let rows = TilePlan::bands(size[1], plan.rows);
    let mut list = Vec::with_capacity(n);
    let mut specs = Vec::with_capacity(n);
    for i in 0..n {
        let ((x0, w), (y0, h)) = if tiles { (cols[i % cols.len()], rows[i / cols.len()]) } else { ((0, size[0]), (0, size[1])) };
        // an interleaved stream carries every n-th picture
        let stream_fps = if tiles { fps } else { (fps / n as u32).max(1) };
        // the whole stream's rate by area: a tile its own share, interleaved streams each the
        // whole rate at their share of the pictures
        let share = if tiles { (w as f64 * h as f64) / (size[0] as f64 * size[1] as f64).max(1.0) } else { 1.0 / n as f64 };
        let codec = if hevc { StreamVideoCodec::Hevc } else { StreamVideoCodec::H264 };
        let options = VideoStreamEncoderOptions { codec, width: w, height: h, fps: stream_fps, bitrate_kbps: share_kbps(kbps, share), keyint: 0, low_latency: true, full_chroma, constrained_baseline: false };
        let tile = StreamTile { engine: i as u32 % engines, x0, y0, source_height: size[1] };
        specs.push(TileSpec { options, tile, tuning: StreamTuning { sharp, ..StreamTuning::default() } });
        list.push(Stream { share, x0, y0 });
    }
    let done = done.clone();
    let sink: TileSink<PictureTag> = Arc::new(move |d: TileDone<PictureTag>| {
        // The tile workers spawn in `makepad_desk_link` and first run code of this file here.
        prioritize_stream_worker_once();
        let took_us = d.push().as_micros() as u64;
        let key = d.packets.as_ref().ok().and_then(|p| p.first()).is_some_and(|p| p.is_key);
        // A whole scanout normally arrives in one packet. Keep its allocation.
        let out = d.packets.map(|packets| {
            let mut packets = packets.into_iter();
            let mut data = packets.next().map(|p| p.data).unwrap_or_default();
            for packet in packets {
                data.extend_from_slice(&packet.data);
            }
            data
        });
        if cfg!(makepad_os) && !tiles && out.as_ref().is_ok_and(|data| !data.is_empty()) {
            stats.scanout_sample(d.tag.built_ns, d.pushed_ns, took_us, d.encode_us);
        }
        let _ = done.send(LoopMsg::Done((d.tile, d.tag, d.encoded_ns, key, took_us, out)));
    });
    #[cfg(makepad_os)]
    if !tiles && n == 1 {
        if let Some((encoder, mut completions)) = SurfacePipeline::<ScanoutFrame>::open(&specs[0].options, _surface).map_err(|e| e.to_string())? {
            super::note(&format!("desk link stream 1/1: {} (pipelined)", encoder.description()));
            // The encoder loop can submit the next scanout immediately. This
            // worker delivers the last picture even if the desktop goes quiet.
            std::thread::Builder::new().name("desk-link-finish".into()).spawn(move || {
                prioritize_stream_worker();
                while let Some((frame, packets)) = completions.finish() {
                    let encoded_ns = makepad_hal::clock_ns();
                    drop(frame.held);
                    let encode_us = (encoded_ns.saturating_sub(frame.pushed_ns) / 1000).min(u64::from(u32::MAX)) as u32;
                    sink(TileDone {
                        tile: 0, tag: frame.tag, key: frame.key, pushed_ns: frame.pushed_ns,
                        encoded_ns, encode_us, packets: packets.map_err(|e| e.to_string()),
                    });
                }
            }).map_err(|e| e.to_string())?;
            return Ok((Streams { list, workers: Workers::Scanout(Box::new(encoder)) }, false));
        }
    }
    let workers = TileEncoders::open("desk-link-encode", specs, sink)?;
    for i in 0..n {
        let (tile, [w, h]) = workers.tile(i);
        let where_ = if n == 1 { String::new() } else if tiles { format!(" (tile {},{} {w}x{h} of {}x{}, engine {})", tile.x0, tile.y0, plan.cols, plan.rows, tile.engine) } else { " (interleaved)".into() };
        super::note(&format!("desk link stream {}/{n}{where_}: {}", i + 1, workers.description(i)));
    }
    Ok((Streams { list, workers: Workers::Tiles(workers) }, tiles))
}

fn run(rx: Receiver<LoopMsg>, done_tx: Sender<LoopMsg>, subscribers: Subscribers, wake: Arc<dyn Fn() + Send + Sync>, stats: Arc<EncodeStats>) {
    prioritize_stream_worker();
    // the streams, for (size, split); dropping them ends their workers
    let mut streams: Option<(Streams, [u32; 2], Shape, bool)> = None;
    // the picture one whole-picture stream takes: a later one replaces it in the queue
    let latest = |streams: &Option<(Streams, [u32; 2], Shape, bool)>| {
        streams.as_ref().filter(|(open, _, _, tiles)| !tiles && open.list.len() == 1).map(|(_, size, shape, _)| (*size, *shape))
    };
    let mut pending_jobs: std::collections::VecDeque<Job> = std::collections::VecDeque::new();
    let mut in_flight = 0usize;
    // the tiles of the pictures being encoded (at most two): each picture's frame and parts
    let mut gathering: Gathering = std::collections::VecDeque::new();
    let mut frame: u32 = 0;
    let mut force_idr = true;
    // interleaved streams each need a key frame: the next this many pictures are key frames
    let mut keys_left = 0usize;
    let mut failed = false;
    // the last failure noted and when: the same one again is noted at most every 10 s
    let mut last_failure: Option<(String, Instant)> = None;
    let mut fail = |text: String| {
        if last_failure.as_ref().is_none_or(|(t, at)| *t != text || at.elapsed() > Duration::from_secs(10)) {
            super::note(&text);
            last_failure = Some((text, Instant::now()));
        }
    };
    let send = |frame: u32, key: bool, picture: proto::Video| {
        if send_picture(&subscribers.lock().unwrap(), frame, key, picture) {
            stats.rate.queued.fetch_add(1, Ordering::Relaxed);
        }
    };
    // The next picture's number on the wire.
    let wire = Cell::new(0u32);
    let take = |d: Done, streams: &Option<(Streams, [u32; 2], Shape, bool)>, gathering: &mut Gathering, failed: &mut bool, fail: &mut dyn FnMut(String)| {
        let Some((Streams { list, .. }, _, shape, tiles)) = streams else { return };
        let codec = if shape.hevc { proto::pref::HEVC } else { proto::pref::H264 };
        if let Err(e) = send_answer(d, list, codec, *tiles, gathering, &wire, &stats, &send) {
            fail(e);
            *failed = true;
        }
    };
    let drain_until = |limit: usize,
                       in_flight: &mut usize,
                       pending_jobs: &mut std::collections::VecDeque<Job>,
                       streams: &Option<(Streams, [u32; 2], Shape, bool)>,
                       gathering: &mut Gathering,
                       failed: &mut bool,
                       fail: &mut dyn FnMut(String)|
     -> bool {
        while *in_flight > limit {
            match rx.recv() {
                Ok(LoopMsg::Done(d)) => {
                    *in_flight -= 1;
                    take(d, streams, gathering, failed, fail);
                }
                Ok(LoopMsg::Job(j)) => queue_job(j, pending_jobs, latest(streams)),
                Ok(LoopMsg::Stop) | Err(_) => return false,
            }
        }
        true
    };
    let drain_ready = |in_flight: &mut usize,
                       pending_jobs: &mut std::collections::VecDeque<Job>,
                       streams: &Option<(Streams, [u32; 2], Shape, bool)>,
                       gathering: &mut Gathering,
                       failed: &mut bool,
                       fail: &mut dyn FnMut(String)|
     -> bool {
        while let Ok(msg) = rx.try_recv() {
            match msg {
                LoopMsg::Done(d) => {
                    *in_flight -= 1;
                    take(d, streams, gathering, failed, fail);
                }
                LoopMsg::Job(j) => queue_job(j, pending_jobs, latest(streams)),
                LoopMsg::Stop => return false,
            }
        }
        true
    };
    loop {
        if !drain_ready(&mut in_flight, &mut pending_jobs, &streams, &mut gathering, &mut failed, &mut fail) {
            return;
        }
        let job = if let Some(job) = pending_jobs.pop_front() {
            job
        } else {
            #[cfg(makepad_os)]
            let msg = if in_flight == 0 && streams.as_ref().is_some_and(|(open, ..)| open.workers.is_pipelined()) {
                match rx.recv_timeout(Duration::from_secs(60)) {
                    Ok(msg) => Some(msg),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        // Release the host's video hint even if a viewer stays connected.
                        streams = None;
                        force_idr = true;
                        continue;
                    }
                }
            } else { rx.recv().ok() };
            #[cfg(not(makepad_os))]
            let msg = rx.recv().ok();
            match msg {
                Some(LoopMsg::Job(job)) => job,
                Some(LoopMsg::Done(d)) => {
                    in_flight -= 1;
                    take(d, &streams, &mut gathering, &mut failed, &mut fail);
                    continue;
                }
                Some(LoopMsg::Stop) | None => return,
            }
        };
        // A single scanout worker may spend a full encode on the previous picture. This one
        // waits in the queue meanwhile, where a later one replaces it.
        #[cfg(any(makepad_os, test))]
        let job = match &streams {
            Some((open, size, shape, false)) if open.list.len() == 1 && scanout_fence(&job, *size, *shape).is_some() => {
                pending_jobs.push_front(job);
                if !drain_until(open.workers.previous_pictures(), &mut in_flight, &mut pending_jobs, &streams, &mut gathering, &mut failed, &mut fail)
                    || !drain_ready(&mut in_flight, &mut pending_jobs, &streams, &mut gathering, &mut failed, &mut fail) {
                    return;
                }
                pending_jobs.pop_front().unwrap()
            }
            _ => job,
        };
        match job {
            // A key request only affects the next submission. Both slots can stay busy.
            Job::Keyframe => force_idr = true,
            Job::Reset => {
                if !drain_until(0, &mut in_flight, &mut pending_jobs, &streams, &mut gathering, &mut failed, &mut fail) {
                    return;
                }
                streams = None;
                force_idr = true;
            }
            Job::Picture { surface, held, size, ready, built_ns, fps, kbps, split, full_chroma, refine, plan, hevc, sharp } => {
                let shape = Shape { split, full_chroma, fps, plan, hevc, sharp };
                let held: Arc<dyn Send + Sync> = Arc::new(held);
                if std::mem::take(&mut failed) {
                    // a failed or device-replaced encoder is opened again (its next picture a key frame)
                    if !drain_until(0, &mut in_flight, &mut pending_jobs, &streams, &mut gathering, &mut failed, &mut fail) {
                        return;
                    }
                    failed = false;
                    streams = None;
                    force_idr = true;
                    wake();
                }
                if streams.as_ref().is_none_or(|(open, s, sp, _)| *s != size || *sp != shape || !open.workers.accepts(&surface)) {
                    if !drain_until(0, &mut in_flight, &mut pending_jobs, &streams, &mut gathering, &mut failed, &mut fail) {
                        return;
                    }
                    streams = None;
                    match open_streams(size, fps, kbps, shape, &done_tx, stats.clone(), &surface) {
                        Ok((list, tiles)) => {
                            gathering.clear();
                            streams = Some((list, size, shape, tiles));
                            force_idr = true;
                        }
                        Err(e) => {
                            fail(format!("desk link stream: {e}"));
                            wake();
                            continue;
                        }
                    }
                }
                // NVENC takes the frame's fence along. The Apple encoder reads the last scanout AGX
                // presented, which is this picture only once its frame is over. A late frame is
                // left out and keeps the key request.
                #[cfg(makepad_os)]
                if cfg!(target_arch = "aarch64") && streams.as_ref().is_some_and(|(open, ..)| open.workers.is_pipelined()) {
                    match await_frame(&ready, FRAME_WAIT, || drain_ready(&mut in_flight, &mut pending_jobs, &streams, &mut gathering, &mut failed, &mut fail)) {
                        Some(true) => {}
                        Some(false) => continue,
                        None => return,
                    }
                }
                let (open, _, _, tiles) = streams.as_ref().unwrap();
                let n = open.list.len();
                let tiles = *tiles;
                if std::mem::take(&mut force_idr) {
                    keys_left = if tiles { 1 } else { n };
                }
                let key = keys_left > 0;
                keys_left = keys_left.saturating_sub(1);
                let refine = refine && !key;
                let tag = PictureTag { frame, built_ns, refine };
                if tiles {
                    // at most two pictures in flight: the oldest completes before a third starts
                    if !drain_until(n, &mut in_flight, &mut pending_jobs, &streams, &mut gathering, &mut failed, &mut fail) {
                        return;
                    }
                    // every engine on its tiles of this picture at once
                    gathering.push_back((tag, vec![None; n], 0));
                    let (Streams { list, workers }, ..) = streams.as_mut().unwrap();
                    for (i, s) in list.iter().enumerate() {
                        if !workers.push(i, TileWork { surface: surface.clone(), held: held.clone(), ready: ready.clone(), kbps: share_kbps(kbps, s.share), key, refine, pts_100ns: frame as i64, tag }) {
                            fail("desk link stream: tile worker exited".into());
                            return;
                        }
                        in_flight += 1;
                    }
                    if !drain_ready(&mut in_flight, &mut pending_jobs, &streams, &mut gathering, &mut failed, &mut fail) {
                        return;
                    }
                } else {
                    // The engines in turn, or both slots of a pipelined scanout.
                    if !drain_until(open.workers.previous_pictures(), &mut in_flight, &mut pending_jobs, &streams, &mut gathering, &mut failed, &mut fail) {
                        return;
                    }
                    #[cfg(makepad_os)]
                    if open.workers.is_pipelined() { stats.pipelined_submit(in_flight); }
                    let i = frame as usize % n;
                    let (Streams { list, workers }, ..) = streams.as_mut().unwrap();
                    if !workers.push(i, TileWork { surface, held, ready, kbps: share_kbps(kbps, list[i].share), key, refine, pts_100ns: frame as i64, tag }) {
                        fail("desk link stream: encoder worker exited".into());
                        return;
                    }
                    in_flight += 1;
                    // answers that came meanwhile go out at once
                    if !drain_ready(&mut in_flight, &mut pending_jobs, &streams, &mut gathering, &mut failed, &mut fail) {
                        return;
                    }
                }
                frame = frame.wrapping_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::makepad_platform::video_file::{CompletionSource, SourceAnswer};
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn scanout_means_separate_worker_queue_gpu_wait_and_hardware_call() {
        let stats = EncodeStats::default();
        assert!(stats.take_scanout_line().is_empty());
        stats.scanout_sample(1_000_000, 26_000_000, 15_000, 14_000);
        stats.scanout_sample(2_000_000, 15_000_000, 19_000, 15_000);
        assert_eq!(stats.take_scanout_line(), " · scanout frames 2 (mean queue 19.0 ms, fence ~2.5 ms, encode 14.5 ms)");
        assert!(stats.take_scanout_line().is_empty());
    }

    #[test]
    fn the_overlap_share_counts_pictures_submitted_beside_another() {
        let stats = EncodeStats::default();
        for in_flight in [0, 1, 1, 1] { stats.pipelined_submit(in_flight); }
        assert_eq!(stats.take_scanout_line(), " · overlap 75%");
        assert!(stats.take_scanout_line().is_empty());
    }

    /// The picture before must not wait in the queue while this one's frame is still drawn.
    #[test]
    fn a_frame_on_the_gpu_is_awaited_while_answers_go_out() {
        struct Later(AtomicUsize);
        impl CompletionSource for Later {
            fn poll(&self) -> Option<SourceAnswer> { (self.0.load(Ordering::Acquire) >= 3).then_some(Ok(None)) }
            fn wait(&self, _: Duration) -> Option<SourceAnswer> { self.poll() }
        }
        let frame = Arc::new(Later(AtomicUsize::new(0)));
        let ready = GpuCompletion::from_source(frame.clone());
        let meanwhile = || { frame.0.fetch_add(1, Ordering::AcqRel); true };
        assert_eq!(await_frame(&ready, FRAME_WAIT, meanwhile), Some(true));
        assert_eq!(frame.0.load(Ordering::Acquire), 3, "answers were taken until the frame was over");
        let never = || GpuCompletion::from_source(Arc::new(Fence(Mutex::new(None))));
        assert_eq!(await_frame(&never(), Duration::ZERO, || true), Some(false));
        assert_eq!(await_frame(&never(), FRAME_WAIT, || false), None, "the encoder was stopped");
        let failed = GpuCompletion::from_source(Arc::new(Fence(Mutex::new(Some(Err("GPU fault".into()))))));
        assert_eq!(await_frame(&failed, FRAME_WAIT, || true), Some(true), "the submission reports the failure");
    }

    #[test]
    fn picture_rates_divide_by_the_time_that_passed() {
        let rate = RateWindow::default();
        let count = |encoded, queued| {
            rate.encoded.store(encoded, Ordering::Relaxed);
            rate.queued.store(queued, Ordering::Relaxed);
        };
        count(9, 9);
        assert_eq!(rate.take_line(1_000), "", "no start to measure from");
        count(60, 45);
        assert_eq!(rate.take_line(1_000 + 1_250_000_000), " · encode_fps=48.0 send_fps=36.0");
        assert_eq!(rate.take_line(5_000_000_000), "", "nothing was encoded");
    }

    #[test]
    fn scanout_timing_never_waits_or_reports_negative_durations() {
        let stats = EncodeStats::default();
        let reading = stats.scanout.lock().unwrap();
        stats.scanout_sample(0, 1000, 1000, 1000);
        assert!(stats.take_scanout_line().is_empty());
        drop(reading);
        stats.scanout_sample(1000, 999, 3000, 3001);
        assert_eq!(stats.take_scanout_line(), " · scanout frames 1 (mean queue 0.0 ms, fence ~0.0 ms, encode 3.0 ms)");
    }

    #[test]
    fn a_refinement_is_only_counted_for_the_requested_picture() {
        let stats = EncodeStats::default();
        let still = PictureTag { frame: 1, built_ns: 1, refine: true };
        let moving = PictureTag { frame: 2, built_ns: 2, refine: false };
        still.complete(&stats, 10);
        moving.complete(&stats, 11);
        assert_eq!(stats.pictures.load(Ordering::Relaxed), 2);
        assert_eq!(stats.refined.load(Ordering::Relaxed), 1);
        assert_eq!(stats.last_frame.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn sessions_share_the_encoded_picture_and_disconnected_feeds_do_not_back_up() {
        let ((tx_a, rx_a), (tx_b, rx_b), (tx_c, rx_c)) = (channel(), channel(), channel());
        drop(rx_c);
        let viewers = [tx_a, tx_b, tx_c].map(|out| (out, Arc::new(Feed::new(false))));
        let video = proto::encode_video(1, true, 0, 0, 0, (0, 1, 0, 0), proto::pref::H264, &[1, 2, 3]);
        let original = video.tiles()[0].as_ptr();
        assert!(send_picture(&viewers, 1, true, video));
        assert!(!send_picture(&viewers[2..], 2, true, vec![1].into()), "its session is gone");
        for rx in [rx_a, rx_b] {
            let Ok(Out::Video(data)) = rx.try_recv() else { panic!("missing video") };
            assert_eq!(data.tiles()[0].as_ptr(), original);
        }
        assert_eq!(viewers[2].1.backlog.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_write_burst_that_drains_before_the_next_picture_keeps_both_viewers() {
        let (fast, slow) = (Arc::new(Feed::new(false)), Arc::new(Feed::new(false)));
        let ((tx_a, rx_a), (tx_b, rx_b)) = (channel(), channel());
        let viewers = [(tx_a, fast.clone()), (tx_b, slow.clone())];
        slow.wait_for_keyframe();
        // A large key frame is still being written as the next pictures arrive.
        // This happens twice in quick succession, inside the resync cooldown.
        let burst = server::BACKLOG + 1;
        for n in 0..2 {
            for i in 0..burst {
                send_picture(&viewers, (n * burst + i) as u32, i == 0, vec![i as u8].into());
                fast.backlog.store(0, Ordering::Release);
                assert!(!hold_capture([&*fast, &*slow]));
            }
            assert!(slow.behind() && !slow.skipping());
            slow.backlog.store(0, Ordering::Release);
        }
        send_picture(&viewers, (2 * burst) as u32, false, vec![1].into());
        assert_eq!(rx_a.try_iter().count(), 2 * burst + 1);
        assert_eq!(rx_b.try_iter().count(), 2 * burst + 1);
    }

    #[test]
    fn a_sustained_backlog_holds_a_lone_viewer_or_skips_until_a_keyframe() {
        let (fast, slow) = (Arc::new(Feed::new(false)), Arc::new(Feed::new(false)));
        let ((tx_a, rx_a), (tx_b, rx_b)) = (channel(), channel());
        let viewers = [(tx_a, fast.clone()), (tx_b, slow.clone())];
        slow.backlog.store(server::BACKLOG + 1, Ordering::Release);
        assert!(hold_capture([&*slow]));
        assert!(hold_capture([&*slow, &Feed::new(true)]));
        fast.backlog.store(server::BACKLOG + 1, Ordering::Release);
        assert!(hold_capture([&*fast, &*slow]));
        fast.backlog.store(0, Ordering::Release);
        assert!(!hold_capture([&*slow, &*fast]));
        send_picture(&viewers, 1, false, vec![1].into());
        assert!(slow.skipping() && !fast.skipping());
        slow.backlog.store(0, Ordering::Release);
        assert!(server::resync_due([&*fast, &*slow]));
        send_picture(&viewers, 2, false, vec![2].into());
        send_picture(&viewers, 3, true, vec![3].into());
        assert!(!slow.skipping());
        assert_eq!(rx_a.try_iter().count(), 3);
        assert!(matches!(rx_b.try_recv(), Ok(Out::Video(data)) if &*data.tiles()[0] == [3]));
        assert!(rx_b.try_recv().is_err());
    }

    #[test]
    fn an_empty_answer_leaves_no_gap_in_the_pictures_on_the_wire() {
        let stats = EncodeStats::default();
        let sent = std::cell::RefCell::new(Vec::new());
        let send = |frame: u32, key: bool, picture: proto::Video| {
            let numbers = picture.tiles().iter().map(|tile| u32::from_le_bytes(tile[5..9].try_into().unwrap())).collect::<Vec<_>>();
            sent.borrow_mut().push((frame, key, numbers));
        };
        let tag = |frame| PictureTag { frame, built_ns: 1, refine: false };
        let answer = |tile, frame, key, data: &[u8]| -> Done { (tile, tag(frame), 2, key, 3, Ok(data.to_vec())) };
        let wire = Cell::new(1095);
        let mut gathering = Gathering::new();
        // The engine was still busy with the last scanout: the second submission's answer is empty.
        let whole = [Stream { share: 1.0, x0: 0, y0: 0 }];
        for (frame, data) in [(1095, &[1][..]), (1096, &[][..]), (1097, &[2][..])] {
            send_answer(answer(0, frame, false, data), &whole, proto::pref::H264, false, &mut gathering, &wire, &stats, &send).unwrap();
        }
        assert_eq!(*sent.borrow(), [(1095, false, vec![1095]), (1096, false, vec![1096])]);
        assert_eq!(stats.last_frame.load(Ordering::Relaxed), 1096);
        // Tiled pictures go out whole and in order, numbered on from there.
        let halves = [Stream { share: 0.5, x0: 0, y0: 0 }, Stream { share: 0.5, x0: 320, y0: 0 }];
        gathering.extend([1098, 1099].map(|frame| (tag(frame), vec![None; 2], 0)));
        for (tile, frame) in [(0, 1098), (0, 1099), (1, 1098), (1, 1099)] {
            send_answer(answer(tile, frame, true, &[9]), &halves, proto::pref::H264, true, &mut gathering, &wire, &stats, &send).unwrap();
        }
        assert_eq!(sent.borrow()[2..], [(1097, true, vec![1097, 1097]), (1098, true, vec![1098, 1098])]);
        assert!(gathering.is_empty());
        assert_eq!(wire.get(), 1099);
    }

    const SIZE: [u32; 2] = [640, 480];
    const SHAPE: Shape = Shape {
        split: Split::Tiles, full_chroma: false, fps: 120, plan: TilePlan::WHOLE, hevc: true, sharp: true,
    };

    fn picture(at: u64, holds: &Arc<AtomicUsize>) -> Job {
        Job::Picture {
            surface: SurfaceHandle::new(0, SurfaceKind::DirectScanout, SIZE, SurfaceFormat::Bgra8),
            held: InFlight::new(holds), size: SIZE, ready: GpuCompletion::done(), built_ns: at,
            fps: SHAPE.fps, kbps: 1000 + at as u32, split: SHAPE.split, full_chroma: SHAPE.full_chroma,
            refine: false, plan: SHAPE.plan, hevc: SHAPE.hevc, sharp: SHAPE.sharp,
        }
    }

    struct Fence(Mutex<Option<SourceAnswer>>);
    impl CompletionSource for Fence {
        fn poll(&self) -> Option<SourceAnswer> { self.0.lock().unwrap().take() }
        fn wait(&self, _: Duration) -> Option<SourceAnswer> { self.poll() }
    }

    fn fenced(at: u64, holds: &Arc<AtomicUsize>, fence: Option<SourceAnswer>) -> Job {
        let mut job = picture(at, holds);
        if let Job::Picture { ready, .. } = &mut job { *ready = GpuCompletion::from_source(Arc::new(Fence(Mutex::new(fence)))); }
        job
    }

    const LATEST: Option<([u32; 2], Shape)> = Some((SIZE, SHAPE));

    /// One picture encoding, one waiting, whatever comes meanwhile: the waiting one is always the
    /// newest, with its own fence, rate and timestamp, and the capture never waits for a place.
    #[test]
    fn a_busy_encoder_keeps_only_the_latest_scanout_waiting() {
        let holds = Arc::new(AtomicUsize::new(0));
        let _encoding = picture(0, &holds);
        let mut pending = VecDeque::new();
        for at in 1..20 {
            // the newest frame is still on the GPU, or done
            let job = if at % 2 == 0 { picture(at, &holds) } else { fenced(at, &holds, None) };
            queue_job(job, &mut pending, LATEST);
            assert_eq!(pending.len(), 1);
            assert!(matches!(&pending[0], Job::Picture { built_ns, kbps, .. } if *built_ns == at && *kbps == 1000 + at as u32));
            assert_eq!(holds.load(Ordering::Acquire), 2, "the superseded picture's hold is released at once");
        }
        assert!(scanout_fence(&pending[0], SIZE, SHAPE).unwrap().poll().is_none());
    }

    #[test]
    fn a_failed_frame_replaces_no_waiting_scanout_and_tiles_keep_every_picture() {
        let holds = Arc::new(AtomicUsize::new(0));
        let mut pending = VecDeque::from([picture(1, &holds)]);
        queue_job(fenced(2, &holds, Some(Err("GPU fault".into()))), &mut pending, LATEST);
        assert_eq!(pending.len(), 2);
        queue_job(picture(3, &holds), &mut pending, None);
        assert_eq!(pending.len(), 3);
    }

    #[test]
    fn scanout_replacement_stops_at_controls_refinement_and_stream_changes() {
        let holds = Arc::new(AtomicUsize::new(0));
        let mut barriers = [Job::Keyframe, Job::Reset, picture(2, &holds), picture(2, &holds),
            picture(2, &holds), picture(2, &holds), picture(2, &holds), picture(2, &holds)];
        if let Job::Picture { refine, .. } = &mut barriers[2] { *refine = true; }
        if let Job::Picture { surface, .. } = &mut barriers[3] { surface.kind = SurfaceKind::IoSurface; }
        if let Job::Picture { surface, .. } = &mut barriers[4] { surface.id = 1; }
        if let Job::Picture { fps, .. } = &mut barriers[5] { *fps = 60; }
        if let Job::Picture { plan, .. } = &mut barriers[6] { plan.rows = 2; }
        // a resized desktop: the old size's last picture is never encoded as the new one's
        if let Job::Picture { surface, size, .. } = &mut barriers[7] { (surface.size, *size) = ([2560, 1440], [2560, 1440]); }
        for barrier in barriers {
            let mut pending = VecDeque::from([picture(1, &holds)]);
            queue_job(barrier, &mut pending, LATEST);
            queue_job(picture(3, &holds), &mut pending, LATEST);
            assert_eq!(pending.len(), 3);
            assert!(matches!(pending[0], Job::Picture { built_ns: 1, .. }));
        }
    }
}
