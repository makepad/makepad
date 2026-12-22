//! Session 0's text/pass renderer. No platform client, draw tree, widgets or Cx.
// Diagnostics never panic: std's print macros panic when a write fails (ENOSPC on the session
// log in a full tmpfs /tmp aborted a fleet Sandbox inside a lazy compile, 2026-10-23), so in this
// crate every print is a write whose error is dropped. Test builds keep std's captured macros.
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! eprintln {
    () => {{ use ::std::io::Write as _; let _ = ::std::io::stderr().write_all(b"\n"); }};
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stderr().write_fmt(format_args!("{}\n", format_args!($($t)+))); }};
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! eprint {
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stderr().write_fmt(format_args!($($t)+)); }};
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! println {
    () => {{ use ::std::io::Write as _; let _ = ::std::io::stdout().write_all(b"\n"); }};
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stdout().write_fmt(format_args!("{}\n", format_args!($($t)+))); }};
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! print {
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stdout().write_fmt(format_args!($($t)+)); }};
}

pub mod baremetal;
pub use makepad_boot_galaxy as galaxy;
#[cfg(feature = "desktop")]
mod caption;
#[cfg(feature = "desktop")]
mod document;
#[cfg(feature = "desktop")]
mod dump;
#[cfg(feature = "desktop")]
mod field;
mod gpu;
#[cfg(feature = "desktop")]
mod groups;
#[cfg(feature = "desktop")]
mod icon;
#[cfg(feature = "desktop")]
mod layer;
#[cfg(feature = "desktop")]
mod layout;
#[cfg(feature = "desktop")]
mod ring;
mod text;

pub use baremetal::{
    BootProgressChannel, BootProgressSnapshot, BootStage, GalaxyBootConfig, GalaxyBootScreen,
};
#[cfg(feature = "desktop")]
use document::{Program, BAKE, ERROR_BAND, FIELD, GLYPH, ICON, LATTICE, PIPE_BANK_SIZE, STARS};
#[cfg(feature = "desktop")]
use gpu::{DrawSite, InstanceBuffer, InstanceBuffers};
#[cfg(feature = "desktop")]
pub use groups::order as order_diagnostics;
#[cfg(feature = "desktop")]
pub use icon::Icon;
#[cfg(feature = "desktop")]
pub use ring::{
    ai_tip_text as ring_ai_tip, append_ai_note as ring_append_ai,
    format_elapsed as ring_format_elapsed, summary as ring_summary, AiState as RingAiState,
    AiStatus as RingAiStatus, Alert as RingAlert, Want as RingWant,
};
#[cfg(feature = "desktop")]
pub use layer::Want as LayerWant;
#[cfg(feature = "desktop")]
use makepad_hal::{
    backend_id, buffer_kind, clock_ns, dialect, event_tag, format, info_flags, input, lifecycle,
    pass_load, session::HOST, target, usage, window_kind, window_state, window_style, Attr, EventBuf, EventQueue,
    FrameMeta, Hal, HalEvent, HalInfo, Id, Pass, RawEvent,
};
use makepad_hal::CmdWriter;
#[cfg(feature = "desktop")]
use makepad_script::{id, LiveId};
#[cfg(feature = "desktop")]
pub use relax_base::{
    diag::Diagnostic,
    run_state::{HostUpdate, HostUpdatePhase, Mode, State},
};
#[cfg(feature = "desktop")]
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(feature = "desktop")]
pub const DEFAULT_DOCUMENT: &str = include_str!("../resources/boot.splash");

/// Shell/HAL data, in the same logical points as Geom and RawEvent coordinates.
/// Android's dpi factor is densityDpi / 160 (420 dpi -> 2.625 pixels/dp).
/// Insets are left, top, right, bottom: the union of cutout, bars and keyboard.
#[cfg(feature = "desktop")]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Environment {
    pub insets: [f32; 4],
    pub dark: Option<bool>,
    pub touch: bool,
    pub reduce_motion: bool,
}

#[cfg(feature = "desktop")]
impl Default for Environment {
    fn default() -> Self {
        Self {
            insets: [0.0; 4],
            dark: None,
            touch: cfg!(target_os = "android"),
            reduce_motion: false,
        }
    }
}

#[cfg(feature = "desktop")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Restart,
    Copy,
    Open,
    Dismiss,
    Resume(usize),
    Submit,
    Cancel,
    Select(usize),
    /// The window's close button: the run ends, as when the window is asked to close.
    Close,
    /// The caption's minimise button (`Boot::window_control`).
    Minimize,
    /// The caption's maximise / restore button (`Boot::window_control`).
    Maximize,
}

#[cfg(feature = "desktop")]
#[derive(Clone)]
pub struct Document {
    /// where it came from (diagnostics name it)
    pub path: PathBuf,
    pub source: Arc<str>,
    /// a package's own document (`package.metadata.makepad.bootloader`): edits of the file are
    /// shown live. The bundled one belongs to the binary: it is never read from or watched in
    /// a source tree (a tree of another build may hold a document in another format).
    pub live: bool,
}
#[cfg(feature = "desktop")]
impl Document {
    pub fn bundled() -> Self {
        Self {
            path: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/boot.splash"),
            source: DEFAULT_DOCUMENT.into(),
            live: false,
        }
    }
}

/// Input is interpreted by Relax itself, never by the document or renderer.
#[cfg(feature = "desktop")]
pub enum Event {
    KeyDown(RawEvent),
    Text(String),
    Input(RawEvent, Vec<u8>),
    DocumentErrors(Vec<Diagnostic>),
    /// A click on the JIT ring's dot (what the program is stopped on, or waits for): the run acts
    /// on the alert it shows. Only a press that began on the dot itself, once it showed fully,
    /// is one (the HAL gives the app a press while another that began elsewhere is down, a drag).
    RingPressed {
        /// the remote endpoint fed it (`input::MOD_INJECTED`), no person did
        injected: bool,
        /// how long the dot had shown
        shown: Duration,
    },
}

#[cfg(feature = "desktop")]
pub fn diagnostic_text(diagnostic: &Diagnostic) -> String {
    let mut text = if diagnostic.file.is_empty() {
        diagnostic.message.clone()
    } else {
        format!(
            "{}:{}:{} {}",
            diagnostic.file, diagnostic.line, diagnostic.col, diagnostic.message
        )
    };
    if let Some(item) = &diagnostic.item {
        text.push('\n');
        text.push_str(item);
    }
    for note in &diagnostic.notes {
        text.push_str("\nnote: ");
        text.push_str(note);
    }
    if let Some(help) = &diagnostic.suggestion {
        text.push_str("\nhelp: ");
        text.push_str(&help.message);
    }
    text
}

#[cfg(feature = "desktop")]
struct TextLine {
    run: Arc<text::Shaped>,
    position: [f32; 2],
    style: document::Line,
    fixed: bool,
}

#[cfg(feature = "desktop")]
struct Card {
    rect: [f32; 4],
    action: Action,
    /// the card's look (document `error_band.accent`): 0 follow-on, 1 root cause or panic,
    /// 2 a member row of a folded group, 3 a button, 4 a window button of the caption
    accent: f32,
    /// the list entries the card shows: it is drawn selected while one of them is
    members: std::ops::Range<usize>,
    fixed: bool,
}

#[cfg(feature = "desktop")]
#[derive(Default)]
struct Layout {
    panel: [f32; 4],
    /// the halted view's frame (the whole window, over the app too) and the region its galaxy
    /// is drawn in
    frame: [f32; 4],
    galaxy: [f32; 4],
    clip: [f32; 4],
    text: Vec<TextLine>,
    text_ends: Vec<f32>,
    fixed_text: Vec<TextLine>,
    cards: Vec<Card>,
    icon: Option<[f32; 4]>,
    icon_fixed: bool,
    content_height: f32,
}

#[cfg(feature = "desktop")]
struct Renderer {
    active: Option<Program>,
    pending: Option<Program>,
    generation: u32,
    text: text::Text,
    layout: Layout,
    dirty: bool,
    redraw: bool,
    began: Instant,
    input: Option<String>,
    selected: usize,
    reveal_selection: bool,
    scroll: f32,
    dialect: u32,
    bundled: bool,
    clear_errors_on_install: bool,
    icon_aspect: Option<f32>,
    pressed: Option<Action>,
    /// the caption's window button under the pointer
    hovered: Option<Action>,
    layout_revision: u64,
    presented_revision: u64,
    presented_scroll: f32,
    field: field::Field,
    layer: layer::Layer,
    instances: InstanceBuffers,
}

#[cfg(feature = "desktop")]
pub struct Boot {
    window: Option<Id>,
    geometry: [f32; 4],
    dpi: f32,
    frame: u64,
    queue: EventQueue,
    events: Vec<Event>,
    state: State,
    renderer: Option<Renderer>,
    overlay: Option<[f32; 4]>,
    environment: Environment,
    /// `measure_input`: how long each native input event of the window waited, from the window
    /// system's push to this session's answer (event tag, ns)
    latencies: Option<Vec<(u16, u64)>>,
    /// the last turn: ns its pump took beyond the asked timeout, ns its present took
    turn_parts: (u64, u64),
    /// the last turn drew the window's frame
    turn_drew: bool,
    dump: Option<dump::Dump>,
    /// the app has the window: the field is drawn offscreen (a dump with `RELAX_BOOT_HOLD`)
    offscreen: bool,
    /// `RELAX_BOOT_STATS=1`: the HAL's GPU time of the boot session's frames, printed as it goes
    gpu: bool,
    /// (frames, ns) of the boot session's GPU time at the last print
    gpu_last: (u64, u64),
    /// the backend composes a window layer over a lent window (`info_flags::WINDOW_LAYERS`)
    layers: bool,
    /// the window system composites badges over the window (`info_flags::WINDOW_BADGES`)
    badges: bool,
    /// the window system paces the window's frames (`info_flags::DISPLAY_CLOCK`)
    display_clock: bool,
    /// the window's display beats so far (its `FrameReady`s, asked for by `ask_beat`), and when
    /// the next one was asked for; the last turn brought a beat
    beats: u64,
    beat_asked: Option<Instant>,
    beat_fresh: bool,
    /// the window is lent to the app (`lent`)
    lent: bool,
    /// when the newest beat's frame shows (`clock_ns`), and the one the window's frame
    /// (`present`) and the start screen over the app (`veil`) last drew on: the field's frames
    /// go a frame period apart on the display's own clock (`beat_due`)
    beat_ns: u64,
    shown_ns: u64,
    veil_shown_ns: u64,
    /// the beat the start screen over the app (`veil`) last drew on
    veil_beat: u64,
    /// a badge frame that may show with the app's frame (it rides it), until its `FrameDone`:
    /// the beats go on until it showed
    unshown: Option<u64>,
    /// the JIT ring in the running app's caption
    ring: ring::Ring,
    /// the ring's badge takes a click (`window_style::BADGE_PRESS`): while a dot shows fully
    /// (`Ring::takes_press`)
    ring_button: bool,
    /// this run goes on from the start screen of the run before it (`continues_start_screen`)
    continues: bool,
    /// the start screen over the app in the window's badge layer, at this opacity (`veil`)
    veil: Option<f32>,
    veil_next: Instant,
    /// this run's restart has begun (`start_screen_anew`): the only time the start screen says so
    restart_begun: bool,
    /// the window's chrome as the platform reports it: the caption strip follows it
    chrome: caption::Chrome,
    /// the window has focus (the caption's traffic lights grey without it)
    focused: bool,
    /// under a makepad WM: its sheet's caption, as the app's caption draws it
    caption_look: Option<makepad_hal::HostCaption>,
    /// the title the app gave its window (the lent window's), once it did
    app_title: Option<String>,
    /// the backend replaces a lost GPU device (`info_flags::DEVICE_RESET`): a loss is waited out
    recovers: bool,
    /// the GPU device is lost and not replaced yet: nothing is drawn until the HAL's
    /// `DeviceReset`, as an app draws nothing then (`Cx::gpu_device_lost`)
    device_lost: bool,
    /// the window's icon (`icon`), uploaded again on a new device
    icon: Option<Icon>,
    /// the program whose `ignition_lattice` filled the noise lattice (`LATTICE_TEXTURE`) on this
    /// device (its pipe's id): none, it is filled before the next frame's draws
    lattice: Option<Id>,
}

#[cfg(feature = "desktop")]
impl Boot {
    /// Session 0 serves hosted programs even when they never need a window.
    pub fn new(info: HalInfo, state: State, geometry: [f32; 4]) -> Self {
        let mut boot = Self {
            window: None,
            geometry,
            dpi: if info.dpi.is_finite() && info.dpi > 0.0 {
                info.dpi
            } else {
                1.0
            },
            frame: 0,
            queue: EventQueue::new(),
            events: Vec::new(),
            state,
            renderer: None,
            overlay: None,
            environment: Environment::default(),
            latencies: None,
            turn_parts: (0, 0),
            turn_drew: false,
            dump: dump::Dump::from_env(),
            offscreen: false,
            gpu: std::env::var_os("RELAX_BOOT_STATS").is_some(),
            gpu_last: (0, 0),
            layers: info.flags & info_flags::WINDOW_LAYERS != 0,
            badges: info.flags & info_flags::WINDOW_BADGES != 0,
            display_clock: info.flags & info_flags::DISPLAY_CLOCK != 0,
            beats: 0,
            beat_asked: None,
            beat_fresh: false,
            lent: false,
            beat_ns: 0,
            shown_ns: 0,
            veil_shown_ns: 0,
            veil_beat: 0,
            unshown: None,
            ring: ring::Ring::new(),
            ring_button: false,
            continues: false,
            veil: None,
            veil_next: Instant::now(),
            restart_begun: false,
            chrome: caption::Chrome {
                client: info.flags & info_flags::CLIENT_CHROME != 0,
                // under a makepad WM the window's controls are its family's, as the app's caption
                // draws them (`turn` follows the WM's style changes)
                hosted: (info.flags & info_flags::WM_HOSTED != 0)
                    .then(|| makepad_hal::host_window_controls().unwrap_or(makepad_hal::WindowControls::None)),
                ..Default::default()
            },
            focused: true,
            caption_look: None,
            app_title: None,
            recovers: info.flags & info_flags::DEVICE_RESET != 0,
            device_lost: false,
            icon: None,
            lattice: None,
        };
        if let Some(chrome) = boot.dump.as_ref().and_then(|d| d.chrome) {
            boot.chrome = chrome;
        }
        boot
    }

    /// An `exact` launch size (`MAKEPAD_WINDOW`) bypasses display fitting and fixes the rect
    /// through adoption. A `remembered` rect stands unless the app requests a position and size.
    /// With the default rect, the app can request a size alone or both a position and a size.
    pub fn open_window(&mut self, info: HalInfo, document: Document, exact: bool, remembered: bool) -> Result<(), String> {
        // A backend without a shader dialect has no native HAL window to draw into.
        // In particular Linux/Windows do not manufacture a clear-only fake window.
        if info.backend == backend_id::HEADLESS || info.dialect == dialect::NONE {
            return Ok(());
        }
        let compiled = self.compile(&document, info.dialect)?;
        let mut writer = CmdWriter::new(HOST);
        let window = self.window_create(&mut writer, exact, remembered);
        let renderer = Self::renderer_create(&mut writer, info.dialect, compiled)?;
        Hal::global().submit(&writer.buf());
        self.window = Some(window);
        self.renderer = Some(renderer);
        Ok(())
    }

    /// The window with nothing to draw into it: a launch whose app presents at once shows no
    /// load screen. `open_renderer` follows once the host has something of its own to show.
    pub fn open_window_bare(&mut self, info: HalInfo, exact: bool, remembered: bool) {
        if info.backend == backend_id::HEADLESS || info.dialect == dialect::NONE {
            return;
        }
        let mut writer = CmdWriter::new(HOST);
        let window = self.window_create(&mut writer, exact, remembered);
        Hal::global().submit(&writer.buf());
        self.window = Some(window);
    }

    /// What `open_window` makes besides the window, for one opened bare.
    pub fn open_renderer(&mut self, info: HalInfo, document: Document) -> Result<(), String> {
        if self.window.is_none() || self.renderer.is_some() {
            return Ok(());
        }
        let compiled = self.compile(&document, info.dialect)?;
        let mut writer = CmdWriter::new(HOST);
        let renderer = Self::renderer_create(&mut writer, info.dialect, compiled)?;
        Hal::global().submit(&writer.buf());
        self.renderer = Some(renderer);
        Ok(())
    }

    /// The document's program, whether it is the bundled one, and whether installing it
    /// clears the document's errors.
    fn compile(&mut self, document: &Document, dialect: u32) -> Result<(Program, bool, bool), String> {
        Ok(match Program::compile(document, dialect, 0, 1) {
            Ok(program) => (program, document.source.as_ref() == DEFAULT_DOCUMENT, true),
            Err(errors) => {
                self.events.push(Event::DocumentErrors(errors));
                (
                    Program::compile(&Document::bundled(), dialect, 0, 1).map_err(
                        |errors| {
                            errors
                                .iter()
                                .map(diagnostic_text)
                                .collect::<Vec<_>>()
                                .join("\n")
                        },
                    )?,
                    true,
                    false,
                )
            }
        })
    }

    fn window_create(&self, writer: &mut CmdWriter, exact: bool, remembered: bool) -> Id {
        use makepad_hal::session::HostGeom;
        let host_geom = if exact { HostGeom::Fixed } else if remembered { HostGeom::Remembered } else { HostGeom::Open };
        let geometry = self.geometry;
        let window = Hal::global().with_world(|world| world.host_window(geometry, host_geom));
        let style = if exact { window_style::EXACT_SIZE } else { 0 };
        writer.window_create(window, window_kind::NORMAL | style, Id::NONE, geometry, false);
        writer.str_def(1, self.state.app.as_bytes());
        writer.window_title(window, 1);
        window
    }

    fn renderer_create(writer: &mut CmdWriter, dialect: u32, compiled: (Program, bool, bool)) -> Result<Renderer, String> {
        let (program, bundled, clear_errors_on_install) = compiled;
        let (vertices, indices) = quad();
        writer.buffer_create(
            gpu::VERTICES,
            buffer_kind::VERTEX,
            vertices.len() as u64,
            Attr::default(),
        );
        writer.buffer_create(
            gpu::INDICES,
            buffer_kind::INDEX,
            indices.len() as u64,
            Attr::default(),
        );
        upload_quad(writer);
        writer.texture_create(
            LATTICE_TEXTURE,
            usage::RENDER_TARGET | usage::SAMPLED,
            format::R16F,
            LATTICE_SIZE,
            LATTICE_SIZE,
            [1, 1],
            Attr::default(),
        );
        let text = text::Text::new(writer)?;
        program.create(writer, dialect);
        Ok(Renderer {
            active: None,
            pending: Some(program),
            generation: 1,
            text,
            layout: Layout::default(),
            dirty: true,
            redraw: true,
            began: Instant::now(),
            input: None,
            selected: 0,
            reveal_selection: false,
            scroll: 0.0,
            dialect,
            bundled,
            clear_errors_on_install,
            icon_aspect: None,
            pressed: None,
            hovered: None,
            layout_revision: 0,
            presented_revision: 0,
            presented_scroll: 0.0,
            field: field::Field::new(),
            layer: layer::Layer::new(),
            instances: InstanceBuffers::new(),
        })
    }

    pub fn window(&self) -> Option<Id> {
        self.window
    }

    /// The window goes and the run stays: its `Closed` is no longer this window's and ends nothing.
    /// False for a WM's tile, which stays: the WM ends the process with its tile (`Kill`).
    pub fn close_window(&mut self) -> bool {
        if self.chrome.hosted.is_some() {
            return false;
        }
        self.layer(None, 0, false);
        let Some(window) = self.window.take() else { return true };
        let mut writer = CmdWriter::new(HOST);
        if let Some(renderer) = &mut self.renderer {
            renderer.field.release(&mut writer);
        }
        if let Some(badge) = self.ring.window.take() {
            writer.window_close(badge);
            self.ring.hovered = None;
        }
        writer.window_close(window);
        if let Some(renderer) = &mut self.renderer {
            renderer.instances.release(&mut writer);
        }
        Hal::global().submit(&writer.buf());
        true
    }

    /// Hides the window, or shows it again: a WM's tile the run keeps for a tray app (`close_window`
    /// cannot close it), which the WM shows as a minimised tile while it is hidden.
    pub fn hide_window(&mut self, hidden: bool) {
        if hidden {
            self.layer(None, 0, false);
        }
        let Some(window) = self.window else { return };
        let mut writer = CmdWriter::new(HOST);
        if let (true, Some(renderer)) = (hidden, &mut self.renderer) {
            renderer.field.release(&mut writer);
        }
        writer.window_state(window, if hidden { window_state::HIDE } else { window_state::SHOW });
        Hal::global().submit(&writer.buf());
    }

    pub fn events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    pub fn environment(&mut self, mut environment: Environment) {
        environment.insets = environment
            .insets
            .map(|v| if v.is_finite() { v.max(0.0) } else { 0.0 });
        if self.environment != environment {
            self.environment = environment;
            if let Some(renderer) = &mut self.renderer {
                renderer.dirty = true;
            }
        }
    }

    pub fn icon(&mut self, icon: Icon) {
        if let Some(renderer) = &mut self.renderer {
            let mut writer = CmdWriter::new(HOST);
            icon.upload(&mut writer);
            renderer.icon_aspect = Some(icon.aspect());
            renderer.dirty = true;
            Hal::global().submit(&writer.buf());
            self.icon = Some(icon);
        }
    }

    /// `DeviceReset`: the HAL made a new GPU device and kept every id (it rebuilt the pipelines
    /// and restored the glyph atlas); what this session uploaded is gone, so it is uploaded
    /// again and the window paints again, as an app's session does (`Cx::hal_device_reset`).
    fn device_reset(&mut self, generation: u32) {
        eprintln!("relax: GPU device {generation} is up; the run window uploads and paints again");
        self.device_lost = false;
        let Some(renderer) = &mut self.renderer else { return };
        let mut writer = CmdWriter::new(HOST);
        upload_quad(&mut writer);
        renderer.instances.restore(&mut writer);
        if let Some(icon) = &self.icon {
            icon.fill(&mut writer);
        }
        // the field's instances are written again from nothing by its next frame, the lattice
        // filled again before it
        renderer.field.device_reset();
        self.lattice = None;
        renderer.layer.blurred = None;
        renderer.dirty = true;
        renderer.redraw = true;
        Hal::global().submit(&writer.buf());
        let now = Instant::now();
        self.shown_ns = 0;
        self.veil_shown_ns = 0;
        self.veil_next = now;
        self.ring.next_frame = now;
    }

    pub fn layout_revision(&self) -> u64 {
        self.renderer.as_ref().map_or(0, |r| r.layout_revision)
    }

    pub fn hit_test(&self, point: [f32; 2]) -> Option<Action> {
        let renderer = self.renderer.as_ref()?;
        if renderer.dirty
            || renderer.layout_revision != renderer.presented_revision
            || renderer.scroll != renderer.presented_scroll
        {
            return None;
        }
        renderer
            .layout
            .visible_cards(renderer.scroll)
            .rev()
            .find_map(|card| {
                let mut rect = card.rect;
                if !card.fixed {
                    if !contains(renderer.layout.clip, point) {
                        return None;
                    }
                    rect[1] -= renderer.scroll;
                }
                contains(rect, point).then_some(card.action)
            })
    }

    pub fn scrollable_at(&self, point: [f32; 2]) -> bool {
        self.renderer
            .as_ref()
            .is_some_and(|r| contains(r.layout.clip, point))
    }

    /// What a press at `point` starts, the window system's caption question (`DragQuery`): the
    /// window's move where the boot screen does not take the press itself -- off every card,
    /// and off the scroll area while its content overflows (a press there scrolls). The window
    /// has no system caption bar, so this is the only way it moves.
    pub fn drag_answer(&self, point: [f32; 2]) -> u32 {
        let Some(renderer) = &self.renderer else {
            return input::drag_query::CAPTION;
        };
        let layout = &renderer.layout;
        let on_card = layout.visible_cards(renderer.scroll).any(|card| {
            let mut rect = card.rect;
            if !card.fixed {
                if !contains(layout.clip, point) {
                    return false;
                }
                rect[1] -= renderer.scroll;
            }
            contains(rect, point)
        });
        let scrolls = layout.content_height > layout.clip[3] && contains(layout.clip, point);
        if on_card || scrolls {
            input::drag_query::CLIENT
        } else {
            input::drag_query::CAPTION
        }
    }

    /// Records from now on how long each native input event waited for this session
    /// (`take_latencies`): the run's boot probe.
    pub fn measure_input(&mut self) {
        self.latencies.get_or_insert_with(Vec::new);
    }

    pub fn take_latencies(&mut self) -> Vec<(u16, u64)> {
        self.latencies.as_mut().map(std::mem::take).unwrap_or_default()
    }

    pub fn press(&mut self, action: Option<Action>) {
        if let Some(renderer) = &mut self.renderer {
            if renderer.pressed != action {
                renderer.pressed = action;
                renderer.redraw = true;
            }
        }
    }

    /// The pointer is at `point` (`None`: it left the window): the caption's window button under
    /// it shows its hover.
    pub fn hover(&mut self, point: Option<[f32; 2]>) {
        let caption = self.caption();
        if let Some(renderer) = &mut self.renderer {
            let hovered = point.and_then(|p| caption.button_at(p));
            if renderer.hovered != hovered {
                renderer.hovered = hovered;
                renderer.redraw = true;
            }
        }
    }

    /// The caption's minimise and maximise / restore buttons: the window's state changes.
    pub fn window_control(&mut self, action: Action) {
        let Some(window) = self.window else { return };
        let state = match action {
            Action::Minimize => window_state::MINIMIZE,
            Action::Maximize if self.chrome.state == window_state::MAXIMIZE => window_state::RESTORE,
            Action::Maximize => window_state::MAXIMIZE,
            _ => return,
        };
        let mut writer = CmdWriter::new(HOST);
        writer.window_state(window, state);
        Hal::global().submit(&writer.buf());
    }

    /// The caption strip the window has now.
    fn caption(&self) -> caption::Caption {
        let mut caption = self.chrome.caption(self.geometry[2], self.environment.touch);
        caption.title = self.app_title.clone();
        caption.ink = caption::TITLE;
        caption.size = 10.0;
        // under a makepad WM: the app's own caption, from the WM's sheet
        if let (Some(_), Some(look)) = (self.chrome.hosted, self.caption_look) {
            let (bar, ink) = if self.focused { (look.bar, look.ink) } else { (look.bar_unfocused, look.ink_unfocused) };
            caption.ground = Some(rgba(bar));
            caption.ink = rgba(ink);
            caption.button_ink = rgba(look.button);
            // widgets' points as the document's pixels (96 / 72)
            if look.size > 0.0 {
                caption.size = look.size * 96.0 / 72.0;
            }
        }
        caption
    }

    pub fn reload(&mut self, document: Document) {
        self.replace_document(document, true);
    }

    fn replace_document(&mut self, document: Document, clear_errors: bool) {
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        renderer.generation += 1;
        let bank = renderer.active.as_ref().map_or(0, |p| {
            if p.pipes[0].id.index == 0 {
                PIPE_BANK_SIZE
            } else {
                0
            }
        });
        match Program::compile(&document, renderer.dialect, bank, renderer.generation) {
            Ok(program) => {
                let mut writer = CmdWriter::new(HOST);
                if let Some(old) = renderer.pending.take() {
                    old.destroy(&mut writer);
                }
                renderer.bundled = document.source.as_ref() == DEFAULT_DOCUMENT;
                program.create(&mut writer, renderer.dialect);
                renderer.pending = Some(program);
                renderer.clear_errors_on_install = clear_errors;
                Hal::global().submit(&writer.buf());
            }
            Err(errors) => {
                // A newer invalid edit supersedes any earlier pending reload.
                // At startup, keep the only renderable document as the fallback.
                if renderer.active.is_some() {
                    if let Some(old) = renderer.pending.take() {
                        let mut writer = CmdWriter::new(HOST);
                        old.destroy(&mut writer);
                        Hal::global().submit(&writer.buf());
                    }
                }
                renderer.clear_errors_on_install = false;
                self.events.push(Event::DocumentErrors(errors));
            }
        }
    }

    pub fn update(&mut self, state: State) {
        if state.mode != Mode::Overlay {
            self.set_overlay(None);
        }
        if let Some(renderer) = &mut self.renderer {
            if state.elapsed < self.state.elapsed {
                renderer.began = Instant::now() - if self.continues { field::WARP } else { Duration::ZERO };
                renderer.scroll = 0.0;
                renderer.field.reset();
            }
            renderer.dirty |= state.mode != self.state.mode
                || state.app != self.state.app
                || state.phase != self.state.phase
                || state.done != self.state.done
                || state.total != self.state.total
                || state.current != self.state.current
                || state.warm != self.state.warm
                || state.domain != self.state.domain
                || state.parked != self.state.parked
                || state.can_retry != self.state.can_retry
                || state.can_restart != self.state.can_restart
                || state.host_update != self.state.host_update
                || !Arc::ptr_eq(&state.diagnostics, &self.state.diagnostics);
        }
        self.state = state;
    }

    pub fn choose(&mut self, diagnostic: usize) {
        if let Some(renderer) = &mut self.renderer {
            // the selection changes the text (a folded group shows its selected member)
            renderer.dirty |= renderer.selected != diagnostic;
            renderer.selected = diagnostic;
            renderer.redraw = true;
        }
    }

    pub fn select(&mut self, diagnostic: usize) {
        self.choose(diagnostic);
        if let Some(renderer) = &mut self.renderer {
            // a selected member of a folded group may not have a row yet: lay out again
            renderer.dirty = true;
            renderer.reveal_selection = true;
        }
    }

    pub fn scroll(&mut self, pages: f32) {
        let height = self.renderer.as_ref().map_or(0.0, |r| r.layout.clip[3]);
        self.scroll_points(pages * height);
    }

    pub fn scroll_points(&mut self, points: f32) {
        if let Some(renderer) = &mut self.renderer {
            let max = (renderer.layout.content_height - renderer.layout.clip[3]).max(0.0);
            renderer.scroll = (renderer.scroll + points).clamp(0.0, max);
            renderer.redraw = true;
        }
    }

    pub fn input(&mut self, input: Option<String>) {
        if let Some(renderer) = &mut self.renderer {
            if renderer.input.is_some() != input.is_some() {
                if let Some(window) = self.window {
                    let mut writer = CmdWriter::new(HOST);
                    if input.is_some() {
                        writer.ime_show(window, renderer.layout.panel, 0);
                    } else {
                        writer.ime_hide(window);
                    }
                    Hal::global().submit(&writer.buf());
                }
            }
            renderer.input = input;
            renderer.dirty = true;
        }
    }

    fn set_overlay(&mut self, rect: Option<[f32; 4]>) {
        if self.overlay == rect {
            return;
        }
        self.overlay = rect;
        if rect.is_some() {
            // a panel replaces the window layer (the HAL keeps one overlay per window)
            if let Some(renderer) = &mut self.renderer {
                if renderer.layer.on {
                    renderer.layer.on = false;
                    renderer.layer.set(None);
                }
            }
        }
        if let Some(window) = self.window {
            let mut writer = CmdWriter::new(HOST);
            writer.window_overlay(window, rect.is_some(), rect.unwrap_or_default(), Id::NONE, false);
            if rect.is_some()
                && self
                    .renderer
                    .as_ref()
                    .is_some_and(|renderer| renderer.input.is_none())
            {
                writer.ime_hide(window);
            }
            Hal::global().submit(&writer.buf());
        }
    }

    pub fn turn(&mut self, timeout_ns: u64, present: bool) -> bool {
        if let Some(dark) = makepad_hal::host_dark() {
            let mut environment = self.environment;
            environment.dark = Some(dark);
            self.environment(environment);
        }
        if self.chrome.hosted.is_some() && !self.dump.as_ref().is_some_and(|d| d.chrome.is_some()) {
            let controls = Some(makepad_hal::host_window_controls().unwrap_or(makepad_hal::WindowControls::None));
            let look = makepad_hal::host_caption();
            if self.chrome.hosted != controls || self.caption_look != look {
                self.chrome.hosted = controls;
                self.caption_look = look;
                if let Some(renderer) = &mut self.renderer {
                    renderer.dirty = true;
                }
            }
        }
        // the app's title for the caption, as soon as the app names its window
        let title = self.window.and_then(|window| {
            Hal::global().with_world(|w| w.session(HOST).and_then(|s| s.windows.get(HOST, window).ok()).and_then(|w| w.val.app_title.clone()))
        }).filter(|t| !t.is_empty());
        if title != self.app_title {
            self.app_title = title;
            if let Some(renderer) = &mut self.renderer {
                renderer.dirty = true;
            }
        }
        let hal = Hal::global();
        // paced by the display: the window's frame draws on a beat (`beat_due`), each beat asked
        // for as the last one came
        let paced = self.paced();
        if present && paced && self.presents().is_some() {
            self.ask_beat();
        }
        let beats = self.beats;
        // Pump backend completions, then take session 0's owned queue. A zero-cap
        // pump leaves the events queued. Taking the arena avoids truncating large
        // diagnostics/pastes at an arbitrary EventStore capacity.
        let pumped = Instant::now();
        hal.pump(
            timeout_ns,
            &mut EventBuf {
                session: HOST,
                events: std::ptr::null_mut(),
                cap: 0,
                arena: std::ptr::null_mut(),
                arena_cap: 0,
                arena_len: 0,
            },
        );
        let over = (pumped.elapsed().as_nanos() as u64).saturating_sub(timeout_ns);
        self.turn_parts = (over, 0);
        self.turn_drew = false;
        let mut queue = std::mem::take(&mut self.queue);
        let live = hal.with_world(|world| {
            let Some(session) = world.session_mut(HOST) else {
                return false;
            };
            std::mem::swap(&mut queue, &mut session.events);
            true
        });
        if !live {
            eprintln!("relax: the boot window ends: its HAL session is gone");
            return false;
        }
        let mut alive = true;
        let mut reset = None;
        let mut drag_queries = Vec::new();
        let window = self.window;
        let mut latencies = self.latencies.take();
        queue.drain_with(|mut raw, payload| {
            raw.data.off = 0;
            let Some(event) = raw.decode(payload) else {
                return;
            };
            // a drag query counts when it is answered (below)
            if let Some(latencies) = latencies
                .as_mut()
                .filter(|_| Some(raw.window) == window && raw.tag != event_tag::DragQuery)
            {
                latencies.push((raw.tag, clock_ns().saturating_sub(raw.time_ns)));
            }
            if let Some(renderer) = &mut self.renderer {
                match renderer.text.event(&event) {
                    Ok(changed) => renderer.redraw |= changed,
                    Err(error) => {
                        eprintln!("relax: {error}");
                        eprintln!("relax: the boot window ends: its text renderer failed");
                        alive = false;
                    }
                }
            }
            match event {
                HalEvent::MouseDown { window, .. }
                | HalEvent::MouseMove { window, .. }
                | HalEvent::MouseUp { window, .. }
                | HalEvent::MouseLeave { window, .. }
                | HalEvent::Scroll { window, .. }
                | HalEvent::Touch { window, .. }
                | HalEvent::Focus { window, .. }
                    if Some(window) == self.window =>
                {
                    if let HalEvent::Focus { focused, .. } = &event {
                        let focused = *focused;
                        if self.focused != focused {
                            self.focused = focused;
                            // the caption's title ink and ground follow focus
                            if let Some(renderer) = &mut self.renderer {
                                renderer.dirty = true;
                            }
                        }
                    }
                    self.events.push(Event::Input(raw, payload.to_vec()));
                }
                HalEvent::MouseDown { window, x, y, mods, .. } if Some(window) == self.ring.window => {
                    // the ring answers the click in its next frame, now
                    self.ring.next_frame = Instant::now();
                    if ring::Ring::on_dot(self.ring.placed, [x as f32, y as f32]) {
                        let shown = self.ring.dot_age().unwrap_or_default();
                        self.events.push(Event::RingPressed { injected: mods & input::MOD_INJECTED != 0, shown })
                    } else {
                        eprintln!("relax: a press beside the ring's dot, not on it: nothing happens");
                    }
                }
                HalEvent::MouseMove { window, .. } | HalEvent::MouseLeave { window, .. }
                    if Some(window) == self.ring.window =>
                {
                    self.ring_pointer(&event)
                }
                HalEvent::KeyDown { window, .. } if Some(window) == self.window => {
                    self.events.push(Event::KeyDown(raw))
                }
                HalEvent::DragQuery { window, x, y } if Some(window) == self.window => {
                    drag_queries.push((window, [x as f32, y as f32], raw.time_ns))
                }
                HalEvent::Text { window, text, .. } if Some(window) == self.window => self
                    .events
                    .push(Event::Text(String::from_utf8_lossy(text).into_owned())),
                HalEvent::Ime {
                    window,
                    kind: makepad_hal::input::ime::COMMIT,
                    text,
                    ..
                } if Some(window) == self.window => self
                    .events
                    .push(Event::Text(String::from_utf8_lossy(text).into_owned())),
                HalEvent::Geom {
                    window,
                    x,
                    y,
                    w,
                    h,
                    dpi,
                    state,
                } if Some(window) == self.window => {
                    self.geometry = [x as f32, y as f32, w as f32, h as f32];
                    self.chrome.state = state;
                    if dpi.is_finite() && dpi > 0.0 {
                        self.dpi = dpi;
                    }
                    if let Some(renderer) = &mut self.renderer {
                        renderer.dirty = true;
                    }
                }
                HalEvent::Chrome { window, x, y, w, h, .. } if Some(window) == self.window => {
                    let native = [x as f32, y as f32, w as f32, h as f32];
                    let native = if native.iter().all(|v| v.is_finite()) { native } else { [0.0; 4] };
                    let fixed = self.dump.as_ref().is_some_and(|d| d.chrome.is_some());
                    if self.chrome.native != native && !fixed {
                        if self.dump.is_some() {
                            eprintln!("relax: boot window chrome: native window buttons at {native:?}");
                        }
                        self.chrome.native = native;
                        if let Some(renderer) = &mut self.renderer {
                            renderer.dirty = true;
                        }
                    }
                }
                HalEvent::Display { window, dpi, .. } if Some(window) == self.window => {
                    if dpi.is_finite() && dpi > 0.0 {
                        self.dpi = dpi;
                    }
                    if let Some(renderer) = &mut self.renderer {
                        renderer.dirty = true;
                    }
                }
                HalEvent::PipelineReady { pipeline } => {
                    if let Some(renderer) = &mut self.renderer {
                        if let Some(program) = &mut renderer.pending {
                            for pipe in &mut program.pipes {
                                if pipe.id == pipeline {
                                    pipe.ready = true;
                                }
                            }
                        }
                    }
                }
                HalEvent::PipelineFailed { pipeline, log } => {
                    let Some(renderer) = &mut self.renderer else {
                        return;
                    };
                    if renderer
                        .pending
                        .as_ref()
                        .is_some_and(|p| p.pipes.iter().any(|p| p.id == pipeline))
                    {
                        let program = renderer.pending.take().unwrap();
                        let mut writer = CmdWriter::new(HOST);
                        program.destroy(&mut writer);
                        hal.submit(&writer.buf());
                        self.events.push(Event::DocumentErrors(vec![Diagnostic::new(
                            "codegen",
                            program.path.to_string_lossy(),
                            1,
                            1,
                            String::from_utf8_lossy(log),
                        )]));
                        if renderer.active.is_none() {
                            if renderer.bundled {
                                eprintln!("relax: the boot window ends: its own document's pipeline failed ({})", String::from_utf8_lossy(log));
                                alive = false;
                            } else {
                                self.replace_document(Document::bundled(), false);
                            }
                        }
                    }
                }
                HalEvent::Readback { req, rect, lease, .. } => {
                    // SAFETY: this process pumped the event and takes its lease once.
                    let pixels = unsafe { makepad_hal::lease::Held::from_payload(lease) };
                    if let Some(dump) = &mut self.dump {
                        dump.ready(req, rect, pixels.as_deref().unwrap_or(&[]));
                    }
                }
                HalEvent::FrameReady { window, next_ns } if Some(window) == self.window => {
                    self.beats += 1;
                    self.beat_asked = None;
                    // (a backend without a display time for the beat: its arrival)
                    self.beat_ns = if next_ns != 0 { next_ns } else { clock_ns() };
                }
                HalEvent::FrameDone { window, frame, .. } if Some(window) == self.window => {
                    if self.unshown.is_some_and(|serial| frame >= serial) {
                        self.unshown = None;
                    }
                }
                HalEvent::CloseRequested { window } if Some(window) == self.window => {
                    eprintln!("relax: the boot window ends: the window was asked to close");
                    alive = false
                }
                HalEvent::Closed { window } if Some(window) == self.window => {
                    eprintln!("relax: the boot window ends: the window was closed");
                    alive = false
                }
                HalEvent::Lifecycle {
                    kind: lifecycle::QUIT_REQUESTED | lifecycle::SHUTDOWN,
                } => {
                    eprintln!("relax: the boot window ends: the system asked the app to quit");
                    alive = false
                }
                // a backend that replaces a lost device (a driver reset, a GPU hang recovery) gives
                // the run a new one: the window waits for it, drawing nothing, as the app does
                HalEvent::DeviceLost { generation, .. } if self.recovers => {
                    if !std::mem::replace(&mut self.device_lost, true) {
                        eprintln!("relax: GPU device {generation} was lost; the run waits for the HAL to replace it");
                    }
                }
                HalEvent::DeviceLost { .. } => {
                    eprintln!("relax: the boot window ends: the graphics device was lost, and this backend cannot replace it");
                    alive = false
                }
                HalEvent::DeviceReset { generation } => reset = Some(generation),
                _ => {}
            }
        });
        self.queue = queue;
        self.latencies = latencies;
        if let Some(generation) = reset {
            self.device_reset(generation);
        }
        if !drag_queries.is_empty() {
            // answered at once: the window system starts the move only while the button is down
            let mut writer = CmdWriter::new(HOST);
            for &(window, point, _) in &drag_queries {
                writer.drag_reply(window, input::reply::QUERY, self.drag_answer(point), false);
            }
            hal.submit(&writer.buf());
            if let Some(latencies) = &mut self.latencies {
                let now = clock_ns();
                for (_, _, time) in drag_queries {
                    latencies.push((event_tag::DragQuery, now.saturating_sub(time)));
                }
            }
        }
        if !alive {
            return false;
        }
        if let Some(renderer) = &mut self.renderer {
            if renderer.pending.as_ref().is_some_and(Program::ready) {
                let mut writer = CmdWriter::new(HOST);
                if let Some(old) = renderer.active.take() {
                    old.destroy(&mut writer);
                }
                renderer.active = renderer.pending.take();
                renderer.dirty = true;
                hal.submit(&writer.buf());
                if renderer.clear_errors_on_install {
                    self.events.push(Event::DocumentErrors(Vec::new()));
                }
            }
        }
        self.beat_fresh = self.beats != beats;
        // (paced: on a beat this turn brought, once the frame is due; the window's first frame
        // at once, as the run's start waits for it)
        let due = !paced || self.frame == 0 || self.beat_due(self.shown_ns, self.frame_period_ns());
        if present && due {
            let presented = Instant::now();
            if paced && self.beat_fresh {
                self.shown_ns = self.beat_ns;
            }
            self.present();
            self.turn_parts.1 = presented.elapsed().as_nanos() as u64;
            self.turn_drew = true;
        }
        true
    }

    /// The last turn drew the window's frame (`present`).
    pub fn turn_drew(&self) -> bool {
        self.turn_drew
    }

    /// Session 0's frames of the window are paced by its display whenever it is on one (not
    /// drawn offscreen): the boot field before the app has the window, and the ring, the start
    /// screen over the app and the window's layer after, draw on the display's beats
    /// (`FrameReady`, the ones the app draws with), not on a clock of their own; a badge frame
    /// then shows with the app's frame of the beat.
    pub fn paced(&self) -> bool {
        self.display_clock && !self.offscreen
    }

    /// Paced: the beat this turn brought is due (`beat_due`) after the beat last drawn on.
    fn beat_due(&self, shown: u64, period: u64) -> bool {
        self.beat_fresh && beat_due(self.beat_ns, shown, period)
    }

    /// Paced: a badge frame (the ring's, the start screen's over the app) draws now. On a new
    /// beat (`drew`: the beat it last drew on) unless the last one waits to ride the app's frame;
    /// or as soon as the last one showed, when the next rides the app's next frame: it is drawn
    /// a frame ahead of the app's, so the two show together (`World::badge_rides`).
    fn badge_due(&self, drew: u64) -> bool {
        let Some(window) = self.window else { return false };
        let (rides, waits) = Hal::global().with_world(|w| {
            let waits = w.session(HOST).and_then(|s| s.windows.get(HOST, window).ok()).is_some_and(|w| w.val.ride.is_some());
            (w.badge_rides(window), waits)
        });
        (self.beat_fresh && drew != self.beats && !waits) || (self.unshown.is_none() && rides)
    }

    /// The window's next display beat is asked for: once, and again when none came for
    /// `REASK` (as the app asks again).
    fn ask_beat(&mut self) {
        let Some(window) = self.window else { return };
        if self.beat_asked.is_some_and(|at| at.elapsed() < REASK) {
            return;
        }
        let mut writer = CmdWriter::new(HOST);
        writer.frame_request(window);
        Hal::global().submit(&writer.buf());
        self.beat_asked = Some(Instant::now());
    }

    /// Paced: how long the run waits for the window's next frame (`None`: it wants none). Its
    /// beat is asked for (`turn`) and wakes the run; `REASK` bounds the wait.
    pub fn frame_wait(&self) -> Option<Duration> {
        (self.paced() && self.presents().is_some()).then_some(REASK)
    }

    /// The last turn: how long its pump took beyond the asked timeout and its present took (ns).
    pub fn turn_parts(&self) -> (u64, u64) {
        self.turn_parts
    }

    /// What a frame of the window (`present`) draws now: the field (it moves, every frame),
    /// the halted view (when something changed: it never animates, the field is frozen) or
    /// nothing.
    fn presents(&self) -> Option<Presents> {
        if self.device_lost || !self.geometry[2..].iter().all(|v| v.is_finite() && *v > 0.0) {
            return None;
        }
        self.window?;
        if self.offscreen && !self.field_mode() {
            return None;
        }
        let renderer = self.renderer.as_ref()?;
        renderer.active.as_ref()?;
        // (the start screen over the app draws at its own pace: `veil`)
        if self.veil.is_some() {
            return None;
        }
        if renderer.layer.on && !renderer.layer.paused() {
            return Some(Presents::Field);
        }
        if self.state.mode == Mode::Boot
            && self.state.diagnostics.is_empty()
            && self.state.parked.is_none()
        {
            return Some(Presents::Field);
        }
        (renderer.redraw || renderer.dirty).then_some(Presents::View)
    }

    fn present(&mut self) {
        let Some(presents) = self.presents() else { return };
        if presents == Presents::Field {
            self.present_field();
            return;
        }
        let Some(window) = self.window else { return };
        let halted_caption = self.caption();
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        let caption = halted_caption;
        let focus = self.focused as u8 as f32;
        if renderer.dirty {
            renderer.layout(
                &self.state,
                [self.geometry[2], self.geometry[3]],
                self.environment,
                &caption,
            );
            renderer.dirty = false;
        }
        // a backend with window layers shows the view over the app's dimmed last frame (the
        // layer); else as the opaque panel the HAL composes over it
        let paused_layer = renderer.layer.paused();
        let rect = (self.state.mode == Mode::Overlay && !paused_layer).then_some(renderer.layout.panel);
        self.set_overlay(rect);
        let renderer = self.renderer.as_mut().unwrap();
        let program = renderer.active.as_ref().unwrap();
        let build_start_ns = makepad_hal::clock_ns();
        let mut writer = CmdWriter::new(HOST);
        let viewport = [self.geometry[2], self.geometry[3]];
        let dpi = self.dpi;
        let pixels = makepad_hal::window_pixels(viewport.map(f64::from), dpi as f64).map(|n| n as f32);
        let time = renderer.began.elapsed().as_secs_f32();
        let field = renderer.field.frame(
            &mut writer,
            &program.pipes[FIELD],
            &program.pipes[STARS],
            &self.state,
            time,
            renderer.layout.galaxy,
            self.environment.reduce_motion,
            true,
            None,
            dpi,
        );
        let max_scroll = (renderer.layout.content_height - renderer.layout.clip[3]).max(0.0);
        renderer.scroll = renderer.scroll.min(max_scroll);
        let scroll = renderer.scroll;
        let clip = renderer.layout.clip;
        let frame = renderer.layout.frame;
        let mut data = vec![Vec::new(); program.pipes.len()];
        if let Some(mut rect) = renderer.layout.icon.filter(|_| program.icon) {
            if !renderer.layout.icon_fixed {
                rect[1] -= scroll;
            }
            let bounds = if renderer.layout.icon_fixed { frame } else { clip };
            program.pipes[ICON].instances.write(
                &[(id!(rect), &rect), (id!(clip_rect), &bounds)],
                &mut data[ICON],
            );
        }
        if let Some(ground) = caption.ground.filter(|_| caption.height > 0.0) {
            program.pipes[ERROR_BAND].instances.write(
                &[
                    (id!(rect), &[0.0, 0.0, self.geometry[2], caption.height]),
                    (id!(clip_rect), &frame),
                    (id!(accent), &[CAPTION_GROUND]),
                    (id!(tint), &ground),
                ],
                &mut data[ERROR_BAND],
            );
        }
        for card in renderer.layout.visible_cards(scroll) {
            let mut rect = card.rect;
            let bounds = if card.fixed { frame } else { clip };
            if !card.fixed {
                rect[1] -= scroll;
            }
            let selected = (!card.fixed && card.members.contains(&renderer.selected))
                || (card.accent == CAPTION_BUTTON && renderer.hovered == Some(card.action));
            program.pipes[ERROR_BAND].instances.write(
                &[
                    (id!(rect), &rect),
                    (id!(clip_rect), &bounds),
                    (id!(selected), &[selected as u8 as f32]),
                    (id!(accent), &[card.accent]),
                    (id!(action), &[button_glyph(card.action, caption.lights)]),
                    (id!(block), &[if card.accent == CAPTION_BUTTON { focus } else { 0.0 }]),
                    (id!(beat), &[(card.accent == CAPTION_BUTTON && caption.ground.is_some()) as u8 as f32]),
                    (id!(tint), &caption.button_ink),
                    (
                        id!(pressed),
                        &[(renderer.pressed == Some(card.action)) as u8 as f32],
                    ),
                ],
                &mut data[ERROR_BAND],
            );
        }
        renderer.text.begin_frame();
        let mut requests = Vec::new();
        // Only visible rows request glyphs. The content is ordered vertically.
        let content = &renderer.layout.text;
        let start = renderer
            .layout
            .text_ends
            .partition_point(|end| *end < clip[1] + scroll);
        let visible = content[start..]
            .iter()
            .take_while(|line| line.position[1] <= clip[1] + clip[3] + scroll);
        let mut glyphs = Vec::new();
        for line in visible.chain(renderer.layout.fixed_text.iter()) {
            let y = line.position[1] - if line.fixed { 0.0 } else { scroll };
            let bounds = if line.fixed { frame } else { clip };
            renderer
                .text
                .glyph_instances(program, line, y, bounds, dpi, &mut requests, &mut glyphs);
        }
        data[GLYPH] = glyphs;
        let ready = renderer.text.finish_frame(&mut writer, &requests);
        if !ready {
            // Submit glyph requests without a FramePacket; retain the last image
            // and retry on later turns while input and completions keep flowing.
            Hal::global().submit(&writer.buf());
            return;
        }
        let sdf = makepad_font_core::raster::Settings::default().sdfer;
        let field_frame = frame;
        let fault = [1.0, 0.0, caption.height, 0.0];
        let mut uniforms = vec![Vec::new(); program.pipes.len()];
        for (i, pipe) in program.pipes.iter().enumerate() {
            pipe.uniforms.write(
                &[
                    (id!(viewport), &viewport),
                    (id!(dpi), &[dpi]),
                    (
                        id!(reduce_motion),
                        &[self.environment.reduce_motion as u8 as f32],
                    ),
                    (id!(time), &[time]),
                    (id!(view), &field.view),
                    (id!(field_params), &field.params),
                    (id!(field_fall), &field.fall),
                    (id!(field_stars), &field.stars),
                    (id!(field_frame), &field_frame),
                    (id!(field_fault), &fault),
                    (id!(radius), &[sdf.radius]),
                    (id!(cutoff), &[sdf.cutoff]),
                ],
                &mut uniforms[i],
            );
        }
        self.frame += 1;
        writer.frame_begin(
            self.frame,
            FrameMeta {
                build_start_ns,
                ..Default::default()
            },
        );
        fill_lattice(&mut writer, program, &mut self.lattice, renderer.instances.get(DrawSite::Lattice));
        writer.pass(Pass {
            load: [pass_load::CLEAR; 5],
            clear: [[0.0; 4]; 4],
            viewport: [0.0, 0.0, pixels[0], pixels[1]],
            dpi,
            ..Default::default()
        });
        let scissor = frame.map(|v| v * dpi);
        // the paused app under the view: its last frame, dimmed (the HAL copied it into APP at
        // this frame's start); the field stays away
        let app_pipe = program.layer.map(|i| &program.pipes[i]).filter(|_| paused_layer);
        if let Some(pipe) = app_pipe {
            let mut app_uniforms = Vec::new();
            pipe.uniforms.write(&[(id!(viewport), &viewport), (id!(dpi), &[dpi])], &mut app_uniforms);
            let mut app_data = Vec::new();
            pipe.instances.write(
                &[
                    (id!(rect), &[0.0, 0.0, viewport[0], viewport[1]]),
                    (id!(opacity), &[1.0]),
                    (id!(dim), &[layer::PAUSE_DIM]),
                ],
                &mut app_data,
            );
            pipe.draw(&mut writer, renderer.instances.get(DrawSite::PausedApp), &app_data, &app_uniforms, &[renderer.layer.texture(layer::APP)], scissor);
        } else {
            program.pipes[FIELD].draw_buffer(
                &mut writer,
                field.instances,
                field.count,
                &uniforms[FIELD],
                &[LATTICE_TEXTURE; 3],
                scissor,
            );
            for (buffer, first, count) in field.live {
                program.pipes[STARS].draw_range(&mut writer, buffer, first, count, &uniforms[STARS], &[], scissor);
            }
        }
        for (i, site) in [(ERROR_BAND, DrawSite::ViewBand), (ICON, DrawSite::ViewIcon), (GLYPH, DrawSite::ViewGlyphs)] {
            if i == ICON && !program.icon {
                continue;
            }
            program.pipes[i].draw(
                &mut writer,
                renderer.instances.get(site),
                &data[i],
                &uniforms[i],
                &[if i == ICON {
                    icon::TEXTURE
                } else {
                    renderer.text.atlas()
                }],
                scissor,
            );
        }
        writer.frame_set_build_end(makepad_hal::clock_ns());
        let snapshot = self.dump.as_mut().and_then(|d| d.now());
        writer.frame_end(
            window,
            target::WINDOW | if snapshot.is_some() { target::SNAPSHOT } else { 0 },
        );
        if let Some(req) = snapshot {
            writer.snapshot(window, req);
        }
        Hal::global().submit(&writer.buf());
        renderer.presented_revision = renderer.layout_revision;
        renderer.presented_scroll = renderer.scroll;
        renderer.redraw = false;
    }
}

#[cfg(feature = "desktop")]
impl Boot {
    /// Whether the boot window shows the Ignition Field (no errors or parked panic to list).
    pub fn field_mode(&self) -> bool {
        self.state.mode == Mode::Boot
            && self.state.diagnostics.is_empty()
            && self.state.parked.is_none()
            && self.renderer.as_ref().is_some_and(|r| r.active.is_some())
    }

    /// What the boot window's first frame waits for, by the state `present` stops at; `None` once
    /// a frame was drawn (whether the window system presented it is the window's count).
    pub fn first_frame_waits(&self) -> Option<&'static str> {
        if self.window.is_none() {
            return Some("it has no window");
        }
        if !self.geometry[2..].iter().all(|v| v.is_finite() && *v > 0.0) {
            return Some("its size is not known");
        }
        let Some(renderer) = &self.renderer else { return Some("it has no renderer") };
        if self.device_lost {
            return Some("its GPU device is lost: it waits for the HAL to replace it");
        }
        if renderer.active.is_none() {
            return Some("its shaders are compiling");
        }
        if let Some(waits) = renderer.text.waits() {
            return Some(waits);
        }
        (self.frame == 0).then_some("it has drawn no frame")
    }

    /// Whether a dump keeps the field going after the app has the window.
    pub fn hold(&self) -> bool {
        self.dump.as_ref().is_some_and(|d| d.hold)
    }

    pub fn offscreen(&mut self, offscreen: bool) {
        self.offscreen = offscreen;
    }

    /// The window is lent to the app, or given back (as of the run's last look). A beat asked for
    /// before reaches the side that holds the window when it comes, so a lend hands it to the app
    /// alone: the next one is asked for at once.
    pub fn lent(&mut self, lent: bool) {
        if std::mem::replace(&mut self.lent, lent) != lent {
            self.beat_asked = None;
        }
    }

    /// The time between the window's frames: the field animates at 60 fps.
    pub fn frame_period_ns(&self) -> u64 {
        let over_app = self.renderer.as_ref().is_some_and(|r| {
            r.layer.on && !matches!(r.layer.want(), None | Some(LayerWant::Boot))
        });
        // the fades over the app, and the app's own frames shown through us: on every beat of
        // the display (paced), as the app draws
        if over_app && self.paced() { 0 } else { FRAME_NS }
    }

    /// Whether the window layer is on (the field or the paused view over the app).
    pub fn layer_on(&self) -> bool {
        self.renderer.as_ref().is_some_and(|r| r.layer.on)
    }

    /// Whether this window can draw a window layer (backend and document).
    pub fn layers(&self) -> bool {
        self.layers
            && self.window.is_some()
            && self
                .renderer
                .as_ref()
                .is_some_and(|r| r.active.as_ref().is_some_and(|p| p.layer.is_some()))
    }

    /// The run's wish for the window layer this turn, and the app's presented frames so far (a
    /// new one is blurred again). `None` fades a UI wait's look out; other layers go at once.
    /// `behind`: the layer composed by the HAL has not taken the app's newest frame yet (it was
    /// still with the window system): the layer is drawn again, which takes it, and blurs it again.
    pub fn layer(&mut self, want: Option<LayerWant>, app_frames: u64, behind: bool) {
        // the paused view replaces a panel (the HAL keeps one overlay per window); the boot
        // field's layer never does
        let want = want.filter(|w| self.layers() && (self.overlay.is_none() || *w == LayerWant::Paused));
        let size = [
            (self.geometry[2] * self.dpi).round().max(1.0) as u32,
            (self.geometry[3] * self.dpi).round().max(1.0) as u32,
        ];
        let Some(window) = self.window else { return };
        let Some(renderer) = &mut self.renderer else {
            return;
        };
        let paused = want == Some(LayerWant::Paused);
        if paused && (renderer.layer.app_frames != app_frames || !renderer.layer.paused()) {
            // a new app frame under the paused view (a worker stopped, the UI still draws), or
            // the view just came on: drawn again
            renderer.redraw = true;
        }
        let input_moved = paused != renderer.layer.paused();
        if input_moved {
            renderer.dirty = true;
        }
        renderer.layer.set(want);
        let want = renderer.layer.want();
        renderer.layer.app_frames = app_frames;
        if behind && renderer.layer.on {
            renderer.redraw = true;
            renderer.layer.blurred = None;
        }
        let mut writer = CmdWriter::new(HOST);
        if paused {
            // the layer takes the panel's place without a removal in between
            self.overlay = None;
        }
        let Some(renderer) = &mut self.renderer else { return };
        match want {
            None if renderer.layer.on => {
                writer.window_overlay(window, false, [0.0; 4], Id::NONE, false);
                layer_textures(&mut writer, &renderer.layer, None);
                // the field is put away with the layer
                renderer.field.release(&mut writer);
                renderer.layer.on = false;
                renderer.layer.size = [0; 2];
                renderer.dirty = true;
            }
            Some(_) if !renderer.layer.on || renderer.layer.size != size => {
                if renderer.layer.size != [0; 2] {
                    layer_textures(&mut writer, &renderer.layer, None);
                }
                renderer.layer.gen = renderer.layer.gen.wrapping_add(1).max(1);
                renderer.layer.size = size;
                layer_textures(&mut writer, &renderer.layer, Some(size));
                writer.window_overlay(
                    window,
                    true,
                    [0.0, 0.0, self.geometry[2], self.geometry[3]],
                    renderer.layer.texture(layer::APP),
                    paused,
                );
                renderer.layer.on = true;
                renderer.layer.blurred = None;
            }
            // the paused view acts on the window's input (the app may be parked); any other layer
            // leaves it with the app
            Some(_) if input_moved => {
                writer.window_overlay(window, true, [0.0, 0.0, self.geometry[2], self.geometry[3]], renderer.layer.texture(layer::APP), paused);
            }
            _ => return,
        }
        Hal::global().submit(&writer.buf());
    }

    /// The window in front (the view over the app came on): the window system orders it above
    /// the process's other windows.
    pub fn raise(&mut self) {
        let Some(window) = self.window else { return };
        let mut writer = CmdWriter::new(HOST);
        writer.window_state(window, window_state::SHOW);
        Hal::global().submit(&writer.buf());
    }

    /// Whether frames are dumped (`RELAX_BOOT_DUMP`): the run looks in at the dump's pace.
    pub fn dumping(&self) -> bool {
        self.dump.is_some()
    }

    /// A dump keeps the running app's frames while no ring and no layer is over them (the HAL's
    /// snapshot of the window), at the dump's pace.
    pub fn dump_app(&mut self) {
        let (Some(window), None, false) = (self.window, self.ring.window, self.layer_on()) else { return };
        if let Some(req) = self.dump.as_mut().and_then(|d| d.due()) {
            let mut writer = CmdWriter::new(HOST);
            writer.snapshot(window, req);
            Hal::global().submit(&writer.buf());
        }
    }

    /// ms on the dump's clock (its frames' file names), when frames are dumped.
    pub fn dump_ms(&self) -> Option<u128> {
        self.dump.as_ref().map(|d| d.ms())
    }

    /// Whether this window can show the JIT ring (the window system composites badges).
    pub fn badges(&self) -> bool {
        self.badges && self.window.is_some() && self.renderer.as_ref().is_some_and(|r| r.active.is_some())
    }

    /// The caption the app draws in this window (`WindowCaption`), when it said.
    fn app_caption(&self) -> Option<makepad_hal::AppCaption> {
        let window = self.window?;
        Hal::global().with_world(|w| w.session(HOST).and_then(|s| s.windows.get(HOST, window).ok()).and_then(|w| w.val.app_caption))
    }

    /// The run's wish for the JIT ring this turn: the JIT's work (`None`: settled; a shown ring
    /// fades out, then goes) and what the program is stopped on. Draws the ring's frame (and the
    /// tooltip's while the pointer rests on it) when one is due; returns how long until the next
    /// (`None`: no ring).
    pub fn ring(&mut self, want: Option<RingWant>, alert: Option<RingAlert>, detail: Option<&str>) -> Option<Duration> {
        self.ring_with_ai(want, alert, None, detail)
    }

    /// Same as [`Self::ring`], additionally accepting optional AI task status shown
    /// as a glowing 4-point AI star when no critical JIT alert or foreground JIT UI
    /// block owns the caption orb.
    pub fn ring_with_ai(
        &mut self,
        want: Option<RingWant>,
        alert: Option<RingAlert>,
        ai: Option<RingAiStatus>,
        detail: Option<&str>,
    ) -> Option<Duration> {
        let shows = self.badges();
        let window = self.window?;
        // a dump may show the dot and the tooltip (a hidden run has no stop or pointer to show)
        let alert = alert.or(self.dump.as_ref().and_then(|d| d.ring_alert));
        if self.dump.as_ref().is_some_and(|d| d.ring_hover) && self.ring.window.is_some() {
            self.ring.hovered.get_or_insert_with(|| Instant::now() - Duration::from_secs(1));
        }
        self.ring.set_with_ai(
            want.filter(|_| shows),
            alert.filter(|_| shows),
            ai.filter(|_| shows),
        );
        // a dot takes a click (the run acts on what it shows), and so does the ring of a restart
        // on its way (the repeat click does nothing, and never reaches the caption under it); a
        // busy ring leaves input with the app: its badge is made anew, and the ring goes on in the
        // new one (a dot that goes fades out in it; its layer is cleared once faded, never left
        // drawn without a badge)
        let button = self.ring.takes_press(want.is_some_and(|w| w.restart_asked)) && shows;
        let remade = self.ring.window.is_some() && self.ring_button != button;
        if let Some(badge) = self.ring.window.filter(|_| remade) {
            let mut writer = CmdWriter::new(HOST);
            writer.window_close(badge);
            Hal::global().submit(&writer.buf());
            self.ring.window = None;
            self.ring.hovered = None;
        }
        self.ring_button = button;
        let size = [self.geometry[2], self.geometry[3]];
        let caption = self.app_caption();
        let place = ring::Ring::place(size, caption);
        // a badge that takes presses takes them on the dot alone: the caption around it stays the
        // app's (a drag begun beside the dot moves the window); one that takes none sees the
        // pointer over the whole ring for its tooltip
        let input = if button { ring::Ring::dot_rect(place) } else { place };
        let mut writer = CmdWriter::new(HOST);
        match self.ring.window {
            Some(badge) if self.ring.done() || !shows => {
                writer.window_close(badge);
                // the badge layer ends: the window shows without it
                if self.badges {
                    let size = [self.geometry[2], self.geometry[3]];
                    badge_frame(&mut writer, &mut self.frame, self.dump.as_mut(), window, self.dpi, size, |_| {});
                }
                Hal::global().submit(&writer.buf());
                if self.ring.tip {
                    self.ring.tip = false;
                    if let Some(renderer) = &mut self.renderer {
                        renderer.text.unpin();
                    }
                }
                self.ring.window = None;
                self.ring.hovered = None;
                return None;
            }
            Some(badge) => {
                if self.ring.placed != place {
                    writer.window_geom(badge, input);
                    self.ring.placed = place;
                }
            }
            None if shows && (self.ring.wanted() || (remade && !self.ring.done())) => {
                // the ring's place for the pointer's hover; its pixels are the window's badge layer
                let badge = next_badge(&mut self.ring.slot);
                writer.window_create(badge, window_kind::BADGE | window_style::BADGE_HOVER | if button { window_style::BADGE_PRESS } else { 0 }, window, input, false);
                self.ring.window = Some(badge);
                self.ring.placed = place;
            }
            None => {
                // the badge went above with the ring's last frame in the window's badge layer
                // (a dot that went while the run stopped showing rings): that frame goes too
                if remade {
                    if self.badges {
                        badge_frame(&mut writer, &mut self.frame, self.dump.as_mut(), window, self.dpi, size, |_| {});
                        Hal::global().submit(&writer.buf());
                    }
                    if std::mem::take(&mut self.ring.tip) {
                        if let Some(renderer) = &mut self.renderer {
                            renderer.text.unpin();
                        }
                    }
                }
                return None;
            }
        }
        // the tooltip while the pointer rests on the ring
        let tip = match (self.ring.tip_shown(), self.renderer.as_mut()) {
            (true, Some(renderer)) => {
                let text = match detail {
                    Some(detail) => detail.to_string(),
                    None => self.ring.tip_text(),
                };
                // Render leading `"✦ "` via the GPU mini-star inside `jit_tip_px`
                // so the bundled text font never draws a missing-glyph box.
                let (star_lead, mut body) = match text.strip_prefix("\u{2726} ") {
                    Some(rest) => (true, rest.to_string()),
                    None => (false, text.clone()),
                };
                let lead_w = if star_lead { ring::TIP_STAR_LEAD } else { 0.0 };
                let max_text_w = ((size[0] - 8.0).max(40.0).min(ring::TIP_MAX_W)
                    - 2.0 * ring::TIP_PAD
                    - lead_w)
                    .max(24.0);
                let mut run = renderer.text.shape(&body, ring::TIP_FONT, 1.0e4, ring::TIP_H);
                if run.width > max_text_w && body.chars().count() > 4 {
                    // Trim cleanly to fit the plate width with an ellipsis.
                    let chars: Vec<char> = body.chars().collect();
                    let mut hi = chars.len() - 1;
                    let mut lo = 1usize;
                    while lo < hi {
                        let mid = (lo + hi + 1) / 2;
                        let candidate = format!("{}\u{2026}", chars[..mid].iter().collect::<String>().trim_end());
                        let r = renderer.text.shape(&candidate, ring::TIP_FONT, 1.0e4, ring::TIP_H);
                        if r.width <= max_text_w {
                            lo = mid;
                        } else {
                            hi = mid - 1;
                        }
                    }
                    body = format!("{}\u{2026}", chars[..lo].iter().collect::<String>().trim_end());
                    run = renderer.text.shape(&body, ring::TIP_FONT, 1.0e4, ring::TIP_H);
                }
                self.ring.tip_placed = ring::Ring::place_tip(place, run.width + lead_w, size);
                self.ring.tip = true;
                Some((run, text, star_lead))
            }
            _ => {
                if self.ring.tip {
                    self.ring.tip = false;
                    if let Some(renderer) = &mut self.renderer {
                        renderer.text.unpin();
                    }
                }
                None
            }
        };
        Hal::global().submit(&writer.buf());
        let now = Instant::now();
        let dark = caption.map_or(self.environment.dark.unwrap_or(true), |c| c.dark);
        if self.paced() {
            // on the display's beats: a frame on a new beat when it shows something new, or one
            // for the app's next frame as soon as the last showed (`badge_due`). The next beat is
            // asked for while the ring moves (its head turns, it fades), while what it would show
            // is not what it showed (a hover, a new look), and until its last frame showed (it
            // may ride the app's frame)
            let text = tip.as_ref().map(|(_, text, _)| text.clone());
            if self.badge_due(self.ring.beat) {
                self.ring.beat = self.beats;
                self.ring.moving = self.present_ring(window, tip, dark);
            }
            let shows = self.ring_shows(text, dark).map(|(_, shown)| shown);
            if self.ring.moving || self.unshown.is_some() || shows != self.ring.shown {
                self.ask_beat();
            }
            return Some(self.ring.tip_due().map_or(REASK, |due| due.min(REASK)));
        }
        if now >= self.ring.next_frame {
            self.present_ring(window, tip, dark);
            self.ring.next_frame = now + ring::FRAME;
        }
        let wait = self.ring.next_frame.saturating_duration_since(Instant::now());
        Some(self.ring.tip_due().map_or(wait, |due| wait.min(due)))
    }

    /// This run goes on from the start screen the run before it faded to (a restart the person
    /// asked for): the galaxy is there from the first frame, no dust warps into it.
    pub fn continues_start_screen(&mut self) {
        self.continues = true;
        if let Some(renderer) = &mut self.renderer {
            renderer.began -= field::WARP;
        }
    }

    /// The start screen begins again in this run (it fades to it for a restart): the same picture
    /// the next run goes on from (`continues_start_screen`), not this run's field of long ago.
    pub fn start_screen_anew(&mut self) {
        self.restart_begun = true;
        if let Some(renderer) = &mut self.renderer {
            renderer.began = Instant::now() - field::WARP;
            renderer.field.reset();
        }
    }

    /// The start screen over the app's frames, at `opacity`, in the window's badge layer: the
    /// restart begins (the app fades to it) or the new run's first frame came (the app fades in
    /// from it). The layer is what every backend composes over a lent window, also over the last
    /// frame of an app that no longer draws; the ring's badge gives way to it. `None`: the layer
    /// ends. How soon its next frame is due while it shows.
    pub fn veil(&mut self, opacity: Option<f32>) -> Option<Duration> {
        let window = self.window?;
        let Some(opacity) = opacity else {
            if self.veil.take().is_some() {
                let size = [self.geometry[2], self.geometry[3]];
                let mut writer = CmdWriter::new(HOST);
                badge_frame(&mut writer, &mut self.frame, self.dump.as_mut(), window, self.dpi, size, |_| {});
                Hal::global().submit(&writer.buf());
            }
            return None;
        };
        if !self.badges() {
            self.veil = None;
            return None;
        }
        if let Some(badge) = self.ring.window.take() {
            let mut writer = CmdWriter::new(HOST);
            writer.window_close(badge);
            Hal::global().submit(&writer.buf());
            self.ring.hovered = None;
            if std::mem::take(&mut self.ring.tip) {
                if let Some(renderer) = &mut self.renderer {
                    renderer.text.unpin();
                }
            }
        }
        self.veil = Some(opacity);
        let now = Instant::now();
        // paced: a fade on every beat of the display (`badge_due`), a still start screen at the
        // field's 60 fps
        let paced = self.paced();
        let period = if opacity >= 1.0 { FRAME_NS } else { 0 };
        let beat = !paced || (self.badge_due(self.veil_beat) && beat_due(self.beat_ns, self.veil_shown_ns, period));
        if now >= self.veil_next && beat && self.renderer.as_ref().is_some_and(|r| r.active.is_some()) {
            self.present_field();
            self.veil_beat = self.beats;
            self.veil_shown_ns = self.beat_ns;
            self.veil_next = if paced { now } else { now + Duration::from_nanos(FRAME_NS) };
        }
        let wait = self.veil_next.saturating_duration_since(Instant::now());
        if paced && (wait.is_zero() || self.unshown.is_some()) {
            // (the beat wakes the run)
            self.ask_beat();
            return Some(if wait.is_zero() { REASK } else { wait.min(REASK) });
        }
        Some(wait)
    }

    /// Where the ring's badge is in the window (points), while there is one.
    pub fn ring_place(&self) -> Option<[f32; 4]> {
        self.ring.window.map(|_| self.ring.placed)
    }

    /// The pointer hovering the ring's badge (session 0 sees its moves over it and its leave; a
    /// press there is the run's while a dot shows, else the app's, as a scroll or a drag): the
    /// tooltip's hover.
    fn ring_pointer(&mut self, event: &HalEvent) {
        let rect = [0.0, 0.0, ring::SIDE, ring::SIDE];
        let placed = self.ring.placed;
        let over = match *event {
            HalEvent::MouseMove { x, y, .. } => contains(rect, [x as f32 - placed[0], y as f32 - placed[1]]),
            _ => false,
        };
        if !over {
            self.ring.hovered = None;
        } else if self.ring.hovered.is_none() {
            self.ring.hovered = Some(Instant::now());
        }
        self.ring.next_frame = Instant::now();
    }

    /// What a frame of the ring would show now (its look eased to now), with the tooltip's
    /// line `tip`; `None`: no ring.
    fn ring_shows(&mut self, tip: Option<String>, dark: bool) -> Option<(ring::Look, ring::Shown)> {
        let badge = self.ring.window?;
        let look = self.ring.look(self.environment.reduce_motion);
        let shown = ring::Shown {
            badge,
            look: look.pixels(),
            ring: self.ring.placed,
            tip: tip.map(|text| (text, self.ring.tip_placed)),
            dark,
            dpi: self.dpi,
            viewport: [self.geometry[2], self.geometry[3]],
        };
        Some((look, shown))
    }

    /// One frame of the ring (one quad), and of its tooltip (a plate and its line, with the
    /// line's text) when it shows, in `window`'s badge layer. `dark`: the caption under them is
    /// dark. A frame that would show what the badge's last one showed is not drawn: a still dot
    /// (or a ring faded in all the way and hovered alike) presents the window once, not at the
    /// ring's frame rate. True: it drew one.
    fn present_ring(&mut self, window: Id, tip: Option<(Arc<text::Shaped>, String, bool)>, dark: bool) -> bool {
        if self.device_lost {
            return false;
        }
        let reduce_motion = self.environment.reduce_motion;
        let dpi = self.dpi;
        let Some((look, mut shown)) = self.ring_shows(tip.as_ref().map(|(_, text, _)| text.clone()), dark) else { return false };
        let tip_rect = self.ring.tip_placed;
        let ring_rect = self.ring.placed;
        let viewport = [self.geometry[2], self.geometry[3]];
        let Some(renderer) = self.renderer.as_mut() else { return false };
        let Some(program) = renderer.active.as_ref() else { return false };
        let ink = dark as u8 as f32;
        let band = &program.pipes[ERROR_BAND];
        let quad = |rect: [f32; 4], accent: f32, selected: f32| {
            let mut uniforms = Vec::new();
            band.uniforms.write(
                &[(id!(viewport), &viewport), (id!(dpi), &[dpi]), (id!(reduce_motion), &[reduce_motion as u8 as f32])],
                &mut uniforms,
            );
            let mut data = Vec::new();
            band.instances.write(
                &[
                    (id!(rect), &rect),
                    (id!(accent), &[accent]),
                    (id!(selected), &[selected]),
                    (id!(block), &[look.mode]),
                    (id!(pressed), &[look.opacity]),
                    (id!(action), &[look.spin]),
                    (id!(beat), &[look.hover]),
                    (id!(ink), &[ink]),
                ],
                &mut data,
            );
            (uniforms, data)
        };
        let px = |r: [f32; 4]| [(r[0] * dpi).floor(), (r[1] * dpi).floor(), (r[2] * dpi).ceil() + 1.0, (r[3] * dpi).ceil() + 1.0];
        // the tooltip's line, its glyphs pinned (the HAL draws the layer again over app frames)
        let mut glyphs = Vec::new();
        let mut tip_ready = false;
        let mut tip_star_lead = false;
        if let Some((run, _, star_lead)) = &tip {
            tip_star_lead = *star_lead;
            renderer.text.begin_pinned();
            let mut requests = Vec::new();
            let color = if dark { [0.925, 0.902, 1.0, look.opacity] } else { [0.165, 0.149, 0.22, look.opacity] };
            let style = document::Line { role: document::Role::Hints, size: ring::TIP_FONT, height: ring::TIP_H, gap: 0.0, color, align: 0.0 };
            let baseline = (ring::TIP_H * 0.5 + ring::TIP_FONT * 0.36).round();
            let lead_x = if *star_lead { ring::TIP_STAR_LEAD } else { 0.0 };
            let position = [tip_rect[0] + ring::TIP_PAD + lead_x, tip_rect[1] + baseline - renderer.text.ascender(ring::TIP_FONT)];
            let line = TextLine { run: run.clone(), position, style, fixed: true };
            renderer.text.glyph_instances(program, &line, line.position[1], tip_rect, dpi, &mut requests, &mut glyphs);
            let mut writer = CmdWriter::new(HOST);
            tip_ready = renderer.text.finish_pinned(&mut writer, &requests);
            Hal::global().submit(&writer.buf());
        }
        // (the tooltip's line draws once its glyphs are in: that frame shows something new)
        if !tip_ready {
            shown.tip = None;
        }
        if self.ring.shown.as_ref() == Some(&shown) {
            return false;
        }
        let (ring_uniforms, ring_data) = quad(ring_rect, RING, look.fill);
        let tip_draws = tip_ready.then(|| {
            let (uniforms, data) = quad(tip_rect, TIP, tip_star_lead as u8 as f32);
            let mut glyph_uniforms = Vec::new();
            let sdf = makepad_font_core::raster::Settings::default().sdfer;
            program.pipes[GLYPH].uniforms.write(
                &[
                    (id!(viewport), &viewport),
                    (id!(dpi), &[dpi]),
                    (id!(dark), &[ink]),
                    (id!(radius), &[sdf.radius]),
                    (id!(cutoff), &[sdf.cutoff]),
                ],
                &mut glyph_uniforms,
            );
            (uniforms, data, glyph_uniforms)
        });
        let atlas = renderer.text.atlas();
        let glyph = &program.pipes[GLYPH];
        let mut writer = CmdWriter::new(HOST);
        badge_frame(&mut writer, &mut self.frame, self.dump.as_mut(), window, dpi, viewport, |writer| {
            band.draw(writer, renderer.instances.get(DrawSite::Ring), &ring_data, &ring_uniforms, &[atlas], px(ring_rect));
            if let Some((uniforms, data, glyph_uniforms)) = &tip_draws {
                band.draw(writer, renderer.instances.get(DrawSite::Tooltip), data, uniforms, &[atlas], px(tip_rect));
                glyph.draw(writer, renderer.instances.get(DrawSite::TooltipGlyphs), &glyphs, glyph_uniforms, &[atlas], px(tip_rect));
            }
        });
        Hal::global().submit(&writer.buf());
        self.ring.shown = Some(shown);
        self.unshown = Some(self.frame);
        true
    }

    /// The layer has faded out (the ready lift): the run may take it away.
    pub fn layer_done(&mut self) -> bool {
        self.renderer
            .as_mut()
            .is_some_and(|r| r.layer.on && r.layer.peek_done())
    }

    /// The boot field: in the boot window, or over the running app (the window layer, the
    /// start screen's veil).
    fn present_field(&mut self) {
        let Some(window) = self.window.filter(|_| !self.device_lost) else { return };
        let viewport = [self.geometry[2], self.geometry[3]];
        let dpi = self.dpi;
        let pixels = makepad_hal::window_pixels(viewport.map(f64::from), dpi as f64).map(|n| n as f32);
        let reduce_motion = self.environment.reduce_motion;
        let caption = self.caption();
        let app_caption = self.app_caption();
        let focus = self.focused as u8 as f32;
        let build_start_ns = makepad_hal::clock_ns();
        let renderer = self.renderer.as_mut().unwrap();
        let program = renderer.active.as_ref().unwrap();
        let mut writer = CmdWriter::new(HOST);
        let time = renderer.began.elapsed().as_secs_f32();
        let veil = self.veil;
        let layered = veil.is_none() && renderer.layer.on && program.layer.is_some();
        let look = match veil {
            Some(opacity) => Some(layer::Look::veil(opacity)),
            None => layered.then(|| renderer.layer.look(reduce_motion)),
        };
        // over the app (its frame shows, blurred or sharp) the caption strip is the app's own,
        // sharp: one caption through every crossfade, the one that takes the window's input (the
        // layer leaves it with the app). Ours only over the boot field.
        let app_strip = app_caption.filter(|c| c.height > 0.0 && layered && look.is_some_and(|l| l.blur));
        let caption = match app_strip {
            Some(_) => caption::Caption { height: 0.0, buttons: Vec::new(), ..caption },
            None => caption,
        };
        // the window buttons only once the start screen covers the app's
        let opaque = veil.is_none_or(|opacity| opacity >= 1.0);
        let region = [0.0, 0.0, viewport[0], viewport[1]];
        renderer.text.begin_layout();
        let frame = renderer.field.frame(
            &mut writer,
            &program.pipes[FIELD],
            &program.pipes[STARS],
            &self.state,
            time,
            region,
            reduce_motion,
            false,
            look,
            dpi,
        );
        let hint = program.label(layout::phase_key(self.state.phase));
        let app = caption.title.as_deref().unwrap_or(&self.state.app);
        let mut status = None;
        if let Some(look) = look.filter(|l| l.progress >= 0.0) {
            status = Some(if look.resolve >= 0.0 { "Ready".to_string() } else { "Warming up".to_string() });
        }
        if layered && renderer.layer.want() == Some(LayerWant::Waiting) {
            status = Some(format!("Updating {app}"));
        }
        // a cold boot rebuilds the loader by itself: the field says how far cargo is
        if self.state.mode == Mode::Boot {
            if let Some(update) = &self.state.host_update {
                status = Some(layout::format_host_update(update));
            }
        }
        if veil.is_some() && self.restart_begun {
            status = Some(format!("Restarting {app}"));
        }
        let bar = renderer.field.hud(
            &mut renderer.text,
            &self.state,
            &hint,
            status.as_deref(),
            viewport,
            look.is_some_and(|l| l.progress >= 0.0),
            &caption,
            &mut renderer.layout,
        );
        renderer.text.end_layout();
        renderer.text.begin_frame();
        let mut requests = Vec::new();
        let mut glyphs = Vec::new();
        let bounds = [0.0, 0.0, viewport[0], viewport[1]];
        let fade = look.map_or(1.0, |l| l.galaxy);
        for line in &mut renderer.layout.fixed_text {
            let y = line.position[1];
            let mut line = TextLine {
                run: line.run.clone(),
                position: line.position,
                style: line.style,
                fixed: line.fixed,
            };
            line.style.color[3] *= fade;
            renderer.text.glyph_instances(
                program,
                &line,
                y,
                bounds,
                dpi,
                &mut requests,
                &mut glyphs,
            );
        }
        // (the footer's other glyphs: asked for with the first frame, so no later one waits)
        renderer.field.warm_glyphs(&mut renderer.text, viewport, dpi, &mut requests);
        let ready = renderer.text.finish_frame(&mut writer, &requests);
        if !ready {
            Hal::global().submit(&writer.buf());
            return;
        }
        let sdf = makepad_font_core::raster::Settings::default().sdfer;
        let field_layer = look.map_or([0.0; 4], |l| [1.0, l.galaxy, l.backdrop, l.progress]);
        let field_fault = [0.0, 0.0, caption.height, 0.0];
        let common_stars = |pipe: &gpu::Pipeline, stars: &[f32; 4], out: &mut Vec<f32>| {
            pipe.uniforms.write(
                &[
                    (id!(viewport), &viewport),
                    (id!(dpi), &[dpi]),
                    (id!(dark), &[1.0]),
                    (id!(reduce_motion), &[reduce_motion as u8 as f32]),
                    (id!(time), &[time]),
                    (id!(view), &frame.view),
                    (id!(field_bar), &bar),
                    (id!(field_params), &frame.params),
                    (id!(field_fall), &frame.fall),
                    (id!(field_stars), stars),
                    (id!(field_layer), &field_layer),
                    (id!(field_fault), &field_fault),
                    (id!(radius), &[sdf.radius]),
                    (id!(cutoff), &[sdf.cutoff]),
                ],
                out,
            );
        };
        let common = |pipe: &gpu::Pipeline, out: &mut Vec<f32>| common_stars(pipe, &frame.stars, out);
        let mut field_uniforms = Vec::new();
        common(&program.pipes[FIELD], &mut field_uniforms);
        // the stars past the frontier draw whole; the baked ones' records (the sparks) only what
        // the bake lacks
        let mut star_uniforms = Vec::new();
        common_stars(&program.pipes[STARS], &[frame.stars[0], 0.0, 0.0, 0.0], &mut star_uniforms);
        let mut spark_uniforms = Vec::new();
        common_stars(&program.pipes[STARS], &[frame.stars[0], 1.0, 0.0, 0.0], &mut spark_uniforms);
        let mut bake_uniforms = [Vec::new(), Vec::new()];
        let bake = renderer.field.take_bake();
        if let Some(bake) = &bake {
            for (out, weight) in bake_uniforms.iter_mut().zip([1.0, -1.0]) {
                program.pipes[BAKE].uniforms.write(
                    &[
                        (id!(viewport), &[bake.side as f32; 2]),
                        (id!(dpi), &[dpi]),
                        (id!(field_params), &frame.params),
                        (id!(bake), &[bake.scale[0], bake.scale[1], weight, 0.0]),
                    ],
                    out,
                );
            }
        }
        let mut glyph_uniforms = Vec::new();
        common(&program.pipes[GLYPH], &mut glyph_uniforms);
        // the caption's window buttons (the field's only cards)
        let mut buttons = Vec::new();
        if let Some(ground) = caption.ground.filter(|_| caption.height > 0.0 && opaque) {
            program.pipes[ERROR_BAND].instances.write(
                &[(id!(rect), &[0.0, 0.0, viewport[0], caption.height]), (id!(accent), &[CAPTION_GROUND]), (id!(tint), &ground)],
                &mut buttons,
            );
        }
        for card in renderer.layout.cards.iter().filter(|c| c.accent == CAPTION_BUTTON && opaque) {
            program.pipes[ERROR_BAND].instances.write(
                &[
                    (id!(rect), &card.rect),
                    (id!(selected), &[(renderer.hovered == Some(card.action)) as u8 as f32]),
                    (id!(accent), &[card.accent]),
                    (id!(action), &[button_glyph(card.action, caption.lights)]),
                    (id!(block), &[focus]),
                    (id!(beat), &[caption.ground.is_some() as u8 as f32]),
                    (id!(tint), &caption.button_ink),
                    (id!(pressed), &[(renderer.pressed == Some(card.action)) as u8 as f32]),
                ],
                &mut buttons,
            );
        }
        let mut band_uniforms = Vec::new();
        common(&program.pipes[ERROR_BAND], &mut band_uniforms);
        self.frame += 1;
        let offscreen = if self.offscreen && !layered && veil.is_none() {
            let size = [pixels[0] as u32, pixels[1] as u32];
            Some((self.dump.as_mut().unwrap().target(&mut writer, size), size))
        } else {
            None
        };
        writer.frame_begin(
            self.frame,
            FrameMeta {
                build_start_ns,
                ..Default::default()
            },
        );
        fill_lattice(&mut writer, program, &mut self.lattice, renderer.instances.get(DrawSite::Lattice));
        // the stars past the bake's frontier, into its layers (on the stars' own records), before
        // the frame shows them
        if let Some(bake) = &bake {
            let side = bake.side as f32;
            let mut color = [Id::NONE; 4];
            color[..2].copy_from_slice(&bake.layers);
            writer.pass(Pass {
                color,
                load: [if bake.clear { pass_load::CLEAR } else { pass_load::LOAD }; 5],
                clear: [[0.0; 4]; 4],
                viewport: [0.0, 0.0, side, side],
                dpi: 1.0,
                ..Default::default()
            });
            let pipe = &program.pipes[BAKE];
            let scissor = [0.0, 0.0, side, side];
            for &(buffer, first, count) in &bake.runs {
                pipe.draw_range(&mut writer, buffer, first, count, &bake_uniforms[0], &[], scissor);
            }
            pipe.draw(&mut writer, renderer.instances.get(DrawSite::BakePut), &bake.put_in, &bake_uniforms[0], &[], scissor);
            pipe.draw(&mut writer, renderer.instances.get(DrawSite::BakeTake), &bake.take_out, &bake_uniforms[1], &[], scissor);
        }
        // the blurred app: made again from a new app frame (the HAL copied the app's image into
        // APP at this frame's start): full -> half (a box), half -> quarter across, then down
        let layer_pipe = program.layer.map(|i| &program.pipes[i]);
        if let (Some(look), Some(pipe)) = (look, layer_pipe) {
            let layer = &mut renderer.layer;
            if look.blur && layer.blurred != Some(layer.app_frames) {
                layer.blurred = Some(layer.app_frames);
                let [w, h] = layer.size;
                let half = [w.div_ceil(2).max(1), h.div_ceil(2).max(1)];
                let quarter = [w.div_ceil(4).max(1), h.div_ceil(4).max(1)];
                for (site, source, target, size, mode, dir) in [
                    (DrawSite::BlurHalf, layer::APP, layer::HALF, half, 0.0, [0.0, 0.0]),
                    (DrawSite::BlurQuarterX, layer::HALF, layer::QUARTER_X, quarter, 1.0, [2.0 / half[0] as f32, 0.0]),
                    (DrawSite::BlurQuarter, layer::QUARTER_X, layer::QUARTER, quarter, 1.0, [0.0, 1.0 / quarter[1] as f32]),
                ] {
                    let size = [size[0] as f32, size[1] as f32];
                    let mut color = [Id::NONE; 4];
                    color[0] = layer.texture(target);
                    writer.pass(Pass {
                        color,
                        load: [pass_load::CLEAR; 5],
                        clear: [[0.0; 4]; 4],
                        viewport: [0.0, 0.0, size[0], size[1]],
                        dpi: 1.0,
                        ..Default::default()
                    });
                    let mut uniforms = Vec::new();
                    pipe.uniforms
                        .write(&[(id!(viewport), &size), (id!(dpi), &[1.0])], &mut uniforms);
                    let mut data = Vec::new();
                    pipe.instances.write(
                        &[
                            (id!(rect), &[0.0, 0.0, size[0], size[1]]),
                            (id!(mode), &[mode]),
                            (id!(dir), &dir),
                            (id!(sigma), &[layer::SIGMA]),
                        ],
                        &mut data,
                    );
                    pipe.draw(&mut writer, renderer.instances.get(site), &data, &uniforms, &[layer.texture(source)], [0.0, 0.0, size[0], size[1]]);
                }
            }
        }
        let mut color = [Id::NONE; 4];
        if let Some((target, _)) = offscreen {
            color[0] = target;
        }
        writer.pass(Pass {
            color,
            // (a badge layer's frame draws over the app's)
            load: [if veil.is_some() { pass_load::LOAD } else { pass_load::CLEAR }; 5],
            clear: [[0.0; 4]; 4],
            viewport: [0.0, 0.0, pixels[0], pixels[1]],
            dpi,
            ..Default::default()
        });
        let scissor = [0.0, 0.0, pixels[0], pixels[1]];
        let app = |writer: &mut CmdWriter, rows: &mut InstanceBuffer, texture: u32, opacity: f32, dim: f32, scissor: [f32; 4]| {
            if let Some(pipe) = layer_pipe.filter(|_| opacity > 0.0) {
                let mut uniforms = Vec::new();
                pipe.uniforms
                    .write(&[(id!(viewport), &viewport), (id!(dpi), &[dpi])], &mut uniforms);
                let mut data = Vec::new();
                pipe.instances.write(
                    &[
                        (id!(rect), &[0.0, 0.0, viewport[0], viewport[1]]),
                        (id!(opacity), &[opacity]),
                        (id!(dim), &[dim]),
                    ],
                    &mut data,
                );
                pipe.draw(writer, rows, &data, &uniforms, &[renderer.layer.texture(texture)], scissor);
            }
        };
        if look.is_some_and(|l| l.blur) {
            app(&mut writer, renderer.instances.get(DrawSite::BlurredApp), layer::QUARTER, 1.0, layer::BLUR_DIM, scissor);
        }
        if fade > 0.0 || look.is_some_and(|l| l.backdrop > 0.0) {
            program.pipes[FIELD].draw_buffer(
                &mut writer,
                frame.instances,
                frame.count,
                &field_uniforms,
                &match frame.shown {
                    Some([a, b]) => [LATTICE_TEXTURE, a, b],
                    None => [LATTICE_TEXTURE; 3],
                },
                scissor,
            );
            for (buffer, first, count) in frame.live {
                program.pipes[STARS].draw_range(&mut writer, buffer, first, count, &star_uniforms, &[], scissor);
            }
            program.pipes[STARS].draw_buffer(&mut writer, frame.sparks.0, frame.sparks.1, &spark_uniforms, &[], scissor);
        }
        if !buttons.is_empty() {
            program.pipes[ERROR_BAND].draw(
                &mut writer,
                renderer.instances.get(DrawSite::FieldButtons),
                &buttons,
                &band_uniforms,
                &[renderer.text.atlas()],
                scissor,
            );
        }
        program.pipes[GLYPH].draw(
            &mut writer,
            renderer.instances.get(DrawSite::FieldGlyphs),
            &glyphs,
            &glyph_uniforms,
            &[renderer.text.atlas()],
            scissor,
        );
        if let Some(strip) = app_strip {
            let top = (strip.top * dpi).round().clamp(0.0, pixels[1]);
            let bottom = ((strip.top + strip.height) * dpi).round().clamp(top, pixels[1]);
            app(&mut writer, renderer.instances.get(DrawSite::CaptionApp), layer::APP, 1.0, 0.0, [0.0, top, pixels[0], bottom - top]);
        }
        if let Some(look) = look {
            app(&mut writer, renderer.instances.get(DrawSite::SharpApp), layer::APP, look.sharp, 0.0, scissor);
        }
        writer.frame_set_build_end(makepad_hal::clock_ns());
        let snapshot = self.dump.as_mut().and_then(|d| d.due());
        if let Some((target, size)) = offscreen {
            writer.frame_end(target, target::TEXTURE);
            if let Some(req) = snapshot {
                writer.texture_readback(target, req, [0, 0, size[0], size[1]]);
            }
        } else {
            writer.frame_end(
                window,
                target::WINDOW
                    | if veil.is_some() { target::BADGES } else { 0 }
                    | if snapshot.is_some() {
                        target::SNAPSHOT
                    } else {
                        0
                    },
            );
            if let Some(req) = snapshot {
                writer.snapshot(window, req);
            }
            // (the start screen over the app is a badge frame: it may ride the app's frame)
            if veil.is_some() {
                self.unshown = Some(self.frame);
            }
        }
        Hal::global().submit(&writer.buf());
        if self.gpu && self.frame % 60 == 0 {
            let stats = Hal::global().with_world(|w| {
                w.session(HOST)
                    .map(|s| (s.stats.gpu_frames, s.stats.gpu_ns_total, s.stats.gpu_ns_max))
            });
            if let Some((frames, total, max)) = stats.filter(|s| s.0 > 0) {
                let (last_frames, last_total) = std::mem::replace(&mut self.gpu_last, (frames, total));
                let recent = total.saturating_sub(last_total) as f64 / frames.saturating_sub(last_frames).max(1) as f64 / 1e3;
                let (stars, cpu_mean, cpu_max) = renderer.field.take_cpu();
                eprintln!(
                    "relax: boot window gpu: {} frames, mean {:.0} us (the last {}: {:.0} us), max {:.0} us; {} stars, the field's cpu per frame {:.0} us (max {:.0} us)",
                    frames,
                    total as f64 / frames as f64 / 1e3,
                    frames.saturating_sub(last_frames),
                    recent,
                    max as f64 / 1e3,
                    stars,
                    cpu_mean,
                    cpu_max
                );
            }
        }
        renderer.dirty = false;
        renderer.redraw = false;
        renderer.presented_revision = renderer.layout_revision;
        renderer.presented_scroll = renderer.scroll;
    }
}

/// The value noise's lattice (`lattice_uv` in boot.splash, which derives its size from where the
/// noise is read): `hash21` of each integer point from -32 to 31, so a shader's value noise is one
/// bilinear tap.
#[cfg(feature = "desktop")]
const LATTICE_TEXTURE: Id = Id::new(24, 1);
#[cfg(feature = "desktop")]
const LATTICE_SIZE: u32 = 64;

/// Fill the noise lattice with `program`'s `ignition_lattice` (on the GPU that samples it, with
/// its own `hash21`), when no frame of this program on this device has.
#[cfg(feature = "desktop")]
fn fill_lattice(writer: &mut CmdWriter, program: &Program, filled: &mut Option<Id>, rows: &mut InstanceBuffer) {
    let pipe = &program.pipes[LATTICE];
    if *filled == Some(pipe.id) {
        return;
    }
    *filled = Some(pipe.id);
    let side = LATTICE_SIZE as f32;
    let mut color = [Id::NONE; 4];
    color[0] = LATTICE_TEXTURE;
    writer.pass(Pass {
        color,
        load: [pass_load::CLEAR; 5],
        clear: [[0.0; 4]; 4],
        viewport: [0.0, 0.0, side, side],
        dpi: 1.0,
        ..Default::default()
    });
    let mut uniforms = Vec::new();
    pipe.uniforms.write(&[(id!(viewport), &[side, side])], &mut uniforms);
    let mut data = Vec::new();
    pipe.instances.write(&[(id!(rect), &[0.0, 0.0, side, side])], &mut data);
    pipe.draw(writer, rows, &data, &uniforms, &[], [0.0, 0.0, side, side]);
}

/// The unit quad every pipeline draws its instances on: its vertices and indices.
fn quad() -> (Vec<u8>, Vec<u8>) {
    let vertices = [0.0_f32, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0].iter().flat_map(|v| v.to_le_bytes()).collect();
    let indices = [0_u32, 1, 2, 0, 2, 3].iter().flat_map(|v| v.to_le_bytes()).collect();
    (vertices, indices)
}

/// The quad's contents, into its buffers (made at `Boot::new`, again on a new device).
fn upload_quad(writer: &mut CmdWriter) {
    let (vertices, indices) = quad();
    writer.buffer_update(gpu::VERTICES, 0, &vertices);
    writer.buffer_update(gpu::INDICES, 0, &indices);
}

/// The window layer's textures: made at `size` (window pixels), or destroyed (`None`).
#[cfg(feature = "desktop")]
fn layer_textures(writer: &mut CmdWriter, layer: &layer::Layer, size: Option<[u32; 2]>) {
    for (index, divide) in [
        (layer::APP, 1),
        (layer::HALF, 2),
        (layer::QUARTER_X, 4),
        (layer::QUARTER, 4),
    ] {
        let id = layer.texture(index);
        match size {
            Some([w, h]) => writer.texture_create(
                id,
                usage::RENDER_TARGET | usage::SAMPLED,
                format::BGRA8,
                w.div_ceil(divide).max(1),
                h.div_ceil(divide).max(1),
                [1, 1],
                Attr::default(),
            ),
            None => writer.texture_destroy(id),
        }
    }
}

#[cfg(feature = "desktop")]
impl Layout {
    /// The cards on screen at `scroll`: the list's cards that meet the clip, and the fixed ones
    /// (last). A member row lies inside its group's card and comes after it.
    fn visible_cards(&self, scroll: f32) -> impl DoubleEndedIterator<Item = &Card> {
        let top = self.clip[1] + scroll;
        let bottom = top + self.clip[3];
        self.cards
            .iter()
            .filter(move |c| c.fixed || (c.rect[1] + c.rect[3] >= top && c.rect[1] <= bottom))
    }
}

/// `Card::accent` of a window button of the caption.
#[cfg(feature = "desktop")]
const CAPTION_BUTTON: f32 = 4.0;
/// `error_band.accent` of the caption's ground (the app's caption bar colour).
#[cfg(feature = "desktop")]
const CAPTION_GROUND: f32 = 7.0;

/// 0xRRGGBBAA as the document's colours.
#[cfg(feature = "desktop")]
fn rgba(c: u32) -> [f32; 4] {
    [(c >> 24) as f32 / 255.0, ((c >> 16) & 0xff) as f32 / 255.0, ((c >> 8) & 0xff) as f32 / 255.0, (c & 0xff) as f32 / 255.0]
}
/// `error_band.accent` of the JIT ring (ring.rs) and of its tooltip's plate.
#[cfg(feature = "desktop")]
const RING: f32 = 5.0;
#[cfg(feature = "desktop")]
const TIP: f32 = 6.0;

/// A frame of `window`'s badge layer (`target::BADGES`): one pass over the whole window (`size`
/// points) in window pixels, loading what is under it, with the draws `draw` writes (none: the
/// layer ends). The HAL draws it over every frame the window presents. A dump reads the window
/// back with it, as presented.
#[cfg(feature = "desktop")]
fn badge_frame(writer: &mut CmdWriter, frame: &mut u64, dump: Option<&mut dump::Dump>, window: Id, dpi: f32, size: [f32; 2], draw: impl FnOnce(&mut CmdWriter)) {
    *frame += 1;
    writer.frame_begin(*frame, FrameMeta { build_start_ns: makepad_hal::clock_ns(), ..Default::default() });
    let pixels = makepad_hal::window_pixels(size.map(f64::from), dpi as f64).map(|n| n as f32);
    writer.pass(Pass { color: [Id::NONE; 4], load: [pass_load::LOAD; 5], viewport: [0.0, 0.0, pixels[0], pixels[1]], dpi, ..Default::default() });
    draw(writer);
    writer.frame_set_build_end(makepad_hal::clock_ns());
    let snapshot = dump.and_then(|d| d.due());
    writer.frame_end(window, target::WINDOW | target::BADGES | if snapshot.is_some() { target::SNAPSHOT } else { 0 });
    if let Some(req) = snapshot {
        writer.snapshot(window, req);
    }
}

/// The field's frame period (ns): 60 fps, off a display's beats as on them (`beat_due`).
#[cfg(feature = "desktop")]
const FRAME_NS: u64 = 16_666_667;

/// A display beat whose frame shows at `beat` (ns) is due for a frame `period` after the beat
/// drawn on last (`shown`): timed on the display's clock, so how late a turn draws never skips
/// a beat. Over half the period counts: every beat at 60 Hz, every other one at 120 Hz, a
/// display between the two at its own rate. A zero period: every beat.
#[cfg(feature = "desktop")]
fn beat_due(beat: u64, shown: u64, period: u64) -> bool {
    beat >= shown.saturating_add(period * 11 / 20)
}

/// A display beat asked for and not come for this long is asked for again (`Boot::ask_beat`),
/// as the app asks again.
#[cfg(feature = "desktop")]
const REASK: Duration = Duration::from_millis(500);

/// What a frame of the window draws (`Boot::presents`).
#[cfg(feature = "desktop")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Presents {
    Field,
    View,
}

/// A badge id of `slot` (one slot per badge, made on first use), a new generation each time.
#[cfg(feature = "desktop")]
fn next_badge(slot: &mut Option<Id>) -> Id {
    let s = *slot.get_or_insert_with(|| Hal::global().with_world(|w| w.host_window_id()));
    *slot = Some(Id::new(s.index, s.gen.wrapping_add(1).max(1)));
    Id::new(s.index, s.gen)
}

/// The glyph a window button of the caption shows (document `error_band.action`): 0 minimise,
/// 1 maximise / restore, 2 close; as traffic lights (`lights`) 3 close, 4 minimise, 5 maximise.
#[cfg(feature = "desktop")]
fn button_glyph(action: Action, lights: bool) -> f32 {
    match (action, lights) {
        (Action::Minimize, false) => 0.0,
        (Action::Maximize, false) => 1.0,
        (_, false) => 2.0,
        (Action::Minimize, true) => 4.0,
        (Action::Maximize, true) => 5.0,
        (_, true) => 3.0,
    }
}

#[cfg(feature = "desktop")]
fn contains(rect: [f32; 4], point: [f32; 2]) -> bool {
    point[0] >= rect[0]
        && point[1] >= rect[1]
        && point[0] < rect[0] + rect[2]
        && point[1] < rect[1] + rect[3]
}

fn crop(mut rect: [f32; 4], mut uv: [f32; 4], clip: [f32; 4]) -> ([f32; 4], [f32; 4]) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 {
        return (rect, uv);
    }
    for axis in 0..2 {
        let start = rect[axis].max(clip[axis]);
        let end = (rect[axis] + rect[axis + 2]).min(clip[axis] + clip[axis + 2]);
        let scale = (uv[axis + 2] - uv[axis]) / rect[axis + 2];
        uv[axis + 2] = uv[axis] + (end - rect[axis]) * scale;
        uv[axis] += (start - rect[axis]) * scale;
        rect[axis] = start;
        rect[axis + 2] = (end - start).max(0.0);
    }
    (rect, uv)
}

#[cfg(all(test, feature = "desktop"))]
mod tests {
    use super::*;

    /// The frames drawn per second of display beats at `hz` on the field's clock, each beat's
    /// show time a little late as delivered.
    fn fps(hz: f64, period: u64) -> usize {
        let mut shown = 0;
        (1..=hz as u64).filter(|&n| {
            let beat = (n as f64 * 1e9 / hz) as u64 + (n % 3) * 300_000;
            let due = beat_due(beat, shown, period);
            if due {
                shown = beat;
            }
            due
        }).count()
    }

    #[test]
    fn the_field_draws_60_frames_a_second_on_any_display() {
        assert_eq!(fps(60.0, FRAME_NS), 60);
        assert_eq!(fps(120.0, FRAME_NS), 60);
        // a display between 60 and 120 Hz at its own rate; a faster one never below 60
        assert_eq!(fps(100.0, FRAME_NS), 100);
        assert_eq!(fps(144.0, FRAME_NS), 72);
        assert_eq!(fps(240.0, FRAME_NS), 80);
        // the fades over the app on every beat, as the app draws
        assert_eq!(fps(120.0, 0), 120);
    }
}
