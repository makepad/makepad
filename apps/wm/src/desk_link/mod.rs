//! Desk Link: the WM's remote desktop. A viewer (apps/apps/desklink) on the LAN sees one screen of
//! this desktop as H.264 from the GPU's hardware encoder and drives it with its keyboard, mouse,
//! wheel and gamepads, which arrive here as local devices. Off unless its settings enable it
//! (`settings`); fleet credentials and TLS always (`server`). The cursor goes separately so
//! it never waits for video. On MakepadOS direct scanout also includes the software cursor.
//! The wire format: `libs/desk_link`, documented in apps/apps/desklink/PROTOCOL.md.

pub mod capture;
#[cfg(not(target_arch = "wasm32"))]
pub mod encode;
#[cfg(all(target_os = "linux", not(makepad_os)))]
pub mod inject;
pub mod settings;

/// A Desk Link event: on the WM's log and in `~/.makepad/wm/desk-link.log` (the WM's own
/// output is not always readable where it runs as the desktop).
pub fn note(text: &str) {
    makepad_widgets::log!("wm: {text}");
    #[cfg(not(target_arch = "wasm32"))]
    file_log::send(text);
}

#[cfg(not(target_arch = "wasm32"))]
mod file_log {
    use makepad_widgets::makepad_platform::thread::ThreadOptions;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::{mpsc, RwLock};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    // The UI, encoder and sessions all log. Only startup and shutdown replace
    // the sender. A slow disk can miss file entries, never the console copy.
    const QUEUE: usize = super::settings::MAX_FPS as usize;
    // MakepadOS stores a file whole at every close, so an append costs the file's length: lines
    // gather for a while there, and a long log goes on in a new file (the last one is kept).
    const GATHER: Duration = if cfg!(makepad_os) { Duration::from_secs(10) } else { Duration::ZERO };
    const LONGEST: u64 = if cfg!(makepad_os) { 256 << 10 } else { u64::MAX };
    static LOG: RwLock<Option<mpsc::SyncSender<String>>> = RwLock::new(None);
    static MISSED: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn send(text: &str) {
        let Some(tx) = LOG.try_read().ok().and_then(|log| log.as_ref().cloned()) else { return };
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        if tx.try_send(format!("{secs:.3} {text}\n")).is_err() {
            MISSED.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn start(cx: &makepad_widgets::Cx) {
        // One second of the dump viewer's per-picture diagnostics at full rate.
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let options = ThreadOptions { name: Some("desk-link-log".into()), ..Default::default() };
        match cx.thread_spawner().spawn_worker(options, move || write(rx)) {
            Ok(worker) => {
                worker.detach();
                *LOG.write().unwrap() = Some(tx);
            }
            Err(e) => makepad_widgets::log!("wm: cannot start desk link file log: {e}"),
        }
    }

    pub(super) fn stop() {
        *LOG.write().unwrap() = None;
    }

    fn write(rx: mpsc::Receiver<String>) {
        append(rx, &crate::theme::makepad_home().join("wm/desk-link.log"), GATHER, LONGEST);
    }

    pub(super) fn last(path: &Path) -> PathBuf {
        path.with_extension("last.log")
    }

    /// Appends the lines until the senders are gone and returns how many appends that took.
    pub(super) fn append(rx: mpsc::Receiver<String>, path: &Path, gather: Duration, longest: u64) -> usize {
        let mut failed = false;
        let mut appends = 0;
        while let Ok(mut lines) = rx.recv() {
            let until = Instant::now() + gather;
            while lines.len() < 64 << 10 {
                let Ok(line) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) else { break };
                lines.push_str(&line);
            }
            let missed = MISSED.swap(0, Ordering::Relaxed);
            if missed != 0 {
                makepad_widgets::log!("wm: desk link file log behind, {missed} entries on console only");
            }
            if std::fs::metadata(path).is_ok_and(|m| m.len() > longest) {
                let _ = std::fs::rename(path, last(path));
            }
            appends += 1;
            let result = std::fs::OpenOptions::new().create(true).append(true).open(path)
                .and_then(|mut file| file.write_all(lines.as_bytes()));
            if let Err(e) = result {
                if !failed {
                    makepad_widgets::log!("wm: cannot write desk link file log: {e}");
                }
                failed = true;
            } else {
                failed = false;
            }
        }
        appends
    }
}

#[cfg(all(test, not(all(target_arch = "wasm32", target_feature = "atomics"))))]
#[path = "../../../../platform/src/test_alloc.rs"]
mod test_alloc;

#[cfg(test)]
mod file_log_tests {
    use super::file_log::{append, last};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn a_stream_of_lines_costs_few_appends_and_a_long_log_goes_on_in_a_new_file() {
        let dir = std::env::temp_dir().join(format!("mk-desk-link-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = &dir.join("desk-link.log");
        let run = |lines: std::ops::Range<u32>, longest| {
            let (tx, rx) = mpsc::sync_channel(8);
            let sender = std::thread::spawn(move || for i in lines {
                tx.send(format!("{i}\n")).unwrap();
                std::thread::sleep(Duration::from_millis(1));
            });
            let appends = append(rx, path, Duration::from_secs(5), longest);
            sender.join().unwrap();
            appends
        };
        let text = |lines: std::ops::Range<u32>| lines.map(|i| format!("{i}\n")).collect::<String>();
        // The senders' end cuts the wait short and loses nothing.
        assert_eq!(run(0..60, 100), 1);
        assert_eq!(std::fs::read_to_string(path).unwrap(), text(0..60));
        assert_eq!(run(60..90, 100), 1);
        assert_eq!(std::fs::read_to_string(last(path)).unwrap(), text(0..60));
        assert_eq!(std::fs::read_to_string(path).unwrap(), text(60..90));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

pub fn script_mod(vm: &mut makepad_widgets::ScriptVm) {
    capture::script_mod(vm);
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::DeskLink;

/// `limit::*` in words (the logs).
pub fn limit_name(limit: u8) -> &'static str {
    use makepad_desk_link::limit;
    match limit {
        limit::START => "start",
        limit::CLEAN => "clean",
        limit::LINK => "link-bound",
        limit::ENCODER => "encoder-bound",
        limit::CAP => "capped",
        limit::FIXED => "fixed",
        _ => "?",
    }
}

/// The deciding viewer's (the last connection's) picture area (device pixels), its display refresh (mHz) and scale
/// (hundredths): what a desktop that follows its viewer (a virtual display) takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewerWindow {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub scale: u32,
}

/// Someone viewing this desktop, for the bar's Desk Link item and its panel (the row Desk Host's
/// tray dropdown shows too).
pub use makepad_desk_link_panel::ViewerRow as DeskLinkViewer;

#[cfg(target_arch = "wasm32")]
#[derive(Default)]
pub struct DeskLink;
#[cfg(target_arch = "wasm32")]
impl DeskLink {
    pub fn handle_event(&mut self, _cx: &mut makepad_widgets::Cx, _event: &makepad_widgets::Event) {}
    pub fn clipboard_changed(&mut self, _text: &str) {}
    pub fn viewers(&self) -> Vec<DeskLinkViewer> {
        Vec::new()
    }
    pub fn generation(&self) -> u32 {
        0
    }
    pub fn disconnect(&mut self, _session: u32) {}
    pub fn take_viewer_window(&mut self) -> Option<ViewerWindow> {
        None
    }
    pub fn pointer_lock_changed(&mut self, _locked: bool) {}
    pub fn take_pointer_release(&mut self) -> bool {
        false
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use crate::wayland_host;
    use super::capture::{CaptureState, Want};
    use makepad_desk_link::server::{self, Control, Feed, Geometry, Input, Out, Server, ServerConfig, ToUi};
    use super::settings::{DeskLinkSettings, Split, DEFAULT_FPS};
    use crate::display_output::{self, DisplayOutputMode};
    use makepad_desk_link::{self as proto, ScreenInfo, ServerMsg};
    use super::encode::{hold_capture, EncodeStats, Encoder, Job, Subscribers, TilePlan};
    #[cfg(makepad_os)]
    use makepad_widgets::makepad_platform::video_file::SurfaceKind;
    use makepad_widgets::makepad_platform::video_file::{GpuCompletion, SurfaceFormat, SurfaceHandle};
    use makepad_widgets::makepad_platform::video_file::{EncoderCaps, StreamVideoCodec, VideoStreamEncoder};
    use makepad_desk_link::rate::effort;
    use makepad_hal::direct::LinuxDisplaySnapshot;
    use makepad_widgets::*;
    use std::cell::OnceCell;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    #[cfg(makepad_os)]
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;

    #[cfg(makepad_os)]
    extern "C" {
        fn mkp_input_inject(event_type: u16, code: u16, value: i32);
    }

    /// The desktop pixel of `extent` at a desktop-normalised coordinate (0..=65535 over it):
    /// the one the viewer pointed at, for every desktop up to the virtual display's largest.
    #[cfg(any(makepad_os, test))]
    fn pointer_px(at: u16, extent: u32) -> i32 {
        let extent = u64::from(extent.max(1));
        ((u64::from(at) * extent + 32767) / 65535).min(extent - 1) as i32
    }

    #[cfg(makepad_os)]
    struct MakepadOsInput {
        /// Width << 32 | height, one word: a move during a resize maps by one size or the other.
        desktop_px: Arc<AtomicU64>,
        /// The desktop's dpi factor (`f64` bits): its relative pointer counts device pixels.
        desktop_dpi: Arc<AtomicU64>,
        wheel: [i32; 2],
        /// Captured motion below a pixel, carried to the next.
        motion: (f64, f64),
    }

    #[cfg(makepad_os)]
    impl Input for MakepadOsInput {
        fn pointer(&mut self, x: u16, y: u16) {
            let desktop = self.desktop_px.load(Ordering::Relaxed);
            let (px, py) = (pointer_px(x, (desktop >> 32) as u32), pointer_px(y, desktop as u32));
            // SAFETY: host C-ABI symbol registered by `relax_host` on `cfg(makepad_os)`.
            unsafe {
                mkp_input_inject(3, 0, px); // EV_ABS, ABS_X
                mkp_input_inject(3, 1, py); // EV_ABS, ABS_Y
                mkp_input_inject(0, 0, 0);  // EV_SYN, SYN_REPORT
            }
        }

        fn pointer_delta(&mut self, dx: i32, dy: i32) {
            let dpi = f64::from_bits(self.desktop_dpi.load(Ordering::Relaxed));
            let (px, py) = proto::pointer_delta_counts(&mut self.motion, dx, dy, dpi);
            if px == 0 && py == 0 {
                return;
            }
            // SAFETY: host C-ABI symbol registered by `relax_host` on `cfg(makepad_os)`.
            unsafe {
                if px != 0 {
                    mkp_input_inject(2, 0, px); // EV_REL, REL_X
                }
                if py != 0 {
                    mkp_input_inject(2, 1, py); // EV_REL, REL_Y
                }
                mkp_input_inject(0, 0, 0);
            }
        }

        fn button(&mut self, down: bool, b: u8) {
            let code = 0x110u16
                + match b {
                    proto::button::LEFT => 0,
                    proto::button::RIGHT => 1,
                    proto::button::MIDDLE => 2,
                    _ => return,
                };
            // SAFETY: host C-ABI symbol registered by `relax_host` on `cfg(makepad_os)`.
            unsafe {
                mkp_input_inject(1, code, i32::from(down)); // EV_KEY
                mkp_input_inject(0, 0, 0);
            }
        }

        fn scroll(&mut self, dx: i32, dy: i32) {
            self.wheel[0] += dx;
            self.wheel[1] += dy;
            let nx = self.wheel[0] / 120;
            let ny = self.wheel[1] / 120;
            self.wheel[0] -= nx * 120;
            self.wheel[1] -= ny * 120;
            // SAFETY: host C-ABI symbol registered by `relax_host` on `cfg(makepad_os)`.
            unsafe {
                if nx != 0 {
                    mkp_input_inject(2, 6, nx); // EV_REL, REL_HWHEEL
                }
                if ny != 0 {
                    mkp_input_inject(2, 8, ny); // EV_REL, REL_WHEEL
                }
                if nx != 0 || ny != 0 {
                    mkp_input_inject(0, 0, 0);
                }
            }
        }

        fn key(&mut self, down: bool, keycode: u32) {
            let Some(code) = crate::wayland_view::evdev_of(makepad_widgets::KeyCode::from_index(keycode)) else {
                return;
            };
            // SAFETY: host C-ABI symbol registered by `relax_host` on `cfg(makepad_os)`.
            unsafe {
                mkp_input_inject(1, code, i32::from(down)); // EV_KEY
                mkp_input_inject(0, 0, 0);
            }
        }

        fn gamepad(&mut self, _slot: u8, _state: &proto::GamepadState) {}
        fn gamepad_gone(&mut self, _slot: u8) {}
    }

    /// How long the desktop holds still before its picture is sent again near lossless (s).
    const REFINE_AFTER: f64 = 0.12;


    struct Viewer {
        session: u32,
        name: String,
        /// The viewer's address (IP only) and since when it is here.
        peer: String,
        /// Its decoder takes 4:4:4.
        full_chroma: bool,
        /// Its display's refresh (Hz; 0 = not said yet).
        refresh_hz: u16,
        since: std::time::Instant,
        out: std::sync::mpsc::Sender<Out>,
        clipboard: proto::ClipboardPeer,
        clipboard_acks: ClipboardAcks,
        /// Its pictures: backlog, pause, whether it follows the stream (`server::Feed`).
        feed: Arc<Feed>,
        /// From its last `Stats`: pictures it was behind the last one sent, its decode and
        /// present time (µs).
        shown: Option<(u32, u32, u32)>,
        /// Its picture area: device pixels and scale (hundredths), from its `Window`.
        window: Option<(u32, u32, u16)>,
        /// `caps::VIEW_ONLY`: its window never decides the desktop's size.
        view_only: bool,
        /// Its decoder takes H.265.
        hevc: bool,
        /// Its `Encoding` choices.
        prefs: Prefs,
    }

    struct ClipboardRead {
        request: u64,
        bytes: usize,
        answered: bool,
    }

    /// Each session needs its acks in write order, even if reads finish out of order.
    #[derive(Default)]
    struct ClipboardAcks(VecDeque<ClipboardRead>);

    impl ClipboardAcks {
        fn asked(&mut self, request: u64, bytes: usize) {
            self.0.push_back(ClipboardRead { request, bytes, answered: false });
        }

        fn answered(&mut self, request: u64) -> impl Iterator<Item = usize> + '_ {
            if let Some(read) = self.0.iter_mut().find(|read| read.request == request) {
                read.answered = true;
            }
            let ready = self.0.iter().take_while(|read| read.answered).count();
            self.0.drain(..ready).map(|read| read.bytes)
        }
    }

    /// A viewer's `Encoding` (`proto::pref::*`; 0 = auto each).
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    struct Prefs {
        chroma: u8,
        codec: u8,
        preset: u8,
        mbps: u16,
        fps: u16,
    }

    /// How the stream is encoded for a size, and why (the viewers' stats line).
    #[derive(Clone, Debug, PartialEq)]
    struct Choice {
        hevc: bool,
        full_chroma: bool,
        sharp: bool,
        /// A band per engine (H.265; H.264 always spreads over the engines).
        spread: bool,
        why: String,
    }


    fn choose_hevc(preferred: u8, enabled: bool, viewers_hevc: bool, encoder_hevc: impl FnOnce() -> bool) -> (bool, Option<&'static str>) {
        if preferred == proto::pref::H264 {
            (false, None)
        } else if !enabled {
            (false, Some("H.264: the desktop's settings say codec = h264"))
        } else if !viewers_hevc {
            (false, Some("H.264: a viewer's decoder takes no H.265"))
        } else if !encoder_hevc() {
            (false, Some("H.264: this GPU's encoder has no H.265"))
        } else {
            (true, None)
        }
    }

    /// Queried on demand for the current GPU. Cache unsupported modes too.
    #[derive(Default)]
    struct EncoderLimits {
        caps: OnceCell<EncoderCaps>,
        h264: [OnceCell<Option<[u32; 2]>>; 2],
        hevc: [OnceCell<Option<[u32; 2]>>; 2],
    }

    impl EncoderLimits {
        fn caps(&self) -> EncoderCaps {
            *self.caps.get_or_init(VideoStreamEncoder::caps)
        }

        fn max_size(&self, codec: StreamVideoCodec, full_chroma: bool) -> Option<[u32; 2]> {
            let sizes = match codec {
                StreamVideoCodec::H264 => &self.h264,
                StreamVideoCodec::Hevc => &self.hevc,
                _ => return None,
            };
            *sizes[full_chroma as usize].get_or_init(|| VideoStreamEncoder::max_size(codec, full_chroma))
        }
    }

    /// The cursor's name in the wire's table (`proto::CURSOR_SHAPES`, which has more).
    fn cursor_name(cursor: MouseCursor) -> &'static str {
        match cursor {
            MouseCursor::Hidden => "Hidden",
            MouseCursor::Default => "Default",
            MouseCursor::Crosshair => "Crosshair",
            MouseCursor::Hand => "Hand",
            MouseCursor::Arrow => "Arrow",
            MouseCursor::Move => "Move",
            MouseCursor::Text => "Text",
            MouseCursor::Wait => "Wait",
            MouseCursor::Help => "Help",
            MouseCursor::NotAllowed => "NotAllowed",
            MouseCursor::Grab => "Grab",
            MouseCursor::Grabbing => "Grabbing",
            MouseCursor::NResize => "NResize",
            MouseCursor::NeResize => "NeResize",
            MouseCursor::EResize => "EResize",
            MouseCursor::SeResize => "SeResize",
            MouseCursor::SResize => "SResize",
            MouseCursor::SwResize => "SwResize",
            MouseCursor::WResize => "WResize",
            MouseCursor::NwResize => "NwResize",
            MouseCursor::NsResize => "NsResize",
            MouseCursor::NeswResize => "NeswResize",
            MouseCursor::EwResize => "EwResize",
            MouseCursor::NwseResize => "NwseResize",
            MouseCursor::ColResize => "ColResize",
            MouseCursor::RowResize => "RowResize",
        }
    }

    #[derive(Default)]
    pub struct DeskLink {
        settings: Option<DeskLinkSettings>,
        server: Option<Server>,
        geometry: Option<Geometry>,
        limits: EncoderLimits,
        signal: SignalToUI,
        viewers: Vec<Viewer>,
        subscribers: Subscribers,
        /// The encoder thread (started with the first picture).
        encoder: Option<Encoder>,
        /// The picture textures as the encoder's surfaces and the textures they are (the
        /// capture's two, drawn in turn).
        pictures: Vec<(SurfaceHandle, Texture)>,
        screen: usize,
        /// The picture texture is not exported yet: the frame clock that tries again.
        export_next: NextFrame,
        congested: bool,
        cursor: Option<(u16, u16, u8, bool)>,
        /// The streamed screen's rect (x, y, width, height), with the desktop size and the screen
        /// choice it was read for: a pointer move reads this, not the display inventory.
        /// `Event::LinuxDisplays` clears it.
        streamed_rect: Option<(([u32; 2], usize), [u32; 4])>,
        pointer: Vec2d,
        session_seq: u32,
        /// The dump viewer (the settings' `dump`): it leaves when its file is written.
        dump_gone: Option<Arc<AtomicBool>>,
        /// Frame clock for a held-back picture or a direct scanout cursor update.
        owed_next: NextFrame,
        /// Fires when the desktop held still after its last picture: the refinement.
        refine_timer: Timer,
        /// The last look of `refine_due` found pictures on their way.
        refine_waits: bool,
        /// The server did not start but a later try can work: when to try again, and whether
        /// the wait is logged.
        server_retry: Timer,
        server_waiting: bool,
        /// Bumped whenever a viewer comes, goes, pauses or resumes (the bar follows it).
        generation: u32,
        /// The pictures a second streamed now ([`Self::stream_fps`]).
        fps: u32,
        /// The per-second timeline in the log while a viewer watches: its clock, the encoder's
        /// and the sessions' counters, and the UI side's (frames drawn, pictures handed to the
        /// encoder, time spent congested).
        timeline: Timer,
        encode_stats: Arc<EncodeStats>,
        tl_frames: u64,
        tl_captured: u64,
        /// The last second had nothing (no frames, captures, pictures): its line was said once.
        tl_idle: bool,
        tl_congested_at: Option<f64>,
        tl_congested_s: f64,
        /// The deciding viewer's window as last handed out (`take_viewer_window`).
        viewer_window: Option<super::ViewerWindow>,
        /// Stream sizes whose 4:4:4 encode lost the GPU device: they stream 4:2:0 from then on
        /// (the same configuration again would only lose the new device too).
        lost_full_chroma: Vec<[u32; 2]>,
        /// The adaptive stream rate (`rate`), and the `Rate` last told the viewers.
        rate: makepad_desk_link::rate::RateControl,
        told_rate: Option<ServerMsg>,
        #[cfg(makepad_os)]
        desktop_px_shared: Option<Arc<AtomicU64>>,
        #[cfg(makepad_os)]
        desktop_dpi_shared: Option<Arc<AtomicU64>>,
        /// The desktop holds its pointer captured (a hosted app's pointer lock): viewers that
        /// share pointer capture are told, and drive it with relative motion.
        pointer_locked: bool,
        /// A viewer let go of the captured pointer (`Control::ReleasePointerLock`): the WM ends
        /// the capture (`take_pointer_release`).
        release_pointer: bool,
    }

    impl DeskLink {
        /// Who is connected now (the dump viewer, a dev tool, is not listed).
        pub fn viewers(&self) -> Vec<super::DeskLinkViewer> {
            // every viewer gets the one stream the viewers were told
            let stream = match &self.told_rate {
                Some(ServerMsg::Rate { fps, kbps, full_chroma, codec, streams, .. }) => makepad_desk_link_panel::stream_line(*codec == proto::pref::HEVC, *full_chroma, *fps as u32, *kbps, *streams as u32),
                _ => String::new(),
            };
            self.viewers
                .iter()
                .filter(|v| v.session != 0)
                .map(|v| super::DeskLinkViewer { session: v.session, name: v.name.clone(), peer: v.peer.clone(), paused: v.feed.paused.load(Ordering::Acquire), secs: v.since.elapsed().as_secs(), stream: stream.clone() })
                .collect()
        }

        /// Changes whenever [`Self::viewers`] would.
        pub fn generation(&self) -> u32 {
            self.generation
        }

        /// Ends a viewer's session from this desktop (the bar's panel): it is told why and
        /// closed; it leaves the list when the server reports it gone.
        /// The window the desktop follows when it changed since the last call: the last
        /// connection wins (`server::size_owner`): of the viewers that said their window size
        /// and are not view-only, the one that connected last; the others see the desktop
        /// scaled. When it leaves, the one before it decides again.
        pub fn take_viewer_window(&mut self) -> Option<super::ViewerWindow> {
            let owner = server::size_owner(self.viewers.iter().map(|v| (v.session, !v.view_only && v.window.is_some())))?;
            let v = self.viewers.iter().find(|v| v.session == owner)?;
            let (width, height, scale) = v.window?;
            let refresh_mhz = if v.refresh_hz == 0 { 0 } else { v.refresh_hz as u32 * 1000 };
            let window = super::ViewerWindow { width, height, refresh_mhz, scale: scale as u32 };
            if self.viewer_window == Some(window) {
                return None;
            }
            let was = self.viewer_window.map(|w| w.scale);
            super::note(&format!(
                "desk link: {} ({}) requests desktop geometry {width}x{height} at {:.2}x{}",
                v.name, v.peer, scale as f64 / 100.0,
                match was { Some(s) if s != window.scale => format!(" (scale was {:.2}x)", s as f64 / 100.0), _ => String::new() }
            ));
            self.viewer_window = Some(window);
            Some(window)
        }

        /// The desktop captured its pointer (a hosted app's pointer lock) or let it go: every
        /// viewer that shares pointer capture is told now, and one that connects while it is
        /// captured right after its Welcome.
        pub fn pointer_lock_changed(&mut self, locked: bool) {
            if self.pointer_locked == locked {
                return;
            }
            self.pointer_locked = locked;
            self.release_pointer &= locked;
            if self.viewers.iter().any(|v| v.session != 0) {
                super::note(&format!("desk link: the pointer is {}", if locked { "captured" } else { "free again" }));
            }
            for v in &self.viewers {
                let _ = v.out.send(Out::PointerLock(locked));
            }
        }

        /// Whether a viewer let go of the captured pointer since the last call: the WM ends the
        /// capture (its window lost the focus, it changed tab, or it left while aiming).
        pub fn take_pointer_release(&mut self) -> bool {
            std::mem::take(&mut self.release_pointer)
        }

        pub fn disconnect(&mut self, session: u32) {
            if let Some(v) = self.viewers.iter().find(|v| v.session == session) {
                super::note(&format!("desk link: disconnecting {} ({}) at the desktop", v.name, v.peer));
                let _ = v.out.send(Out::Close("disconnected at the desktop".into()));
            }
        }

        /// The WM's clipboard took a text: every viewer that has not got it gets it. An empty
        /// text (a client cleared its selection) goes nowhere: it would wipe a viewer's clipboard.
        pub fn clipboard_changed(&mut self, text: &str) {
            if text.is_empty() {
                return;
            }
            let mut sent = 0;
            for v in self.viewers.iter_mut().filter(|v| v.session != 0) {
                if v.clipboard.changed(text) && v.out.send(Out::Clipboard(text.to_string())).is_ok() {
                    sent += 1;
                }
            }
            if sent > 0 {
                super::note(&format!("desk link: clipboard of {} bytes to {sent} viewers", text.len()));
            }
        }

        fn local_hostname() -> String {
            for path in ["/etc/hostname", "/etc/fleet/hostname", "/secrets/fleet/hostname"] {
                if let Ok(text) = std::fs::read_to_string(path) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
            String::new()
        }

        /// One try at the server (the settings enabled it): at the start, and again every
        /// `LAN_RETRY` while a later try can work (the LAN address not up yet at a boot, the
        /// port still held, no fleet identity yet), as the hub does for its address.
        fn try_server(&mut self, cx: &mut Cx, settings: &DeskLinkSettings) {
            let signal = self.signal.clone();
            #[cfg(makepad_os)]
            let desktop_px_shared = self
                .desktop_px_shared
                .get_or_insert_with(|| Arc::new(AtomicU64::new(1920 << 32 | 1080)))
                .clone();
            #[cfg(makepad_os)]
            let desktop_dpi_shared = self.desktop_dpi_shared.get_or_insert_with(|| Arc::new(AtomicU64::new(1f64.to_bits()))).clone();
            let host = Self::local_hostname();
            let started = settings.listen_addr().map_err(|why| server::StartError { retry: false, why }).and_then(|addr| {
                Server::start(ServerConfig {
                    addr,
                    tls_name: format!("makepad desk link {host}"),
                    // a desktop that injects input can hand a hosted app's captured pointer to
                    // its viewer
                    desktop_caps: proto::desktop_caps::CLIPBOARD | if cfg!(any(target_os = "linux", makepad_os)) { proto::desktop_caps::POINTER_LOCK } else { 0 },
                    log: Arc::new(|t: &str| super::note(t)),
                    clock: makepad_hal::clock_ns,
                    input: Arc::new(move || -> Result<Box<dyn Input>, String> {
                        #[cfg(all(target_os = "linux", not(makepad_os)))]
                        return super::inject::Injector::new().map(|i| Box::new(i) as Box<dyn Input>).map_err(|e| format!("input unavailable on this host: /dev/uinput: {e} (it needs the uinput permission: group input, mode 0660)"));
                        #[cfg(makepad_os)]
                        return Ok(Box::new(MakepadOsInput { desktop_px: desktop_px_shared.clone(), desktop_dpi: desktop_dpi_shared.clone(), wheel: [0; 2], motion: (0.0, 0.0) }));
                        #[cfg(not(target_os = "linux"))]
                        return Err("input unavailable on this host: no input injection on this desktop".into());
                    }),
                }, Arc::new(move || signal.set()))
            });
            match started {
                Ok(server) => {
                    let waited = self.server_waiting;
                    self.server_waiting = false;
                    super::note(&format!("desk link listens on {} as {}{}", server.addr, server.name, if waited { " (after waiting)" } else { "" }));
                    self.geometry = None;
                    self.server = Some(server);
                }
                Err(e) if e.retry => {
                    if !std::mem::replace(&mut self.server_waiting, true) {
                        super::note(&format!("{}: looking again every {} s", e.why, crate::hub_link::LAN_RETRY.as_secs()));
                    }
                    self.server_retry = cx.start_timeout(crate::hub_link::LAN_RETRY.as_secs_f64());
                }
                Err(e) => super::note(&format!("{} (the settings need a change: not tried again)", e.why)),
            }
        }

        fn start(&mut self, cx: &mut Cx) {
            let settings = DeskLinkSettings::load();
            if settings.enabled || settings.dump.is_some() {
                super::file_log::start(cx);
            }
            if settings.enabled {
                self.try_server(cx, &settings);
            } else {
                super::note(&format!("desk link is off ({})", DeskLinkSettings::path().display()));
            }
            self.fps = settings.fps.unwrap_or(DEFAULT_FPS);
            cx.global::<CaptureState>().pace(self.fps, None);
            cx.global::<CaptureState>().signal = Some(self.signal.clone());
            let dump = settings.dump.clone();
            self.settings = Some(settings);
            if let Some(dump) = dump {
                self.start_dump(&dump);
            }
            let _ = cx;
        }

        /// The settings' `dump = <file>[,<pictures>]` (a check of the encoder without a viewer or
        /// the network): a local viewer that writes the stream's first pictures (default 600)
        /// to an Annex-B file, then leaves.
        fn start_dump(&mut self, spec: &str) {
            let (path, count) = match spec.split_once(',') {
                Some((p, n)) => (p.to_string(), n.parse::<u32>().unwrap_or(600)),
                None => (spec.to_string(), 600),
            };
            let (tx, rx) = std::sync::mpsc::channel::<Out>();
            let feed = Arc::new(Feed::new(false));
            let (feed2, signal) = (feed.clone(), self.signal.clone());
            let gone = Arc::new(AtomicBool::new(false));
            let gone2 = gone.clone();
            let spawned = std::thread::Builder::new().name("desk-link-dump".into()).spawn(move || {
                use std::io::Write;
                // stream 0 to `path`, stream N (a tile, or an interleaved stream) to `path.N`
                let mut files: Vec<Option<std::fs::File>> = Vec::new();
                let mut written = 0;
                while let Ok(out) = rx.recv() {
                    if let Out::Video(bytes) = out {
                        let mut inbox = proto::Inbox::default();
                        for tile in bytes.tiles() {
                            inbox.feed(tile);
                        }
                        while let Ok(Some((ty, payload))) = inbox.next() {
                            let Ok(ServerMsg::Video { data, frame, key, built_ns, encoded_ns, stream, parts, .. }) = ServerMsg::decode(ty, &payload) else { continue };
                            let s = stream as usize;
                            if files.len() <= s {
                                files.resize_with(s + 1, || None);
                            }
                            if files[s].is_none() {
                                let name = if s == 0 { path.clone() } else { format!("{path}.{s}") };
                                match std::fs::File::create(&name) {
                                    Ok(f) => files[s] = Some(f),
                                    Err(_) => {
                                        super::note(&format!("desk link dump: cannot create {name}"));
                                        continue;
                                    }
                                }
                            }
                            let _ = files[s].as_mut().unwrap().write_all(&data);
                            if parts <= 1 || stream + 1 == parts {
                                written += 1;
                            }
                            super::note(&format!("desk link dump: picture {frame} stream {stream}{} {} bytes, encode {:.2} ms", if key { " (key)" } else { "" }, data.len(), (encoded_ns.saturating_sub(built_ns)) as f64 / 1e6));
                        }
                        feed2.backlog.fetch_sub(1, Ordering::AcqRel);
                        if written >= count {
                            break;
                        }
                    }
                }
                super::note(&format!("desk link dump: {written} pictures in {path}"));
                gone2.store(true, Ordering::Release);
                signal.set();
            });
            if spawned.is_ok() {
                self.dump_gone = Some(gone);
                self.viewers.push(Viewer { session: 0, name: "dump".into(), peer: String::new(), full_chroma: true, refresh_hz: 0, since: std::time::Instant::now(), out: tx, clipboard: proto::ClipboardPeer::default(), clipboard_acks: ClipboardAcks::default(), feed, shown: None, window: None, view_only: false, hevc: true, prefs: Prefs::default() });
                self.sync_subscribers();
            }
        }

        /// The screens viewers may pick, in desktop pixels, and the default one.
        fn screens(&self, cx: &mut Cx) -> (Vec<ScreenInfo>, usize) {
            let desktop = cx.global::<CaptureState>().desktop_px;
            self.screens_in(&display_output::inventory(cx), desktop)
        }

        /// The desktop's screens (a mirror is one screen, however many monitors show it), or the
        /// whole desktop where no inventory names any.
        fn screens_in(&self, inventory: &LinuxDisplaySnapshot, desktop: [u32; 2]) -> (Vec<ScreenInfo>, usize) {
            let shown = || inventory.screens.iter().filter(|s| s.width > 0 && s.height > 0);
            let primary = shown().enumerate().filter(|(_, s)| s.primary).last().map_or(0, |(i, _)| i);
            let mut out: Vec<ScreenInfo> = shown().map(|s| ScreenInfo { name: s.name.clone(), x: s.x, y: s.y, width: s.width, height: s.height }).collect();
            if out.is_empty() {
                out.push(ScreenInfo { name: "desktop".into(), x: 0, y: 0, width: desktop[0], height: desktop[1] });
            }
            let wanted = self.settings.as_ref().map(|s| s.screen.as_str()).unwrap_or_default();
            let default = out.iter().position(|s| s.name == wanted).unwrap_or(primary);
            (out, default)
        }

        /// The streamed screen: the chosen one, or the first while the desktop does not have it
        /// (a second monitor was watched and the virtual display became the desktop).
        fn streamed<'a>(&self, screens: &'a [ScreenInfo]) -> Option<(usize, &'a ScreenInfo)> {
            screens.get(self.screen).map(|s| (self.screen, s)).or(screens.first().map(|s| (0, s)))
        }

        /// The pictures a second to stream: the settings' cap (`DeskLinkSettings::fps_cap`), the
        /// streamed screen's refresh, every watching viewer's display refresh and the deciding
        /// viewer's own cap (0: its display), whichever is lowest (an unknown refresh does not
        /// count).
        fn stream_fps(&self, output: Option<&DisplayOutputMode>) -> u32 {
            let asked = self.prefs().fps as u32;
            let screen = output.and_then(DisplayOutputMode::refresh).map(|hz| hz.round() as u32);
            let viewers = self.viewers.iter().filter(|v| !v.feed.paused.load(Ordering::Acquire)).map(|v| v.refresh_hz as u32);
            let cap = self.settings.as_ref().map_or(DEFAULT_FPS, |s| s.fps_cap(asked));
            viewers.chain([asked]).filter(|hz| *hz > 0).chain(screen).fold(cap, u32::min).max(1)
        }

        fn stream_size_of(s: &ScreenInfo) -> [u32; 2] {
            [s.width / 4 * 4, s.height / 2 * 2]
        }

        fn watching(&self) -> bool {
            self.viewers.iter().any(|v| !v.feed.paused.load(Ordering::Acquire))
        }

        /// The choices of the viewer whose `Encoding` decides the stream: of the watching viewers,
        /// the last connection (view-only ones last), as for the size.
        fn prefs(&self) -> Prefs {
            self.viewers.iter().filter(|v| !v.feed.paused.load(Ordering::Acquire)).max_by_key(|v| (!v.view_only, v.session)).map_or(Prefs::default(), |v| v.prefs)
        }

        /// Whether a `size` stream may be 4:4:4 for these choices, and why not.
        fn can_444(&self, size: [u32; 2], p: &Prefs) -> (bool, &'static str) {
            let watching = || self.viewers.iter().filter(|v| !v.feed.paused.load(Ordering::Acquire));
            if p.chroma == proto::pref::HALF {
                (false, "4:2:0: the viewer asks for it")
            } else if !self.settings.as_ref().is_some_and(|s| s.full_chroma) {
                (false, "4:2:0: the desktop's settings say chroma = 420")
            } else if !self.limits.caps().full_chroma {
                (false, "4:2:0: this encoder takes no 4:4:4")
            } else if !watching().all(|v| v.full_chroma) {
                (false, "4:2:0: a viewer's decoder takes no 4:4:4")
            } else if self.lost_full_chroma.contains(&size) {
                (false, "4:2:0: 4:4:4 lost the GPU at this size")
            } else {
                (true, "")
            }
        }

        /// The most encoder effort (`rate::effort`) a `size` stream may take: a forced 4:4:4 (or
        /// a 4:2:0 stream) never gives up chroma for the encoder.
        fn max_effort(&self, size: [u32; 2]) -> u8 {
            let p = self.prefs();
            if !self.can_444(size, &p).0 || p.chroma == proto::pref::FULL { effort::FAST } else { effort::HALF }
        }

        /// How a `size` stream is encoded now: the last connection's choices within what every
        /// watching viewer decodes, the GPU encodes and the settings allow, and the step the
        /// encoder's throughput asked for (`rate::effort`).
        fn choice(&self, size: [u32; 2]) -> Choice {
            use proto::pref;
            let p = self.prefs();
            let watching = || self.viewers.iter().filter(|v| !v.feed.paused.load(Ordering::Acquire));
            let (can_444, no_444) = self.can_444(size, &p);
            let mut why: Vec<String> = Vec::new();
            let (hevc, reason) = choose_hevc(p.codec, self.settings.as_ref().is_some_and(|s| s.hevc),
                watching().all(|v| v.hevc), || self.limits.max_size(StreamVideoCodec::Hevc, can_444).is_some());
            if let Some(reason) = reason { why.push(reason.into()); }
            if p.chroma != pref::HALF && !can_444 {
                why.push(no_444.into());
            }
            let max = self.max_effort(size);
            let step = self.rate.effort(size, max);
            let full_chroma = can_444 && step < effort::HALF;
            let sharp = match p.preset {
                pref::SHARP => true,
                pref::FAST => false,
                _ => step < effort::FAST,
            };
            if hevc {
                // bands for the viewers' decoders: the size's own rule, or what a viewer's
                // measured decode asked for
                let rule = TilePlan::decode_bands(size, self.fps);
                let (asked, ms) = self.rate.decode_bands(size);
                if asked > rule {
                    why.push(format!("{asked} bands: a viewer took {ms:.1} ms to decode a picture"));
                } else if rule > 1 {
                    why.push(format!("{rule} bands: {}x{} at {} is past one decoder", size[0], size[1], self.fps));
                }
            }
            match step {
                effort::SPREAD if hevc => why.push("a stream per engine: one was behind".into()),
                effort::FAST if p.preset == pref::AUTO => why.push("fast: the encoder was behind at sharp".into()),
                effort::HALF => why.push("4:2:0: the encoder was behind at 4:4:4".into()),
                _ => {}
            }
            Choice { hevc, full_chroma, sharp, spread: step >= effort::SPREAD, why: why.join("; ") }
        }

        /// The most the stream may take (kbit/s): the settings' `max_mbps` and the watching
        /// viewers' own caps (none by default: the adaptive rate alone decides).
        fn rate_ceiling(&self, _size: [u32; 2], _full_chroma: bool) -> u32 {
            let base = self.settings.as_ref().map_or(u32::MAX, |s| s.ceiling_kbps());
            self.viewers.iter().filter(|v| !v.feed.paused.load(Ordering::Acquire) && v.prefs.mbps > 0).map(|v| v.prefs.mbps as u32 * 1000).fold(base, u32::min).max(1)
        }

        /// The whole stream's rate now (kbit/s, the encoder splits it over the tiles): the
        /// settings' fixed `kbps`, else the adaptive rate under the ceiling.
        fn stream_kbps(&self, size: [u32; 2], full_chroma: bool) -> u32 {
            match self.settings.as_ref().map_or(0, |s| s.kbps) {
                0 => self.rate.kbps(self.rate_ceiling(size, full_chroma)),
                fixed => fixed,
            }
        }

        /// The `Rate` the viewers are told: pictures a second, the rate, what holds it, chroma.
        fn rate_msg(&self, cx: &mut Cx) -> ServerMsg {
            // before the first capture: the screen the viewers watch, at its stream size
            let want = cx.global::<CaptureState>().want;
            let (screens, _) = self.screens(cx);
            let screen = self.streamed(&screens).map_or([0, 0], |(_, s)| Self::stream_size_of(s));
            let size = want.map_or(screen, |w| w.stream);
            let choice = self.choice(size);
            let (full_chroma, hevc, sharp, streams) = want.map_or((choice.full_chroma, choice.hevc, choice.sharp, 1), |w| (w.full_chroma, w.hevc, w.sharp, w.plan.tiles()));
            let fixed = self.settings.as_ref().is_some_and(|s| s.kbps != 0);
            let limit = if fixed { proto::limit::FIXED } else { self.rate.limit(self.rate_ceiling(size, full_chroma)) };
            ServerMsg::Rate {
                fps: self.fps as u16,
                kbps: self.stream_kbps(size, full_chroma),
                limit,
                full_chroma,
                codec: if hevc { proto::pref::HEVC } else { proto::pref::H264 },
                preset: if sharp { proto::pref::SHARP } else { proto::pref::FAST },
                streams: streams.min(255) as u8,
                why: choice.why,
            }
        }

        /// The viewers hear the `Rate` when it changed since they last did (`all`: every one).
        fn tell_rate(&mut self, cx: &mut Cx) {
            let msg = self.rate_msg(cx);
            if self.told_rate.as_ref() != Some(&msg) {
                self.send_all(&msg);
                self.told_rate = Some(msg);
            }
        }

        /// A viewer behind on pictures holds the pictures back (the capture, its texture and the
        /// stream stay: no key frame when it caught up, the owed picture follows).
        fn set_congested(&mut self, cx: &mut Cx, on: bool) {
            self.congested = on;
            cx.global::<CaptureState>().hold = on;
            let now = cx.seconds_since_app_start();
            match (on, self.tl_congested_at.take()) {
                (true, _) => self.tl_congested_at = Some(now),
                (false, Some(at)) => self.tl_congested_s += now - at,
                (false, None) => {}
            }
        }

        /// One line a second while a viewer watches: WM frames drawn, pictures captured (and held
        /// back: too soon, or `behind`: a viewer or the encoder was behind), the time a viewer was
        /// behind, pictures encoded
        /// (refinements, the slowest submit -> bitstream), pictures written to sockets (rate,
        /// the slowest single write), the stream rate.
        fn timeline_line(&mut self, cx: &mut Cx) {
            let now = cx.seconds_since_app_start();
            if let Some(at) = self.tl_congested_at.as_mut() {
                self.tl_congested_s += now - *at;
                *at = now;
            }
            let held = std::mem::take(&mut cx.global::<CaptureState>().held);
            let behind = std::mem::take(&mut cx.global::<CaptureState>().held_behind);
            let held_encoder = std::mem::take(&mut cx.global::<CaptureState>().held_encoder);
            let e = &self.encode_stats;
            let (encoded, refined, enc_max) = (e.pictures.swap(0, Ordering::Relaxed), e.refined.swap(0, Ordering::Relaxed), e.encode_us_max.swap(0, Ordering::Relaxed));
            let (tile_us, tile_pictures) = (e.tile_us_sum.swap(0, Ordering::Relaxed), e.tile_pictures.swap(0, Ordering::Relaxed));
            let tile_ms = if tile_pictures == 0 { 0.0 } else { tile_us as f64 / tile_pictures as f64 / 1000.0 };
            let scanout = e.take_scanout_line();
            let (sent, bytes, write_max) = match &self.server {
                Some(s) => (s.sent.pictures.swap(0, Ordering::Relaxed), s.sent.bytes.swap(0, Ordering::Relaxed), s.sent.write_us_max.swap(0, Ordering::Relaxed)),
                None => (0, 0, 0),
            };
            let backlog = self.viewers.iter().map(|v| v.feed.backlog.load(Ordering::Acquire)).max().unwrap_or(0);
            // the viewer furthest behind (pictures sent that it has not shown yet, from its Stats)
            let shown: Vec<(u32, u32, u32)> = self.viewers.iter_mut().filter(|v| !v.feed.paused.load(Ordering::Acquire)).filter_map(|v| v.shown.take()).collect();
            let viewer = shown.iter().max_by_key(|s| s.0).map_or(String::new(), |(behind, decode, present)| format!(" · viewer behind {behind} (decode {:.1} ms, present {:.1} ms)", *decode as f64 / 1000.0, *present as f64 / 1000.0));
            // the slowest decoder of the watching viewers (its slowest stream's, per picture)
            let decode_ms = shown.iter().map(|s| s.1).max().unwrap_or(0) as f64 / 1000.0;
            let congested_ms = std::mem::take(&mut self.tl_congested_s) * 1000.0;
            // the adaptive rate decides on this second (a fixed `kbps` setting: nothing to decide)
            if let (Some(want), true) = (cx.global::<CaptureState>().want, self.settings.as_ref().is_some_and(|s| s.kbps == 0)) {
                let max_effort = self.max_effort(want.stream);
                // H.265 bands answer to the viewers' decode (H.264 tiles are sized by the level)
                let banded = want.hevc && self.settings.as_ref().is_none_or(|s| s.split == super::settings::Split::Tiles && s.tiles.is_none());
                let streams = if banded { want.plan.tiles() } else { 0 };
                let second = makepad_desk_link::rate::Second { fps: self.fps, pictures: encoded, congested_ms, held_encoder, tile_ms, sent_kbps: bytes * 8 / 1000, size: want.stream, max_effort, decode_ms, streams, link_queued: false };
                let bands_were = self.rate.decode_bands(want.stream).0;
                let ceiling = self.rate_ceiling(want.stream, want.full_chroma);
                let was = self.rate.kbps(ceiling);
                if self.rate.second(&second, ceiling) {
                    let step = self.rate.effort(want.stream, max_effort);
                    let bands = self.rate.decode_bands(want.stream).0;
                    if bands != bands_were {
                        super::note(&format!(
                            "desk link: {}x{} in at least {bands} bands (a viewer took {decode_ms:.1} ms of {:.1} to decode a picture of {streams} streams)",
                            want.stream[0], want.stream[1], 1000.0 / self.fps.max(1) as f64
                        ));
                    } else {
                        super::note(&format!(
                            "desk link: {}x{} at effort {} ({}; slowest tile {tile_ms:.1} ms of {:.1}, {held_encoder} frames waited for the encoder)",
                            want.stream[0], want.stream[1], step,
                            ["sharp, fewest streams", "sharp, a stream per engine", "fast, a stream per engine", "fast, 4:2:0"][step.min(3) as usize],
                            1000.0 / self.fps.max(1) as f64
                        ));
                    }
                    self.update_capture(cx);
                }
                let now = self.rate.kbps(ceiling);
                if now != was && self.rate.note_due(now, self.rate.limit(ceiling)) {
                    super::note(&format!("desk link: rate {} -> {} Mbit/s ({})", was / 1000, now / 1000, super::limit_name(self.rate.limit(ceiling))));
                }
                self.tell_rate(cx);
            }
            let rate = match &self.told_rate {
                Some(ServerMsg::Rate { kbps, limit, full_chroma, codec, preset, streams, why, .. }) => format!(
                    "{} Mbit/s {} {} {} x{streams} {}{}",
                    kbps / 1000,
                    if *codec == proto::pref::HEVC { "H.265" } else { "H.264" },
                    if *full_chroma { "4:4:4" } else { "4:2:0" },
                    if *preset == proto::pref::SHARP { "sharp" } else { "fast" },
                    super::limit_name(*limit),
                    if why.is_empty() { String::new() } else { format!(" ({why})") }
                ),
                _ => String::new(),
            };
            // a still desktop: one line, not one a second
            let idle = self.tl_frames == 0 && self.tl_captured == 0 && encoded == 0 && sent == 0;
            let said_idle = std::mem::replace(&mut self.tl_idle, idle);
            if idle && said_idle {
                return;
            }
            super::note(&format!(
                "desk link 1s: frames {} · captured {} (held {held}, behind {behind}, encoder {held_encoder}) · congested {congested_ms:.0} ms · encoded {encoded} (refined {refined}, max {:.1} ms, tile {tile_ms:.1} ms) · sent {sent} ({:.0} Mbit/s, write max {:.1} ms) · backlog {backlog} · rate {} · {rate}{viewer}{scanout}",
                std::mem::take(&mut self.tl_frames),
                std::mem::take(&mut self.tl_captured),
                enc_max as f64 / 1000.0,
                bytes as f64 * 8.0 / 1e6,
                write_max as f64 / 1000.0,
                self.fps
            ));
        }

        /// A changed capture requests its own key frame when it starts.
        fn update_capture(&mut self, cx: &mut Cx) -> bool {
            let watching = self.watching();
            if watching && self.timeline.is_empty() {
                self.timeline = cx.start_interval(1.0);
                // the session's first line is its own: nothing the last one did after its last line
                self.encode_stats.reset();
                if let Some(server) = &self.server {
                    for n in [&server.sent.pictures, &server.sent.bytes, &server.sent.write_us_max] {
                        n.store(0, Ordering::Relaxed);
                    }
                }
                let st = cx.global::<CaptureState>();
                (st.held, st.held_behind, st.held_encoder) = (0, 0, 0);
                (self.tl_frames, self.tl_captured, self.tl_congested_s, self.tl_idle) = (0, 0, 0.0, false);
            } else if !watching && !self.timeline.is_empty() {
                cx.stop_timer(self.timeline);
                self.timeline = Timer::default();
            }
            let inventory = display_output::inventory(cx);
            let desktop = cx.global::<CaptureState>().desktop_px;
            let (screens, _) = self.screens_in(&inventory, desktop);
            let Some((index, screen)) = self.streamed(&screens) else { return false };
            let geometry = Geometry { desktop, screen: [screen.x, screen.y, screen.width, screen.height] };
            if self.geometry != Some(geometry) {
                self.geometry = Some(geometry);
                if let Some(server) = &self.server {
                    *server.geometry.lock().unwrap() = geometry;
                }
                #[cfg(makepad_os)]
                {
                    // The host's surface limit can follow the current scanout.
                    self.limits = EncoderLimits::default();
                    if let Some(shared) = &self.desktop_px_shared {
                        if desktop[0] > 0 && desktop[1] > 0 {
                            shared.store(u64::from(desktop[0]) << 32 | u64::from(desktop[1]), Ordering::Relaxed);
                        }
                    }
                }
            }
            #[cfg(makepad_os)]
            if let Some(shared) = &self.desktop_dpi_shared {
                let dpi = cx.global::<CaptureState>().dpi;
                if dpi > 0.0 {
                    shared.store(dpi.to_bits(), Ordering::Relaxed);
                }
            }
            let output = DisplayOutputMode::of_screen(&inventory, &screen.name);
            let fps = self.stream_fps(output.as_ref());
            if fps != self.fps {
                super::note(&format!("desk link: {fps} pictures a second (was {}){}", self.fps, output.as_ref().map_or(String::new(), |o| format!(" of {o}"))));
                self.fps = fps;
                self.tell_rate(cx);
            }
            cx.global::<CaptureState>().pace(fps, output.as_ref().and_then(DisplayOutputMode::refresh));
            let want = (watching && screen.width >= 16 && screen.height >= 16).then(|| {
                let stream = Self::stream_size_of(screen);
                let c = self.choice(stream);
                let codec = if c.hevc { StreamVideoCodec::Hevc } else { StreamVideoCodec::H264 };
                let plan = self.plan(stream, &c, self.limits.caps(), self.limits.max_size(codec, c.full_chroma), cfg!(makepad_os));
                Want { screen_px: geometry.screen, stream, full_chroma: c.full_chroma, plan, hevc: c.hevc, sharp: c.sharp }
            });
            #[cfg(any(makepad_os, test))]
            {
                cx.global::<CaptureState>().want_desktop = screens.iter().fold([0, 0], |[w, h], s| [w.max(s.x + s.width), h.max(s.y + s.height)]);
            }
            let changed = self.retarget(cx, index, want);
            if changed {
                super::note(&format!("desk link capture: {want:?}{}", output.map_or(String::new(), |o| format!(" of {o}"))));
                self.tell_rate(cx);
            }
            changed
        }

        fn split(&self) -> Split {
            self.settings.as_ref().map_or(Split::Tiles, |s| s.split)
        }

        /// How a `stream` picture is cut for the encoder, which takes at most `max` in one stream.
        /// A direct scanout is read in place, whole, at its own size: `max` is then the scanout
        /// the encoder last saw, and while a virtual display grows it is still the old one.
        fn plan(&self, stream: [u32; 2], c: &Choice, caps: EncoderCaps, max: Option<[u32; 2]>, scanout: bool) -> TilePlan {
            if scanout {
                return TilePlan::WHOLE;
            }
            let allow_tiles = caps.tiles && self.split() == Split::Tiles;
            // a `tiles = CxR` setting, never fewer than the encoder's size needs
            match self.settings.as_ref().and_then(|s| s.tiles).filter(|_| allow_tiles) {
                Some((cols, rows)) => TilePlan { cols: cols.max(TilePlan::new(stream, self.fps, false, 1, max, c.hevc, false, 1).cols), rows },
                None => TilePlan::new(stream, self.fps, allow_tiles, caps.engines, max, c.hevc, c.spread, self.rate.decode_bands(stream).0),
            }
        }

        /// The capture takes `want`, of screen `index`, from now on; false when it already does.
        /// Pictures of another size are another stream: the viewers hear its size first and it
        /// starts with a key frame, its encoder opened for that size.
        fn retarget(&mut self, cx: &mut Cx, index: usize, want: Option<Want>) -> bool {
            let was = cx.global::<CaptureState>().want;
            if was == want {
                return false;
            }
            // the same screen at another size (a desktop that follows its viewer): the viewers
            // map their input and place the picture by it
            if let (Some(old), Some(new)) = (was, want) {
                if old.stream != new.stream {
                    self.send_all(&ServerMsg::Stream { screen: index as u32, stream: new.stream });
                }
            }
            // another size or chroma: another picture texture (the registered one goes)
            let shape = |w: Want| (w.stream, w.full_chroma, w.plan);
            let changed_size = was.map(shape) != want.map(shape);
            cx.global::<CaptureState>().want = want;
            if want.is_none() && !self.watching() || changed_size {
                // nobody watches (or another size): the picture texture and its memory go
                self.release_picture();
                let mut st = std::mem::take(cx.global::<CaptureState>());
                st.release(cx);
                *cx.global::<CaptureState>() = st;
            }
            if want.is_some() {
                self.request_keyframe(cx);
            } else {
                cx.redraw_all();
            }
            true
        }

        /// The picture textures' surfaces go (the pictures queued before keep theirs until they
        /// are encoded).
        fn release_picture(&mut self) {
            self.pictures.clear();
        }

        /// The picture texture as the encoder's surface (a `size` picture), exported once per
        /// texture. None until the texture is exported.
        #[cfg(not(makepad_os))]
        fn picture_handle(&mut self, cx: &mut Cx, texture: &Texture, size: [u32; 2]) -> Option<SurfaceHandle> {
            if let Some((handle, _)) = self.pictures.iter().find(|(h, t)| t == texture && h.size == size) {
                return Some(handle.clone());
            }
            // a texture of the capture made again: the old ones go
            if self.pictures.len() >= 2 {
                self.release_picture();
            }
            // packed planes in BGRA texels (NV12, or NV24 for a 4:4:4 stream)
            let handle = cx.encode_surface(texture, size, SurfaceFormat::PackedNv12)?;
            self.pictures.push((handle.clone(), texture.clone()));
            Some(handle)
        }

        /// A picture was drawn in the frame just submitted: to the encoder with that frame's
        /// completion (the encoder reads the texture once the frame's GPU work is done).
        fn picture_done(&mut self, cx: &mut Cx) {
            // dropped on every way out below: the texture may be drawn again
            let (want, texture, held) = {
                let st = cx.global::<CaptureState>();
                let Some(held) = st.painted.take() else { return };
                (st.want, st.picture(), held)
            };
            #[cfg(makepad_os)]
            let (want, surface) = {
                let _ = texture;
                let Some(want) = want else { return };
                (want, SurfaceHandle::new(0, SurfaceKind::DirectScanout, want.stream, SurfaceFormat::Bgra8))
            };
            #[cfg(not(makepad_os))]
            let (want, surface) = {
                let (Some(want), Some(texture)) = (want, texture) else { return };
                let Some(surface) = self.picture_handle(cx, &texture, want.stream) else {
                    // not exported yet: draw again next frame, the picture follows
                    self.export_next = cx.new_next_frame();
                    return;
                };
                (want, surface)
            };
            let ready = match cx.frame_completion() {
                Ok(ready) => ready,
                Err(e) => {
                    super::note(&format!("desk link stream: frame completion: {e}"));
                    return;
                }
            };
            if self.encoder.is_none() {
                let signal = self.signal.clone();
                match Encoder::start(self.subscribers.clone(), Arc::new(move || signal.set()), self.encode_stats.clone()) {
                    Ok(e) => self.encoder = Some(e),
                    Err(e) => {
                        super::note(&format!("desk link stream: encoder thread: {e}"));
                        return;
                    }
                }
            }
            let kbps = self.stream_kbps(want.stream, want.full_chroma);
            if let Some(e) = &self.encoder {
                e.send(Job::Picture { surface, held, size: want.stream, ready, built_ns: makepad_hal::clock_ns(), fps: self.fps, kbps, split: self.split(), full_chroma: want.full_chroma, refine: false, plan: want.plan, hevc: want.hevc, sharp: want.sharp });
                self.tl_captured += 1;
            }
            // still for REFINE_AFTER s: the same picture again, near lossless
            cx.stop_timer(self.refine_timer);
            self.refine_timer = cx.start_timeout(REFINE_AFTER);
            self.refine_waits = false;
        }

        /// The still timer fired: whether the desktop held still. A picture can take longer than
        /// the timer to leave the GPU and the encoder, and the next frame is drawn only then: the
        /// wait starts again until a whole one passed with nothing on its way.
        fn refine_due(&mut self, cx: &mut Cx) -> bool {
            let st = cx.global::<CaptureState>();
            if st.want.is_none() {
                return false;
            }
            let waits = !st.settled();
            if std::mem::replace(&mut self.refine_waits, waits) || waits {
                self.refine_timer = cx.start_timeout(REFINE_AFTER);
                return false;
            }
            true
        }

        /// The desktop held still since the last picture: the picture again at a near-lossless
        /// QP (text and edges sharp once the motion stops).
        fn refine(&mut self, cx: &mut Cx) {
            let (want, texture, held) = {
                let st = cx.global::<CaptureState>();
                (st.want, st.picture(), st.hold_last())
            };
            #[cfg(makepad_os)]
            let (want, surface) = {
                let _ = texture;
                // (resized since: its first picture starts the wait again)
                let Some(want) = want.filter(|_| cx.global::<CaptureState>().has_scanout()) else { return };
                (want, SurfaceHandle::new(0, SurfaceKind::DirectScanout, want.stream, SurfaceFormat::Bgra8))
            };
            #[cfg(not(makepad_os))]
            let (want, surface) = {
                let (Some(want), Some(texture)) = (want, texture) else { return };
                let Some(surface) = self.pictures.iter().find(|(_, t)| *t == texture).map(|(h, _)| h.clone()) else { return };
                (want, surface)
            };
            let kbps = self.stream_kbps(want.stream, want.full_chroma);
            if let Some(e) = &self.encoder {
                // the picture's frame finished long ago: nothing to wait for
                e.send(Job::Picture { surface, held, size: want.stream, ready: GpuCompletion::done(), built_ns: makepad_hal::clock_ns(), fps: self.fps, kbps, split: self.split(), full_chroma: want.full_chroma, refine: true, plan: want.plan, hevc: want.hevc, sharp: want.sharp });
            }
        }

        fn send_all(&self, msg: &ServerMsg) {
            let Some((last, others)) = self.viewers.split_last() else { return };
            let bytes = msg.encode();
            for v in others {
                let _ = v.out.send(Out::Msg(bytes.clone()));
            }
            let _ = last.out.send(Out::Msg(bytes));
        }

        fn sync_subscribers(&self) {
            *self.subscribers.lock().unwrap() = self.viewers.iter().map(|v| (v.out.clone(), v.feed.clone())).collect();
        }

        /// Job::Keyframe only changes how the next picture is encoded. Supply
        /// that picture even if the desktop and stream configuration are still.
        fn request_keyframe(&self, cx: &mut Cx) {
            if cx.global::<CaptureState>().want.is_none() {
                return;
            }
            if let Some(e) = &self.encoder {
                e.send(Job::Keyframe);
            }
            #[cfg(makepad_os)]
            {
                let repaint = cx.repaint_id();
                cx.global::<CaptureState>().request_scanout_keyframe(repaint);
            }
            #[cfg(not(makepad_os))]
            cx.redraw_all();
        }

        fn resync_viewers(&self, cx: &mut Cx) {
            if server::resync_due(self.viewers.iter().map(|v| &*v.feed)) {
                self.request_keyframe(cx);
            }
        }

        fn drain(&mut self, cx: &mut Cx) {
            if self.dump_gone.as_ref().is_some_and(|g| g.load(Ordering::Acquire)) {
                self.dump_gone = None;
                self.viewers.retain(|v| v.session != 0);
                self.sync_subscribers();
                self.update_capture(cx);
            }
            if let Some(server) = &self.server {
                let messages: Vec<ToUi> = server.rx.try_iter().collect();
                if !messages.is_empty() {
                    self.session_messages(cx, messages);
                }
                // A viewer let go of the stream that caught up starts again at a key frame.
                self.resync_viewers(cx);
            }
            let congested = hold_capture(self.viewers.iter().map(|v| &*v.feed));
            if congested != self.congested {
                self.set_congested(cx, congested);
                self.update_capture(cx);
            }
        }

        fn session_messages(&mut self, cx: &mut Cx, messages: Vec<ToUi>) {
            for m in messages {
                let mut keyframe = false;
                match m {
                    ToUi::Opened { session, peer, client, name, screen, paused, caps, out, feed } => {
                        let Some(server) = &self.server else { continue };
                        let note = server.input_note.lock().unwrap().clone();
                        let (screens, default) = self.screens(cx);
                        if self.viewers.is_empty() {
                            self.screen = if screen >= 0 && (screen as usize) < screens.len() { screen as usize } else { default };
                        }
                        let (screen, stream) = self.streamed(&screens).map_or((0, [0, 0]), |(i, s)| (i, Self::stream_size_of(s)));
                        super::note(&format!("desk link: {client} ({name}) from {peer} watches screen {screen}{}", if paused { " (paused)" } else { "" }));
                        self.session_seq += 1;
                        // the first watching viewer starts a session: from the rate it last left
                        // with, else the start rate (not what the last session crept to)
                        let ip = peer.rsplit_once(':').map_or(peer.as_str(), |(ip, _)| ip).trim_matches(|c| c == '[' || c == ']').to_string();
                        if !paused && !self.watching() {
                            self.rate.begin(&format!("{name}@{ip}"));
                        }
                        let welcome = ServerMsg::Welcome {
                            version: proto::VERSION,
                            session,
                            screens,
                            screen: screen as u32,
                            stream,
                            input: note.is_empty(),
                            input_note: note,
                            server: {
                                let host = Self::local_hostname();
                                if host.is_empty() { "makepad wm".into() } else { host }
                            },
                        };
                        let _ = out.send(Out::Msg(welcome.encode()));
                        let _ = out.send(Out::Msg(self.rate_msg(cx).encode()));
                        if self.pointer_locked {
                            let _ = out.send(Out::PointerLock(true));
                        }
                        feed.wait_for_keyframe();
                        self.viewers.push(Viewer { session, name, peer: ip, full_chroma: caps & proto::caps::FULL_CHROMA != 0, refresh_hz: 0, since: std::time::Instant::now(), out, clipboard: proto::ClipboardPeer::default(), clipboard_acks: ClipboardAcks::default(), feed, shown: None, window: None, view_only: caps & proto::caps::VIEW_ONLY != 0, hevc: caps & proto::caps::HEVC != 0, prefs: Prefs::default() });
                        self.generation = self.generation.wrapping_add(1);
                        self.sync_subscribers();
                        self.cursor = None;
                        keyframe = !paused;
                    }
                    ToUi::Control { session, control } => {
                        let Some(i) = self.viewers.iter().position(|v| v.session == session) else { continue };
                        match control {
                            Control::Pause => {
                                let v = &self.viewers[i];
                                if !v.feed.paused.swap(true, Ordering::AcqRel) {
                                    self.rate.remember(&format!("{}@{}", v.name, v.peer));
                                }
                                self.generation = self.generation.wrapping_add(1);
                            }
                            Control::Resume => {
                                if !self.watching() {
                                    self.rate.begin(&format!("{}@{}", self.viewers[i].name, self.viewers[i].peer));
                                }
                                self.viewers[i].feed.wait_for_keyframe();
                                self.viewers[i].feed.paused.store(false, Ordering::Release);
                                self.generation = self.generation.wrapping_add(1);
                                self.cursor = None;
                                keyframe = true;
                            }
                            Control::SelectScreen(index) => {
                                let (screens, _) = self.screens(cx);
                                if (index as usize) < screens.len() && index as usize != self.screen {
                                    self.screen = index as usize;
                                    let stream = Self::stream_size_of(&screens[self.screen]);
                                    self.send_all(&ServerMsg::Stream { screen: index, stream });
                                    keyframe = true;
                                }
                            }
                            Control::Keyframe => keyframe = true,
                            Control::Refresh(hz) => {
                                super::note(&format!("desk link: {} shows {hz} Hz", self.viewers[i].name));
                                self.viewers[i].refresh_hz = hz;
                            }
                            Control::Window { width, height, scale } => {
                                super::note(&format!("desk link: {} window {width}x{height} at {:.2}x", self.viewers[i].name, scale as f64 / 100.0));
                                self.viewers[i].window = Some((width, height, scale));
                            }
                            Control::Clipboard(text) => {
                                self.viewers[i].clipboard.received(&text);
                                cx.copy_to_clipboard(&text);
                                wayland_host::send(wayland_host::ViewCmd::Selection { primary: false, text: text.clone() });
                                self.clipboard_changed(&text);
                                self.viewers[i].clipboard_acks.asked(cx.read_clipboard(), text.len());
                                continue;
                            }
                            Control::Encoding { chroma, codec, preset, mbps, fps } => {
                                let prefs = Prefs { chroma, codec, preset, mbps, fps };
                                super::note(&format!("desk link: {} asks for {prefs:?}", self.viewers[i].name));
                                if self.viewers[i].prefs != prefs {
                                    self.viewers[i].prefs = prefs;
                                    // applied live: another chroma / codec / preset is a new
                                    // stream (a key frame); the size's encoder history goes,
                                    // so a forced choice starts from the top again
                                    self.rate.forget(cx.global::<CaptureState>().want.map_or([0, 0], |w| w.stream));
                                    keyframe = true;
                                }
                            }
                            Control::Stats { frame, decode_us, present_us } => {
                                let behind = self.encode_stats.last_frame.load(Ordering::Relaxed).wrapping_sub(frame);
                                self.viewers[i].shown = Some((behind, decode_us, present_us));
                                continue;
                            }
                            Control::ReleasePointerLock => {
                                if self.pointer_locked {
                                    super::note(&format!("desk link: {} lets go of the captured pointer", self.viewers[i].name));
                                    self.release_pointer = true;
                                }
                                continue;
                            }
                        }
                    }
                    ToUi::Closed { session, reason } => {
                        if let Some(i) = self.viewers.iter().position(|v| v.session == session) {
                            let v = self.viewers.remove(i);
                            if !v.feed.paused.load(Ordering::Acquire) {
                                self.rate.remember(&format!("{}@{}", v.name, v.peer));
                            }
                            super::note(&format!("desk link: {} left ({reason})", v.name));
                            // the bands its decoder may have asked for go with it
                            self.rate.forget_decode();
                            self.generation = self.generation.wrapping_add(1);
                        }
                        self.sync_subscribers();
                    }
                }
                let changed = self.update_capture(cx);
                // Joining or resuming an existing stream also needs a fresh IDR.
                if keyframe && !changed {
                    self.request_keyframe(cx);
                }
            }
        }

        /// The streamed screen's rect in desktop pixels, read from the inventory once.
        fn streamed_rect(&mut self, cx: &mut Cx) -> Option<[u32; 4]> {
            let of = (cx.global::<CaptureState>().desktop_px, self.screen);
            if let Some((_, rect)) = self.streamed_rect.filter(|(was, _)| *was == of) {
                return Some(rect);
            }
            let (screens, _) = self.screens(cx);
            let rect = self.streamed(&screens).map(|(_, s)| [s.x, s.y, s.width, s.height])?;
            self.streamed_rect = Some((of, rect));
            Some(rect)
        }

        /// The cursor, apart from the video: position over the stream picture and shape.
        fn cursor_update(&mut self, cx: &mut Cx) {
            if self.viewers.is_empty() {
                return;
            }
            let Some([x, y, width, height]) = self.streamed_rect(cx) else { return };
            let dpi = cx.global::<CaptureState>().dpi.max(0.1);
            let px = self.pointer * dpi;
            let nx = (px.x - x as f64) / width.max(1) as f64;
            let ny = (px.y - y as f64) / height.max(1) as f64;
            let inside = (0.0..=1.0).contains(&nx) && (0.0..=1.0).contains(&ny);
            let shape = proto::cursor_index(cursor_name(cx.mouse_cursor()));
            let now = ((nx.clamp(0.0, 1.0) * 65535.0) as u16, (ny.clamp(0.0, 1.0) * 65535.0) as u16, shape, inside);
            if self.cursor != Some(now) {
                self.cursor = Some(now);
                for v in &self.viewers {
                    v.feed.set_cursor(now.0, now.1, now.2, now.3);
                }
            }
        }

        /// The pointer moved to `abs`. A `direct` cursor is drawn into the screen's scanout
        /// (the window pass, updated in place: its frame beat comes before the post-submit
        /// signal, even over wallpaper), so a move over the streamed screen, or off it, changes
        /// the picture and a scanout follows it. Anywhere else a move changes nothing a viewer
        /// sees but the cursor message.
        fn pointer_moved(&mut self, cx: &mut Cx, abs: Vec2d, direct: bool) {
            let shown = |link: &Self| link.cursor.is_some_and(|(_, _, _, inside)| inside);
            let was = shown(self);
            self.pointer = abs;
            self.cursor_update(cx);
            if direct && (was || shown(self)) {
                self.schedule_scanout(cx);
            }
        }

        fn schedule_scanout(&mut self, cx: &mut Cx) {
            if self.owed_next == NextFrame::default() && cx.global::<CaptureState>().want.is_some() {
                self.owed_next = cx.new_next_frame();
            }
        }

        #[cfg(any(makepad_os, test))]
        fn scanout_frame(&mut self, cx: &mut Cx, next: &NextFrameEvent) {
            if next.set.contains(&self.owed_next) {
                self.owed_next = NextFrame::default();
                let repaint = cx.repaint_id();
                cx.global::<CaptureState>().request_scanout(repaint);
            }
        }

        pub fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
            match event {
                Event::Startup => self.start(cx),
                #[cfg(target_os = "linux")]
                Event::LinuxDisplays => self.streamed_rect = None,
                Event::Clipboard(e) => {
                    for v in &mut self.viewers {
                        for bytes in v.clipboard_acks.answered(e.request) {
                            if v.out.send(Out::ClipboardTaken).is_ok() {
                                super::note(&format!("desk link: {} clipboard of {bytes} bytes taken", v.name));
                            }
                        }
                    }
                }
                Event::Signal => {
                    if self.signal.check_and_clear() {
                        self.drain(cx);
                        #[cfg(makepad_os)]
                        {
                            // the desktop was drawn at another size: the stream follows it before
                            // a picture is taken
                            if !cx.global::<CaptureState>().at_wanted_size() {
                                self.update_capture(cx);
                            }
                            let repaint = cx.repaint_id();
                            let now = cx.seconds_since_app_start();
                            let st = cx.global::<CaptureState>();
                            st.capture_scanout(repaint, now);
                            if st.owed {
                                self.schedule_scanout(cx);
                            }
                        }
                        self.picture_done(cx);
                    }
                }
                Event::MouseMove(e) => {
                    let direct = cfg!(makepad_os) && matches!(cx.os_type(), OsType::LinuxDirect);
                    self.pointer_moved(cx, e.abs, direct);
                }
                #[cfg(makepad_os)]
                Event::NextFrame(next) => self.scanout_frame(cx, next),
                Event::MouseDown(e) => {
                    self.pointer = e.abs;
                    self.cursor_update(cx);
                }
                Event::GpuReset => {
                    self.limits = EncoderLimits::default();
                    // a new GPU device: the picture texture is exported again from the new one,
                    // and the encoder opened again there (its next picture a key frame)
                    super::note("desk link: the GPU device was replaced; the stream starts again on the new one");
                    // a 4:4:4 stream that lost the device: that size goes 4:2:0 (never the same
                    // configuration again: it would lose the new device as well)
                    if let Some(want) = cx.global::<CaptureState>().want.filter(|w| w.full_chroma) {
                        if !self.lost_full_chroma.contains(&want.stream) {
                            super::note(&format!("desk link: 4:4:4 at {}x{} ({}x{} tiles) lost the GPU device: this size streams 4:2:0 from now on", want.stream[0], want.stream[1], want.plan.cols, want.plan.rows));
                            self.lost_full_chroma.push(want.stream);
                        }
                    }
                    self.release_picture();
                    if let Some(e) = &self.encoder {
                        e.send(Job::Reset);
                    }
                    self.update_capture(cx);
                    cx.redraw_all();
                }
                Event::Shutdown => {
                    for v in &self.viewers {
                        let _ = v.out.send(Out::Close("the WM quits".into()));
                    }
                    self.server = None;
                    super::file_log::stop();
                }
                _ => {}
            }
            // the desktop's geometry is known after its first draw and may change (a screen
            // added, a mode set): the capture follows it
            if !self.viewers.is_empty() && matches!(event, Event::Draw(_)) {
                self.update_capture(cx);
            }
            if self.refine_timer.is_event(event).is_some() && self.refine_due(cx) {
                self.refine(cx);
            }
            if self.server_retry.is_event(event).is_some() && self.server.is_none() {
                if let Some(settings) = self.settings.take() {
                    self.try_server(cx, &settings);
                    self.settings = Some(settings);
                }
            }
            // frames drawn while the timeline runs (a viewer watches; a paused one does not count)
            if !self.timeline.is_empty() && matches!(event, Event::Draw(_)) {
                self.tl_frames += 1;
            }
            if self.timeline.is_event(event).is_some() {
                // A missed first key frame can leave a still desktop with no more signals.
                self.resync_viewers(cx);
                self.timeline_line(cx);
            }
            if self.export_next.is_event(event).is_some() {
                cx.redraw_all();
            }
            // A held texture capture needs a fresh draw once due.
            #[cfg(not(makepad_os))]
            if self.owed_next.is_event(event).is_some() || (matches!(event, Event::Draw(_)) && cx.global::<CaptureState>().owed) {
                let st = cx.global::<CaptureState>();
                if st.owed && st.want.is_some() {
                    let now = cx.seconds_since_app_start();
                    let due = !cx.global::<CaptureState>().too_soon(now);
                    if due && !matches!(event, Event::Draw(_)) {
                        cx.redraw_all();
                    } else {
                        self.owed_next = cx.new_next_frame();
                    }
                }
            }
            if !self.viewers.is_empty() && !matches!(event, Event::MouseMove(_)) {
                // a shape change without motion (a hover changes the cursor)
                if matches!(event, Event::NextFrame(_) | Event::Draw(_)) {
                    self.cursor_update(cx);
                }
            }
            let _ = self.session_seq;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use super::proto::pref;
        use crate::display_output::tests::published;
        use makepad_hal::direct::{VirtualDisplay, VirtualPanels};
        use std::sync::mpsc::{channel, Receiver};

        /// A watching viewer of a `refresh_hz` display, and what it is sent.
        fn viewer(session: u32, refresh_hz: u16) -> (Viewer, Receiver<Out>) {
            let (out, sent) = channel();
            let v = Viewer {
                session, name: String::new(), peer: String::new(), full_chroma: true, refresh_hz,
                since: std::time::Instant::now(), out, clipboard: Default::default(), clipboard_acks: Default::default(),
                feed: Arc::new(Feed::new(false)), shown: None, window: None, view_only: false, hevc: true, prefs: Prefs::default(),
            };
            (v, sent)
        }

        fn physical(refresh_hz: f64) -> DisplayOutputMode {
            DisplayOutputMode::Physical { connector_label: "HDMI".into(), width: 3840, height: 2160, refresh_hz }
        }

        fn virtual_display(width: u32, height: u32) -> VirtualDisplay {
            VirtualDisplay { width, height, refresh_mhz: 120_000, panels: VirtualPanels::Mirror }
        }

        #[test]
        fn the_stream_runs_at_the_lowest_of_screen_viewers_and_cap() {
            let virtual_at = |refresh_hz| DisplayOutputMode::Virtual { width: 2560, height: 1440, refresh_hz };
            // (the settings' fps, the screen, the viewer's display, its own cap) -> pictures a second
            for (set, output, refresh, asked, fps) in [
                (None, Some(physical(60.0)), 120, 0, 60),
                (None, Some(physical(119.88)), 120, 0, 120),
                (None, Some(physical(240.0)), 240, 0, 120),
                (None, Some(physical(240.0)), 240, 240, 240),
                (Some(240), Some(physical(240.0)), 240, 0, 240),
                (Some(240), Some(physical(240.0)), 120, 0, 120),
                (Some(60), Some(physical(240.0)), 240, 240, 60),
                (None, Some(virtual_at(120.0)), 120, 0, 120),
                (Some(240), Some(virtual_at(240.0)), 240, 0, 240),
                (None, Some(virtual_at(120.0)), 120, 60, 60),
                // a screen or a viewer that does not say its refresh holds nothing back
                (None, Some(physical(0.0)), 120, 0, 120),
                (None, None, 120, 0, 120),
                (None, None, 0, 0, 120),
            ] {
                let (mut v, _sent) = viewer(1, refresh);
                v.prefs.fps = asked;
                let link = DeskLink { settings: Some(DeskLinkSettings { fps: set, ..Default::default() }), viewers: vec![v], ..Default::default() };
                assert_eq!(link.stream_fps(output.as_ref()), fps, "{set:?} {output:?} {refresh} {asked}");
            }
            // only a watching viewer counts
            let (slow, _a) = viewer(1, 60);
            let (fast, _b) = viewer(2, 120);
            let link = DeskLink { viewers: vec![slow, fast], ..Default::default() };
            assert_eq!(link.stream_fps(None), 60);
            link.viewers[0].feed.paused.store(true, Ordering::Release);
            assert_eq!(link.stream_fps(None), 120);
        }

        /// A drag's windows arrive between two looks: the desktop takes the last, once.
        #[test]
        fn the_desktop_takes_the_deciding_viewers_last_window_once() {
            let (first, _a) = viewer(1, 60);
            let (last, _b) = viewer(2, 120);
            let mut link = DeskLink { viewers: vec![first, last], ..Default::default() };
            assert!(link.take_viewer_window().is_none(), "no window said yet");
            link.viewers[0].window = Some((1280, 720, 100));
            assert_eq!(link.take_viewer_window().map(|w| (w.width, w.height, w.refresh_mhz)), Some((1280, 720, 60_000)));
            for width in [1900, 2000, 2560] {
                link.viewers[1].window = Some((width, 1440, 200));
            }
            let taken = link.take_viewer_window().expect("the last connection's window");
            assert_eq!((taken.width, taken.height, taken.refresh_mhz, taken.scale), (2560, 1440, 120_000, 200));
            assert!(link.take_viewer_window().is_none(), "the same window is not another resize");
            link.viewers[1].refresh_hz = 240;
            assert_eq!(link.take_viewer_window().map(|w| w.refresh_mhz), Some(240_000), "its window moved to a faster display");
            link.viewers[1].view_only = true;
            assert_eq!(link.take_viewer_window().map(|w| w.width), Some(1280), "a view-only window never decides");
        }

        /// A resize reaches the viewers as a new stream size, and its first picture is a key
        /// frame of that size.
        #[test]
        fn a_resize_tells_the_viewers_and_starts_with_a_key_frame() {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let (v, sent) = viewer(1, 120);
            let (encoder, jobs) = Encoder::tap();
            let mut link = DeskLink { viewers: vec![v], encoder: Some(encoder), ..Default::default() };
            let at = |width: u32, height: u32| Some(Want {
                screen_px: [0, 0, width, height], stream: [width, height], full_chroma: false,
                plan: TilePlan::WHOLE, hevc: true, sharp: false,
            });
            let keys = |jobs: Vec<Job>| jobs.iter().filter(|job| matches!(job, Job::Keyframe)).count();

            assert!(link.retarget(&mut cx, 0, at(1920, 1080)));
            assert_eq!(keys(jobs()), 1);
            assert!(sent.try_recv().is_err(), "the first stream's size is in `Opened`");
            for (width, height) in [(2560, 1440), (1280, 720)] {
                cx.global::<CaptureState>().drawn = 5;
                assert!(link.retarget(&mut cx, 0, at(width, height)));
                let Ok(Out::Msg(told)) = sent.try_recv() else { panic!("the viewers hear the new size") };
                assert_eq!(told, ServerMsg::Stream { screen: 0, stream: [width, height] }.encode());
                assert_eq!(keys(jobs()), 1);
                assert_eq!(cx.global::<CaptureState>().drawn, 0, "nothing of the old size is left to send again");

                assert!(!link.retarget(&mut cx, 0, at(width, height)));
                assert!(jobs().is_empty() && sent.try_recv().is_err(), "the same size is no resize");
            }
        }

        /// The desktop goes from the second of two monitors to the virtual display and back.
        #[test]
        fn the_stream_follows_the_desktop_between_monitors_and_the_virtual_display() {
            let mut monitors = published("HDMI-A-1", (3840, 2160, 240.0), None);
            let second = makepad_hal::direct::LinuxDisplayScreen { name: "DP-1".into(), x: 3840, primary: false, ..monitors.screens[0].clone() };
            monitors.screens.push(second);
            let link = DeskLink { screen: 1, ..Default::default() };
            let streamed = |inventory: &LinuxDisplaySnapshot| {
                let (screens, _) = link.screens_in(inventory, [1920, 1080]);
                link.streamed(&screens).map(|(index, s)| (index, s.name.clone(), DeskLink::stream_size_of(s)))
            };
            assert_eq!(streamed(&monitors), Some((1, "DP-1".into(), [3840, 2160])));
            let up = published("HDMI-A-1", (3840, 2160, 240.0), Some(virtual_display(2560, 1440)));
            assert_eq!(streamed(&up), Some((0, "virtual".into(), [2560, 1440])));
            assert_eq!(streamed(&monitors), Some((1, "DP-1".into(), [3840, 2160])));
            assert_eq!(streamed(&LinuxDisplaySnapshot::default()), Some((0, "desktop".into(), [1920, 1080])));
        }

        /// A virtual display that grows past the last scanout is still read in one piece.
        #[test]
        fn a_direct_scanout_is_never_cut_into_tiles() {
            let link = DeskLink { settings: Some(DeskLinkSettings::default()), fps: 120, ..Default::default() };
            let choice = Choice { hevc: true, full_chroma: true, sharp: true, spread: true, why: String::new() };
            let caps = EncoderCaps { engines: 2, tiles: true, full_chroma: true, hevc: true };
            let plan = |scanout| link.plan([3840, 2160], &choice, caps, Some([1920, 1080]), scanout);
            assert_eq!(plan(true), TilePlan::WHOLE);
            assert_eq!(plan(false).cols, 2, "a drawn picture is cut to what the encoder takes");
        }

        #[test]
        fn the_pointer_lands_on_the_pixel_it_was_at_in_both_modes() {
            for extent in [640, 784, 1080, 1116, 1366, 1440, 1920, 2160, 2560, 3440, 3840, 5120, 7680, 16384] {
                for px in 0..extent {
                    let at = (px as f64 / extent as f64 * 65535.0).round() as u16;
                    assert_eq!(pointer_px(at, extent), px as i32, "{px} of {extent}");
                }
                assert_eq!(pointer_px(u16::MAX, extent), extent as i32 - 1);
            }
            assert_eq!(pointer_px(u16::MAX, 0), 0, "no desktop drawn yet");
            // A desktop drawn smaller than the viewer's window: the pixel under the pointer.
            for (window, drawn) in [(2236, 1116), (1570, 784)] {
                for px in 0..window {
                    let at = (px as f64 / window as f64 * 65535.0).round() as u16;
                    let under = px as f64 * drawn as f64 / window as f64;
                    assert!((f64::from(pointer_px(at, drawn)) - under).abs() < 0.51, "{px} of {window} on {drawn}");
                }
            }
        }

        #[test]
        fn cursor_moves_share_one_frame_callback_only_while_watching() {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let mut link = DeskLink::default();
            link.schedule_scanout(&mut cx);
            assert_eq!(link.owed_next, NextFrame::default());
            cx.global::<CaptureState>().want = Some(Want {
                screen_px: [0, 0, 640, 480], stream: [640, 480], full_chroma: false,
                plan: TilePlan::WHOLE, hevc: false, sharp: false,
            });
            let requests = cx.frame_requests();
            for _ in 0..12 {
                link.schedule_scanout(&mut cx);
            }
            let scheduled = link.owed_next;
            assert_ne!(scheduled, NextFrame::default());
            let mut next = NextFrameEvent::default();
            link.scanout_frame(&mut cx, &next);
            assert_eq!(link.owed_next, scheduled);
            next.set.insert(scheduled);
            link.scanout_frame(&mut cx, &next);
            assert_eq!(link.owed_next, NextFrame::default());
            assert_eq!(cx.frame_requests(), requests + 1, "one callback and no redraw");
            let repaint = cx.repaint_id() + 1;
            let st = cx.global::<CaptureState>();
            st.capture_scanout(repaint, 1.0);
            assert!(st.painted.is_some());
        }

        /// The direct cursor is drawn into the scanout: a move over the streamed screen, or off
        /// it, asks for a scanout; a move elsewhere gives the encoder nothing.
        #[test]
        fn only_cursor_moves_over_the_streamed_screen_ask_for_a_scanout() {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let st = cx.global::<CaptureState>();
            st.desktop_px = [640, 480];
            st.dpi = 1.0;
            st.want = Some(Want {
                screen_px: [0, 0, 640, 480], stream: [640, 480], full_chroma: false,
                plan: TilePlan::WHOLE, hevc: false, sharp: false,
            });
            let (watcher, _sent) = viewer(1, DEFAULT_FPS as u16);
            let mut link = DeskLink { viewers: vec![watcher], ..Default::default() };
            let scanout = |link: &mut DeskLink, cx: &mut Cx, at: Vec2d, direct: bool| {
                link.owed_next = NextFrame::default();
                link.pointer_moved(cx, at, direct);
                link.owed_next != NextFrame::default()
            };
            assert!(scanout(&mut link, &mut cx, dvec2(100.0, 100.0), true), "over the stream");
            assert!(scanout(&mut link, &mut cx, dvec2(900.0, 100.0), true), "off it: the drawn cursor goes");
            assert!(!scanout(&mut link, &mut cx, dvec2(950.0, 120.0), true), "elsewhere: nothing to encode");
            assert!(!scanout(&mut link, &mut cx, dvec2(100.0, 100.0), false), "a cursor not drawn into the picture");
        }

        /// A move over the streamed screen reaches every viewer's session as the cursor's wire
        /// message, and one past its corner sends nothing: neither costs an allocation.
        #[cfg(not(all(target_arch = "wasm32", target_feature = "atomics")))]
        #[test]
        fn a_cursor_update_allocates_nothing() {
            for viewers in 1..=2 {
                let mut cx = Cx::new(Box::new(|_, _| {}));
                let st = cx.global::<CaptureState>();
                st.desktop_px = [640, 480];
                st.dpi = 1.0;
                let (watching, sent): (Vec<_>, Vec<_>) = (1..=viewers).map(|n| viewer(n, DEFAULT_FPS as u16)).unzip();
                let mut link = DeskLink { viewers: watching, ..Default::default() };
                link.pointer_moved(&mut cx, dvec2(900.0, 700.0), false);
                assert_eq!(link.cursor, Some((65535, 65535, 1, false)), "past the desktop's corner");
                assert!(link.viewers.iter().all(|v| v.feed.take_cursor().is_some()));
                let mut last = None;
                let allocations = crate::desk_link::test_alloc::measured(|| {
                    for i in 0..100 {
                        link.pointer_moved(&mut cx, dvec2(100.0 + i as f64, 100.0 + i as f64), false);
                        let (x, y, shape, visible) = link.cursor.unwrap();
                        assert!(visible && last != Some((x, y)));
                        last = Some((x, y));
                        for v in &link.viewers {
                            assert_eq!(v.feed.take_cursor(), Some(proto::cursor_message(x, y, shape, visible)));
                        }
                    }
                    link.pointer_moved(&mut cx, dvec2(900.0, 700.0), false);
                    assert!(link.viewers.iter().all(|v| v.feed.take_cursor().is_some()), "it left the screen");
                    for i in 0..100 {
                        link.pointer_moved(&mut cx, dvec2(900.0 + i as f64, 700.0), false);
                    }
                });
                assert_eq!(allocations, 0, "{viewers} viewers");
                assert!(link.viewers.iter().all(|v| v.feed.take_cursor().is_none()), "nothing changed for the viewers");
                assert!(sent.iter().all(|sent| sent.try_recv().is_err()), "a cursor never queues");
            }
        }

        /// The cursor's place follows the desktop's size, its dpi, the screen choice and monitors
        /// that changed places on a desktop of one size.
        #[test]
        fn the_cursor_follows_the_streamed_screens_place() {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let st = cx.global::<CaptureState>();
            st.desktop_px = [640, 480];
            st.dpi = 1.0;
            let mut link = DeskLink { viewers: vec![viewer(1, DEFAULT_FPS as u16).0], ..Default::default() };
            let x = |link: &mut DeskLink, cx: &mut Cx| {
                link.pointer_moved(cx, dvec2(480.0, 240.0), false);
                link.cursor.map(|(x, _, _, visible)| (x, visible))
            };
            // The right half of the desktop, as an inventory of two monitors gives it.
            let right_half = |link: &mut DeskLink| {
                link.screen = 1;
                link.streamed_rect = Some((([640, 480], 1), [320, 0, 320, 480]));
            };
            right_half(&mut link);
            assert_eq!(x(&mut link, &mut cx), Some((32767, true)), "over the second monitor");
            link.screen = 0;
            assert_eq!(x(&mut link, &mut cx), Some((49151, true)), "another screen was chosen");
            #[cfg(target_os = "linux")]
            {
                right_half(&mut link);
                assert_eq!(x(&mut link, &mut cx), Some((32767, true)));
                link.handle_event(&mut cx, &Event::LinuxDisplays);
                assert_eq!(x(&mut link, &mut cx), Some((49151, true)), "the monitors changed, the desktop's size did not");
            }
            cx.global::<CaptureState>().dpi = 0.5;
            assert_eq!(x(&mut link, &mut cx), Some((24575, true)), "half the pixels a point");
            cx.global::<CaptureState>().desktop_px = [1280, 960];
            assert_eq!(x(&mut link, &mut cx), Some((12287, true)), "the desktop grew");
        }

        #[test]
        fn cursor_names_are_in_the_wire_table() {
            use MouseCursor::*;
            let all = [
                Hidden, MouseCursor::Default, Crosshair, Hand, Arrow, Move, Text, Wait, Help, NotAllowed, Grab, Grabbing, NResize, NeResize, EResize,
                SeResize, SResize, SwResize, WResize, NwResize, NsResize, NeswResize, EwResize, NwseResize, ColResize, RowResize,
            ];
            for cursor in all {
                let name = cursor_name(cursor);
                assert_eq!(name, format!("{cursor:?}"));
                assert_eq!(proto::CURSOR_SHAPES[proto::cursor_index(name) as usize], name);
            }
        }

        /// A desktop frame that takes several still timers on the GPU gets no refinement, nor does
        /// the moment between it and the next frame; a desktop that is still gets one.
        #[test]
        fn a_refinement_waits_until_nothing_is_on_its_way() {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let mut link = DeskLink::default();
            assert!(!link.refine_due(&mut cx), "nobody watches");
            assert!(link.refine_timer.is_empty());
            cx.global::<CaptureState>().want = Some(Want {
                screen_px: [0, 0, 640, 480], stream: [640, 480], full_chroma: false,
                plan: TilePlan::WHOLE, hevc: false, sharp: false,
            });
            // Whether the timer refines, or else is running again.
            let due = |link: &mut DeskLink, cx: &mut Cx| {
                let was = link.refine_timer.0;
                let due = link.refine_due(cx);
                assert_eq!(due, link.refine_timer.0 == was, "a refinement put off is looked at again");
                due
            };
            let encoding = cx.global::<CaptureState>().hold_last();
            for _ in 0..3 {
                assert!(!due(&mut link, &mut cx), "a picture is in flight");
            }
            drop(encoding);
            assert!(!due(&mut link, &mut cx), "it ended only just now: the next frame may follow");
            cx.global::<CaptureState>().request_scanout(1);
            assert!(!due(&mut link, &mut cx), "a scanout is to be taken");
            cx.global::<CaptureState>().capture_scanout(1, 1.0);
            cx.global::<CaptureState>().owed = true;
            assert!(!due(&mut link, &mut cx), "a picture is owed");
            cx.global::<CaptureState>().owed = false;
            assert!(!due(&mut link, &mut cx));
            assert!(due(&mut link, &mut cx), "a whole wait with nothing on its way");
            assert!(due(&mut link, &mut cx), "a still desktop after a quick picture waits once");
        }

        #[test]
        fn resume_requests_one_key_frame_with_or_without_a_running_capture() {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            cx.global::<CaptureState>().desktop_px = [640, 480];
            let (first, _a) = viewer(1, DEFAULT_FPS as u16);
            let (second, _b) = viewer(2, DEFAULT_FPS as u16);
            second.feed.paused.store(true, Ordering::Release);
            let (encoder, jobs) = Encoder::tap();
            let mut link = DeskLink { fps: DEFAULT_FPS, viewers: vec![first, second], encoder: Some(encoder), ..Default::default() };
            link.limits.caps.set(EncoderCaps { engines: 1, tiles: false, full_chroma: false, hevc: false }).unwrap();
            link.limits.h264[0].set(Some([1920, 1080])).unwrap();
            link.rate.second(&proto::rate::Second { fps: DEFAULT_FPS, link_queued: true, ..Default::default() }, u32::MAX);
            let adapted = link.rate.kbps(u32::MAX);
            assert!(adapted < proto::rate::START_KBPS);
            link.session_messages(&mut cx, vec![ToUi::Control { session: 1, control: Control::Pause }]);
            assert!(jobs().is_empty());
            for session in [1, 2] {
                link.session_messages(&mut cx, vec![ToUi::Control { session, control: Control::Resume }]);
                assert!(matches!(jobs().as_slice(), [Job::Keyframe]));
                assert_eq!(link.rate.kbps(u32::MAX), adapted);
                assert_eq!(cx.global::<CaptureState>().want.unwrap().stream, [640, 480]);
            }
        }

        /// A session's first timeline line is its own: nothing the last session did after its
        /// last line, no frames drawn while only a paused viewer was here.
        #[test]
        fn a_new_watching_session_starts_its_timeline_from_zero() {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            cx.global::<CaptureState>().desktop_px = [640, 480];
            let (v, _sent) = viewer(1, DEFAULT_FPS as u16);
            v.feed.paused.store(true, Ordering::Release);
            let mut link = DeskLink { fps: DEFAULT_FPS, viewers: vec![v], ..Default::default() };
            link.limits.caps.set(EncoderCaps { engines: 1, tiles: false, full_chroma: false, hevc: false }).unwrap();
            link.limits.h264[0].set(Some([1920, 1080])).unwrap();
            // the last session's tail
            link.encode_stats.pictures.store(3, Ordering::Relaxed);
            link.encode_stats.refined.store(1, Ordering::Relaxed);
            (link.tl_frames, link.tl_captured, link.tl_congested_s, link.tl_idle) = (5, 2, 0.5, true);
            let st = cx.global::<CaptureState>();
            (st.held, st.held_behind, st.held_encoder) = (4, 2, 1);
            let draw = Event::Draw(DrawEvent::default());
            link.handle_event(&mut cx, &draw);
            assert_eq!(link.tl_frames, 5, "a paused viewer's frames count for no session");
            link.session_messages(&mut cx, vec![ToUi::Control { session: 1, control: Control::Resume }]);
            assert!(!link.timeline.is_empty());
            assert_eq!((link.encode_stats.pictures.load(Ordering::Relaxed), link.encode_stats.refined.load(Ordering::Relaxed)), (0, 0));
            assert_eq!((link.tl_frames, link.tl_captured, link.tl_congested_s, link.tl_idle), (0, 0, 0.0, false));
            let st = cx.global::<CaptureState>();
            assert_eq!((st.held, st.held_behind, st.held_encoder), (0, 0, 0));
            link.handle_event(&mut cx, &draw);
            assert_eq!(link.tl_frames, 1, "a watching viewer's frames count");
        }

        #[test]
        fn encoder_limits_are_per_codec_and_chroma_and_expire_on_gpu_reset() {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let mut link = DeskLink { fps: DEFAULT_FPS, ..Default::default() };
            let caps = EncoderCaps { engines: 2, tiles: true, full_chroma: true, hevc: true };
            link.limits.caps.set(caps).unwrap();
            link.limits.h264[0].set(Some([4096, 2160])).unwrap();
            link.limits.hevc[0].set(Some([8192, 4320])).unwrap();
            link.limits.hevc[1].set(None).unwrap();
            assert_eq!(link.limits.caps(), caps);
            assert_eq!(link.limits.max_size(StreamVideoCodec::H264, false), Some([4096, 2160]));
            assert_eq!(link.limits.max_size(StreamVideoCodec::Hevc, false), Some([8192, 4320]));
            assert_eq!(link.limits.max_size(StreamVideoCodec::Hevc, true), None);
            link.handle_event(&mut cx, &Event::GpuReset);
            assert!(link.limits.caps.get().is_none());
            assert!(link.limits.h264[0].get().is_none());
            assert!(link.limits.hevc.iter().all(|size| size.get().is_none()));
        }

        #[test]
        fn negotiate_hevc_with_a_420_encoder_and_compatible_viewers() {
            for pref in [pref::AUTO, pref::HEVC] {
                assert_eq!(choose_hevc(pref, true, true, || true), (true, None));
                assert_eq!(choose_hevc(pref, true, true, || false),
                    (false, Some("H.264: this GPU's encoder has no H.265")));
                assert!(!choose_hevc(pref, true, false, || true).0);
                assert!(!choose_hevc(pref, false, true, || true).0);
            }
            assert!(!choose_hevc(pref::H264, true, true, || true).0);
        }

        #[test]
        fn a_captured_pointer_is_told_to_viewers_and_ends_at_their_word() {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let (first, sent) = viewer(1, DEFAULT_FPS as u16);
            let mut link = DeskLink { fps: DEFAULT_FPS, viewers: vec![first], ..Default::default() };
            let told = |sent: &Receiver<Out>| sent.try_iter().filter_map(|o| match o { Out::PointerLock(l) => Some(l), _ => None }).collect::<Vec<_>>();
            let release = |link: &mut DeskLink, cx: &mut Cx| link.session_messages(cx, vec![ToUi::Control { session: 1, control: Control::ReleasePointerLock }]);
            link.pointer_lock_changed(true);
            link.pointer_lock_changed(true);
            assert_eq!(told(&sent), [true], "told once per change");
            release(&mut link, &mut cx);
            assert!(link.take_pointer_release(), "the viewer let go: the WM ends the capture");
            assert!(!link.take_pointer_release(), "once");
            link.pointer_lock_changed(false);
            assert_eq!(told(&sent), [false]);
            release(&mut link, &mut cx);
            assert!(!link.take_pointer_release(), "nothing captured: nothing to let go");
        }

        #[test]
        fn clipboard_acks_follow_each_viewers_write_order() {
            let mut first = ClipboardAcks::default();
            let mut second = ClipboardAcks::default();
            first.asked(1, 10);
            second.asked(2, 0);
            first.asked(3, 30);

            assert!(first.answered(3).next().is_none(), "the earlier write is still pending");
            assert!(first.answered(2).next().is_none(), "another viewer's reply cannot release a write");
            assert_eq!(second.answered(2).collect::<Vec<_>>(), [0], "the second viewer can paste immediately");
            assert!(first.answered(4).next().is_none(), "an unrelated clipboard read is ignored");
            assert_eq!(first.answered(1).collect::<Vec<_>>(), [10, 30], "both writes are acked in order");
            assert!(first.answered(3).next().is_none(), "each write is acked once");
        }
    }
}
