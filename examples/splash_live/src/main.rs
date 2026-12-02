//! Splash, live: what is typed on the left is the UI on the right.
//!
//! The code pane is the makepad code editor (`CodeView`, the editor of the
//! Code app: Splash highlighting, line numbers, scrolling; DECK's `type()`
//! demo step types into it); the preview is a real `Splash` widget whose body
//! is that text, evaluated in its own isolate shortly after each change.
//! Shaders are Splash too: a `draw_bg +: { pixel: fn() {...} }` typed in is
//! compiled and drawn on the GPU. While the text does not evaluate (half a
//! word typed) the last picture that did stays, and the problem is shown
//! quietly above the code.
//!
//! Arguments: `--preset ui|shader|empty` (the starting text, default ui),
//! `--start <file>` (start from a file instead).
//!
//! Streaming: `--stream <folder>` (or the name of a bundled stream in
//! `streams/`: `calculator`, `shader_scene`) plays the folder's `.splash` files (each a
//! version of one app that evaluates on its own, in name order) as the edits
//! that write each version from the one before, at `--cps <n>` characters a
//! second (default 320). The play button (`@play`, or the presenter's demo
//! step `click(@play)`) starts it from an empty pane; a press while it plays
//! starts it over. The button reads "writing" while it plays and "replay"
//! when the app is complete (a demo waits with `wait_text(@play, "replay")`).
//! A press in the code pane pauses the stream: the presenter types, and each
//! edit applies live through the same evaluation (the last good picture
//! stays while it does not evaluate). DECK's Next (`App{next: true}`, sent as
//! `Event::Custom("deck.next")`) resumes a paused stream from the text as it
//! stands, or finishes a writing one at once; the button reads "resume"
//! while it waits and resumes it too.
//! Each frame's piece of the stream goes into the editor's document as one
//! edit, so the editor re-highlights only the lines it touched and scrolls to
//! follow the caret. The preview follows every time the text is whole again
//! (brackets and strings closed). `--check` evaluates each version once,
//! logs the result and exits (1 when one does not evaluate).
//!
//! Mockups: `--preview` hides the code pane and the caption bar and gives the
//! preview the whole window, and the text is evaluated without `LAYOUT` ahead
//! of it, so it lays out its own root and background (write
//! `View{width: Fill height: Fill ..}`, or its properties and children
//! directly). `--size WxH` sets the window's inner size (layout points) and
//! `--bg RRGGBB` the ground under the preview (both with `--preview` only). With the remote endpoint open, the app's `splash`
//! command replaces the preview while it runs; the evaluation is done when
//! the answer arrives, so the next `grab` shows it:
//!
//! ```text
//! splash eval b64=<base64 UTF-8 source> [w=<px>] [h=<px>] [bg=<rrggbb>]
//! splash load path=<file on the app's machine> [w=<px>] [h=<px>] [bg=<rrggbb>]
//! splash status
//! ```
//!
//! A source that does not evaluate, or whose shader does not compile, answers
//! an error with the lines (counted from the top of the `Splash` prefix, a few
//! above the source's); the picture may then be the previous one.

pub use makepad_widgets;

use makepad_code_editor::{
    code_editor::KeepCursorInView, code_view::{CodeView, CodeViewAction}, history::NewGroup,
    selection::Affinity, text::Position,
};
use makepad_widgets::*;
use makepad_widgets::makepad_platform::{
    remote::{json_str, register_app_command},
    shader_error,
};
use std::{cell::RefCell, sync::OnceLock};

mod stream;

app_main!(App);

/// The starting text of `--preset ui`: a few widgets. The text is the
/// preview's children (the widgets it holds), as in a Splash app body.
const PRESET_UI: &str = r#"View{flow: Down spacing: 18 align: Center width: Fill height: Fit
    title := Label{text: "Hello, Splash" draw_text.text_style.font_size: 30}
    Button{text: "Press me"}
}
"#;

/// The starting text of `--preset shader`: a view whose background is a
/// Splash pixel function.
const PRESET_SHADER: &str = r#"RoundedView{width: Fill height: 520 show_bg: true
    draw_bg +: {
        pixel: fn() {
            let d = length(self.pos - vec2(0.5, 0.5))
            return mix(#x74d4f2, #x090a0d, smoothstep(0.0, 0.6, d))
        }
    }
}
"#;

/// The editor highlights its text as a file of this name (by extension).
const CODE_PATH: &str = "live.splash";

/// The preview's own layout, ahead of the typed text: what is typed stacks
/// down the middle (the typed text stays only what the audience reads).
const LAYOUT: &str = "flow: Down spacing: 20 align: Align{x: 0.5 y: 0.5}\n";

/// What the preview holds before a stream writes anything: an empty view,
/// so the isolate and its widget library are ready before the first line.
const WARM: &str = "View{width: Fill height: 10}\n";

/// How long the text rests before it is evaluated.
const SETTLE_SECONDS: f64 = 0.1;

/// The last evaluation of the preview, as `splash status` answers it.
#[derive(Clone, Default)]
struct Shown {
    /// What the preview was given: the source and the layout ahead of it.
    text: String,
    /// The source's length, without that layout.
    bytes: usize,
    eval_ms: f64,
    errors: Vec<String>,
}

/// What the `splash` command works on. A command only gets the `Cx`; it runs
/// on the UI thread, so the app's widgets are kept here for it at startup.
#[derive(Default)]
struct Remote {
    ui: WidgetRef,
    shown: Shown,
}

thread_local! {
    static REMOTE: RefCell<Remote> = RefCell::default();
}

/// What `--preview`, `--size` and `--bg` ask of the window. The script reads
/// it (not code after startup), so a restyle or live edit keeps it.
struct Canvas {
    preview: bool,
    size: Vec2d,
    ground: Vec4f,
}

fn canvas() -> &'static Canvas {
    static CANVAS: OnceLock<Canvas> = OnceLock::new();
    CANVAS.get_or_init(read_canvas)
}

fn read_canvas() -> Canvas {
    let preview = std::env::args().any(|arg| arg == "--preview");
    let value = |name: &str| if preview { arg_value(name) } else { None };
    let size = value("--size").and_then(|text| {
        let size = parse_size(&text);
        if size.is_none() { log!("splash-live: --size {text}: expected WxH, like 1000x700"); }
        size
    });
    let ground = value("--bg").and_then(|text| {
        let color = parse_color(&text);
        if color.is_none() { log!("splash-live: --bg {text}: expected RRGGBB"); }
        color
    });
    Canvas {
        preview,
        size: size.unwrap_or(dvec2(1400.0, 800.0)),
        ground: ground.unwrap_or(vec4(9.0 / 255.0, 10.0 / 255.0, 13.0 / 255.0, 1.0)),
    }
}

/// What goes ahead of the source in the preview.
fn layout_prefix() -> &'static str {
    if canvas().preview { "" } else { LAYOUT }
}

/// Evaluate `source` in the preview and record what it reported. The source
/// the preview holds and the record is of is not run again: the record stands.
fn show(cx: &mut Cx, ui: &WidgetRef, source: &str) -> Shown {
    let preview = ui.splash(cx, ids!(preview));
    let text = if source.trim().is_empty() { String::new() } else { format!("{}{source}", layout_prefix()) };
    let held = preview.borrow().is_some_and(|splash| splash.text() == text);
    let last = REMOTE.with_borrow(|remote| remote.shown.clone());
    if held && last.text == text {
        return last;
    }
    // A shader that fails to compile is not among the script's errors.
    let _ = shader_error::take();
    let start = std::time::Instant::now();
    preview.set_text(cx, &text);
    let eval_ms = start.elapsed().as_secs_f64() * 1000.0;
    let mut errors = preview.last_errors();
    errors.extend(shader_error::take().map(|error| format!("shader {error}")));
    let shown = Shown { text, bytes: source.len(), eval_ms, errors };
    REMOTE.with_borrow_mut(|remote| remote.shown = shown.clone());
    shown
}

/// `WxH` in layout points, as `--size` takes it.
fn parse_size(text: &str) -> Option<Vec2d> {
    let (w, h) = text.split_once('x')?;
    Some(dvec2(parse_length(w)?, parse_length(h)?))
}

fn parse_length(text: &str) -> Option<f64> {
    text.parse::<u32>().ok().filter(|length| *length > 0).map(f64::from)
}

/// `RRGGBB`, with or without `#`.
fn parse_color(text: &str) -> Option<Vec4f> {
    let hex = text.strip_prefix('#').unwrap_or(text);
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) { return None; }
    let rgb = u32::from_str_radix(hex, 16).ok()?;
    let channel = |shift: u32| ((rgb >> shift) & 0xff) as f32 / 255.0;
    Some(vec4(channel(16), channel(8), channel(0), 1.0))
}

/// The source of `splash eval b64=`: standard, padded base64 of UTF-8.
fn decode_source(b64: &str) -> Result<String, String> {
    let bytes = makepad_base64::base64_decode(b64.as_bytes()).map_err(|error| format!("b64: {error:?} (standard base64, padded)"))?;
    String::from_utf8(bytes).map_err(|error| format!("b64: not UTF-8: {error}"))
}

/// The window's ground: its clear colour and the body drawn over it.
fn set_ground(cx: &mut Cx, ui: &WidgetRef, color: Vec4f) {
    let mut window = ui.widget(cx, ids!(main_window));
    script_apply_eval!(cx, window, { pass +: { clear_color: #(color) } });
    let mut body = ui.widget(cx, ids!(body));
    script_apply_eval!(cx, body, { draw_bg +: { color: #(color) } });
}

fn window_size(cx: &mut Cx, ui: &WidgetRef) -> Vec2d {
    ui.window(cx, ids!(main_window)).get_inner_size(cx)
}

fn splash_params(words: &[String]) -> &'static str {
    match words.get(1).map(String::as_str) {
        Some("eval") => r#""b64":{"type":"string"},"w":{"type":"integer"},"h":{"type":"integer"},"bg":{"type":"string"}"#,
        Some("load") => r#""path":{"type":"string"},"w":{"type":"integer"},"h":{"type":"integer"},"bg":{"type":"string"}"#,
        _ => "",
    }
}

/// The `splash` command's answer: one JSON line, with `err` when it failed.
fn splash_command(cx: &mut Cx, words: &[String], kv: &[(String, String)]) -> Vec<String> {
    vec![run_splash_command(cx, words, kv).unwrap_or_else(|why| format!("{{\"err\":{}}}", json_str(&why)))]
}

fn run_splash_command(cx: &mut Cx, words: &[String], kv: &[(String, String)]) -> Result<String, String> {
    let get = |key: &str| kv.iter().rev().find(|pair| pair.0 == key).map(|pair| pair.1.as_str());
    let ui = REMOTE.with_borrow(|remote| remote.ui.clone());
    let source = match words.get(1).map(String::as_str) {
        Some("eval") => decode_source(get("b64").ok_or("splash eval needs b64=<base64>")?)?,
        Some("load") => {
            let path = get("path").ok_or("splash load needs path=<file>")?;
            std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?
        }
        Some("status") => {
            // A backend may compile a shader only when it first draws it.
            let late = shader_error::take().map(|error| format!("shader {error}"));
            let shown = REMOTE.with_borrow_mut(|remote| {
                remote.shown.errors.extend(late);
                remote.shown.clone()
            });
            let size = window_size(cx, &ui);
            let errors: Vec<String> = shown.errors.iter().map(|error| json_str(error)).collect();
            return Ok(format!(
                "{{\"ok\":{},\"errors\":[{}],\"eval_ms\":{:.2},\"bytes\":{},\"size\":[{},{}]}}",
                u8::from(shown.errors.is_empty()), errors.join(","), shown.eval_ms, shown.bytes, size.x, size.y
            ));
        }
        _ => return Err("splash eval b64=.. | load path=.. | status".into()),
    };
    // Every argument is read before anything changes.
    let length = |key: &str| get(key).map(|text| parse_length(text).ok_or_else(|| format!("{key}={text}: a whole number of points"))).transpose();
    let (w, h) = (length("w")?, length("h")?);
    let bg = get("bg").map(|text| parse_color(text).ok_or_else(|| format!("bg={text}: six hex digits"))).transpose()?;
    if let Some(color) = bg { set_ground(cx, &ui, color); }
    if w.is_some() || h.is_some() {
        let now = window_size(cx, &ui);
        ui.window(cx, ids!(main_window)).resize(cx, dvec2(w.unwrap_or(now.x), h.unwrap_or(now.y)));
    }
    let shown = show(cx, &ui, &source);
    cx.redraw_all();
    if shown.errors.is_empty() {
        Ok(format!("{{\"ok\":1,\"eval_ms\":{:.2},\"bytes\":{}}}", shown.eval_ms, shown.bytes))
    } else {
        Err(shown.errors.join("\n"))
    }
}

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.CodeView
    // `--preview`: the preview is the whole window.
    let mockup = #(canvas().preview)
    startup() do #(App::script_component(vm)){
        ui: Root{
            main_window := Window{
                window.inner_size: vec2(#(canvas().size.x), #(canvas().size.y))
                window.title: "Splash, live"
                pass.clear_color: #(canvas().ground)
                show_caption_bar: !mockup
                body +: {
                    show_bg: true
                    draw_bg.color: #(canvas().ground)
                    flow: Right
                    spacing: 0
                    code_column := View{
                        visible: !mockup
                        width: 860 height: Fill flow: Down padding: 28 spacing: 10
                        show_bg: true
                        draw_bg.color: #x101218
                        code_head := View{width: Fill height: Fit flow: Right align: Align{y: 0.5}
                            code_title := Label{width: Fill text: "splash" draw_text.color: #x74d4f2 draw_text.text_style: theme.font_code{font_size: 11}}
                            play := ButtonFlat{text: "play" visible: false}
                        }
                        // What keeps the text from evaluating (quiet, above the code: the pane fills the rest).
                        status := Label{width: Fill height: 18 text: "" draw_text.color: #x8d919a draw_text.text_style: theme.font_code{font_size: 10}}
                        // The Code app's editor and its syntax palette.
                        code := CodeView{
                            editor +: {
                                width: Fill height: Fill
                                read_only: false
                                // The pane is narrower than a handler line: wrap, never scroll sideways.
                                word_wrap: true
                                show_gutter: true
                                empty_page_at_end: false
                                pad_left_top: vec2(0.0, 4.0)
                                draw_bg +: { color: #0000 }
                                draw_text +: { text_style: theme.font_code{font_size: 12} }
                                draw_gutter +: { text_style: theme.font_code{font_size: 10} color: #x506273 }
                                draw_indent_guide +: { color: #x18202a }
                                token_colors +: {
                                    whitespace: #x2a3440
                                    delimiter: #x8a97a8
                                    delimiter_highlight: #xeaf2f8
                                    unknown: #xc3cdd8
                                    branch_keyword: #xff7ab4
                                    constant: #xc6ef8e
                                    identifier: #xc3cdd8
                                    macro_identifier: #xb39dff
                                    attribute: #xb39dff
                                    loop_keyword: #xff7ab4
                                    number: #xc6ef8e
                                    other_keyword: #x5fdcea
                                    punctuator: #x7d8a9a
                                    string: #xffcf73
                                    function: #xeaf2f8
                                    typename: #x7fe6c8
                                    comment: #x506273
                                }
                            }
                        }
                    }
                    result_column := View{
                        width: Fill height: Fill flow: Down
                        padding: if mockup {Inset{}} else {Inset{left: 40 top: 40 right: 40 bottom: 40}}
                        align: if mockup {Align{x: 0.0 y: 0.0}} else {Align{x: 0.5 y: 0.5}}
                        preview := Splash{width: Fill height: if mockup {Fill} else {Fit}}
                    }
                }
            }
        }
    }
}

#[derive(Script, ScriptHook)]
pub struct App {
    #[live]
    ui: WidgetRef,
    /// The last text that evaluated, shown while a newer one does not.
    #[rust]
    good: String,
    #[rust]
    settle: Timer,
    #[rust]
    started: bool,
    /// `--stream`: the versions, the player while one plays, and its clock.
    #[rust]
    versions: Vec<String>,
    #[rust]
    player: Option<stream::Player>,
    /// The presenter clicked into the code: the stream waits (and their
    /// edits apply live) until `deck.next` or the play button resumes it.
    #[rust]
    paused: bool,
    #[rust]
    tick: NextFrame,
    #[rust]
    last_time: Option<f64>,
    #[rust]
    stats: StreamStats,
}

/// What a play cost, logged when it ends: the longest gap between frames and
/// the longest evaluation, so a stall shows in the log.
#[derive(Default)]
struct StreamStats {
    started: f64,
    frames: usize,
    max_gap: f64,
    evals: usize,
    max_eval: f64,
}

fn arg_value(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|arg| arg == name).and_then(|index| args.get(index + 1)).cloned()
}

/// The versions of `--stream <folder>`: its `.splash` files in name order.
fn stream_versions() -> Vec<String> {
    let Some(folder) = arg_value("--stream") else { return Vec::new() };
    // A bare name is one of the bundled streams (streams/<name> beside this example).
    let folder = if folder.contains('/') { folder } else { format!("{}/streams/{folder}", env!("CARGO_MANIFEST_DIR")) };
    let mut paths: Vec<std::path::PathBuf> = match std::fs::read_dir(&folder) {
        Ok(dir) => dir.filter_map(|entry| entry.ok().map(|entry| entry.path())).filter(|path| path.extension().is_some_and(|ext| ext == "splash")).collect(),
        Err(error) => { log!("splash-live: --stream {folder}: {error}"); return Vec::new(); }
    };
    paths.sort();
    paths.iter().filter_map(|path| std::fs::read_to_string(path).map_err(|error| log!("splash-live: {}: {error}", path.display())).ok()).collect()
}

/// The starting text from the command line.
fn start_text() -> String {
    let value = arg_value;
    if let Some(path) = value("--start") {
        match std::fs::read_to_string(&path) {
            Ok(text) => return text,
            Err(error) => log!("splash-live: --start {path}: {error}"),
        }
    }
    match value("--preset").as_deref() {
        Some("shader") => PRESET_SHADER.into(),
        Some("empty") => String::new(),
        _ => PRESET_UI.into(),
    }
}

impl App {
    /// Put `text` in the editor whole (a start text, a check, an empty pane).
    fn set_code(&mut self, cx: &mut Cx, text: &str) {
        if let Some(mut view) = self.ui.widget(cx, ids!(code)).borrow_mut::<CodeView>() {
            view.set_text_for_path(cx, CODE_PATH, text);
            view.lazy_init_session();
        }
    }

    /// Apply the stream's edits of this frame to the editor's document (each
    /// one edit, re-highlighting only the lines it touches) and put the caret
    /// after the last, scrolled into view.
    fn apply_edits(&mut self, cx: &mut Cx, edits: &[stream::EditOp], caret: stream::LinePos) {
        let code = self.ui.widget(cx, ids!(code));
        let Some(mut view) = code.borrow_mut::<CodeView>() else { return };
        view.lazy_init_session();
        let pos = |(line_index, byte_index): stream::LinePos| Position { line_index, byte_index };
        let session = view.session.as_mut().unwrap();
        for edit in edits {
            session.document().replace_range(pos(edit.start), pos(edit.end), edit.text.as_str().into());
        }
        session.handle_changes();
        session.move_to(pos(caret), Affinity::Before, NewGroup::No);
        view.editor.keep_cursor_in_view = KeepCursorInView::Once;
        view.editor.redraw(cx);
    }

    /// Evaluate the code pane's text; keep the last good picture when it
    /// does not evaluate (both happen in one event: no frame in between).
    fn evaluate(&mut self, cx: &mut Cx) -> bool {
        let text = self.ui.widget(cx, ids!(code)).text();
        let errors = show(cx, &self.ui, &text).errors;
        if text.trim().is_empty() {
            self.good.clear();
            self.ui.label(cx, ids!(status)).set_text(cx, "");
            return true;
        }
        if errors.is_empty() {
            self.good = text;
            self.ui.label(cx, ids!(status)).set_text(cx, "");
            true
        } else {
            if !self.good.is_empty() { self.ui.splash(cx, ids!(preview)).set_text(cx, &format!("{}{}", layout_prefix(), self.good)); }
            let first = errors.iter().flat_map(|error| error.lines()).map(str::trim).find(|line| !line.is_empty()).unwrap_or("does not evaluate").to_string();
            log!("splash-live: not evaluated: {}", errors.join(" | "));
            // One short line, and none while a stream writes (it is mid-sentence
            // by design); a presenter's edit gets it.
            let short: String = first.chars().take(96).collect();
            let shown = if self.player.is_some() && !self.paused { String::new() } else { short };
            self.ui.label(cx, ids!(status)).set_text(cx, &shown);
            false
        }
    }

    /// Start (or restart) the stream from an empty pane.
    fn play(&mut self, cx: &mut Cx) {
        if self.versions.is_empty() { return; }
        let cps = arg_value("--cps").and_then(|cps| cps.parse().ok()).unwrap_or(320.0);
        let player = stream::Player::new(&self.versions, cps);
        log!("splash-live: stream of {} versions, {:.1} s at {cps} cps", self.versions.len(), player.duration());
        self.player = Some(player);
        self.paused = false;
        self.good.clear();
        self.set_code(cx, "");
        // An empty body would tear the isolate down and the first line of the
        // stream would pay for a new one (and its widget library): keep it,
        // showing nothing.
        self.ui.splash(cx, ids!(preview)).set_text(cx, &format!("{}{WARM}", layout_prefix()));
        self.ui.label(cx, ids!(status)).set_text(cx, "");
        self.last_time = None;
        self.stats = StreamStats::default();
        // The button says where the stream is (a demo waits for "replay").
        self.ui.widget(cx, ids!(play)).set_text(cx, "writing");
        self.tick = cx.new_next_frame();
    }

    /// One frame of the stream: advance the text, show it, follow the caret,
    /// evaluate when the text is whole again.
    fn stream_frame(&mut self, cx: &mut Cx, time: f64) {
        if self.paused { return; }
        let Some(player) = &mut self.player else { return };
        let dt = match self.last_time { Some(last) => time - last, None => { self.stats.started = time; 0.0 } };
        self.last_time = Some(time);
        self.stats.frames += 1;
        self.stats.max_gap = self.stats.max_gap.max(dt);
        if dt > 0.034 { log!("splash-live: frame gap {:.1} ms at {:.2} s ({} bytes written)", dt * 1000.0, time - self.stats.started, player.text.len()); }
        // A long gap (a hitch elsewhere) does not dump a burst of code at once.
        let changed = player.advance(dt.min(0.05));
        let finished = player.finished();
        let at_boundary = player.at_boundary;
        if changed {
            let text = player.text.clone();
            let edits = std::mem::take(&mut player.edits);
            let caret = stream::line_pos(&text, player.caret);
            self.apply_edits(cx, &edits, caret);
            if at_boundary && stream::balanced(&text) {
                let start = std::time::Instant::now();
                self.evaluate(cx);
                self.stats.evals += 1;
                let took = start.elapsed().as_secs_f64();
                self.stats.max_eval = self.stats.max_eval.max(took);
                if took > 0.025 { log!("splash-live: evaluation of {} bytes took {:.1} ms", text.len(), took * 1000.0); }
            }
        }
        if finished {
            self.player = None;
            self.paused = false;
            self.ui.widget(cx, ids!(play)).set_text(cx, "replay");
            let s = &self.stats;
            log!("splash-live: stream done in {:.2} s, {} frames, longest frame gap {:.1} ms, {} evaluations, longest evaluation {:.1} ms",
                time - s.started, s.frames, s.max_gap * 1000.0, s.evals, s.max_eval * 1000.0);
        } else {
            self.tick = cx.new_next_frame();
        }
    }

    /// The presenter clicked into the code while the stream writes: it waits.
    fn pause(&mut self, cx: &mut Cx) {
        if self.player.is_none() || self.paused { return; }
        self.paused = true;
        self.ui.widget(cx, ids!(play)).set_text(cx, "resume");
        log!("splash-live: stream paused (the presenter has the code)");
    }

    /// Go on writing from the text as it stands (with the presenter's edits).
    fn resume(&mut self, cx: &mut Cx) {
        let text = self.ui.widget(cx, ids!(code)).text();
        let Some(player) = &mut self.player else { return };
        player.resume_from(&text);
        self.paused = false;
        self.last_time = None;
        self.ui.widget(cx, ids!(play)).set_text(cx, "writing");
        self.tick = cx.new_next_frame();
        log!("splash-live: stream resumed");
    }

    /// Write the rest at once (the presenter's Next while it writes).
    fn finish(&mut self, cx: &mut Cx) {
        let Some(player) = &mut self.player else { return };
        player.finish();
        let edits = std::mem::take(&mut player.edits);
        let caret = stream::line_pos(&player.text, player.caret);
        self.apply_edits(cx, &edits, caret);
        self.evaluate(cx);
        self.player = None;
        self.paused = false;
        self.ui.widget(cx, ids!(play)).set_text(cx, "replay");
        log!("splash-live: stream finished at once");
    }

    /// DECK's Next while this slide's demo runs (`App{next: true}`): a
    /// paused stream goes on, a writing one finishes; otherwise nothing.
    fn deck_next(&mut self, cx: &mut Cx) {
        if self.player.is_none() { return; }
        if self.paused { self.resume(cx) } else { self.finish(cx) }
    }

    /// `--check`: evaluate every version once and exit.
    fn check(&mut self, cx: &mut Cx) {
        let mut failed = 0;
        for (index, version) in self.versions.clone().iter().enumerate() {
            self.set_code(cx, version);
            self.good.clear();
            let ok = self.evaluate(cx);
            log!("splash-live: check version {}: {}", index + 1, if ok { "evaluates" } else { "DOES NOT EVALUATE" });
            if !ok { failed += 1; }
        }
        log!("splash-live: check done, {failed} failed");
        std::process::exit(if failed == 0 { 0 } else { 1 });
    }
}

impl MatchEvent for App {
    fn handle_startup(&mut self, cx: &mut Cx) {
        if self.started { return; }
        self.started = true;
        REMOTE.with_borrow_mut(|remote| *remote = Remote { ui: self.ui.clone(), shown: Shown::default() });
        register_app_command(
            "splash",
            "eval b64=<base64> [w=] [h=] [bg=rrggbb] | load path=<file> [w=] [h=] [bg=rrggbb] | status",
            "replace the preview with this Splash source (evaluated before the answer); status: errors, eval ms, source bytes, window size",
            splash_params,
            splash_command,
        );
        // The script sizes the window it creates; a host that opens it at a
        // frame of its own is asked again.
        let canvas = canvas();
        if canvas.preview { self.ui.window(cx, ids!(main_window)).resize(cx, canvas.size); }
        self.versions = stream_versions();
        if std::env::args().any(|arg| arg == "--check") {
            self.check(cx);
            return;
        }
        if !self.versions.is_empty() {
            self.ui.widget(cx, ids!(play)).set_visible(cx, true);
            self.ui.splash(cx, ids!(preview)).set_text(cx, &format!("{}{WARM}", layout_prefix()));
            if std::env::args().any(|arg| arg == "--autoplay") { self.play(cx); }
            return;
        }
        let text = start_text();
        self.set_code(cx, &text);
        self.evaluate(cx);
    }

    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        if self.ui.button(cx, ids!(play)).clicked(actions) {
            if self.paused { self.resume(cx) } else { self.play(cx) }
            return;
        }
        // The stream sets the text itself; only a hand edit waits to settle.
        let code = self.ui.widget(cx, ids!(code)).widget_uid();
        let edited = actions.filter_widget_actions(code).any(|action| matches!(action.cast::<CodeViewAction>(), CodeViewAction::Changed));
        // A hand edit (after the stream, or while it waits) applies live
        // through the same evaluation, once the typing settles.
        if (self.player.is_none() || self.paused) && edited {
            cx.stop_timer(self.settle);
            self.settle = cx.start_timeout(SETTLE_SECONDS);
        }
    }

    fn handle_timer(&mut self, cx: &mut Cx, event: &TimerEvent) {
        if self.settle.is_timer(event).is_some() {
            self.settle = Timer::empty();
            let ok = self.evaluate(cx);
            log!("splash-live: hand edit {}", if ok { "applied" } else { "does not evaluate: the last good picture stays" });
        }
    }
}

impl AppMain for App {
    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        crate::makepad_widgets::script_mod(vm);
        makepad_code_editor::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        if let Some(frame) = self.tick.is_event(event) {
            self.stream_frame(cx, frame.time);
        }
        match event {
            // A press in the code takes it over: the stream waits.
            Event::MouseDown(down) if self.player.is_some() => {
                let pane = self.ui.widget(cx, ids!(code_column)).area().rect(cx);
                if pane.contains(down.abs) && !self.ui.widget(cx, ids!(play)).area().rect(cx).contains(down.abs) {
                    self.pause(cx);
                }
            }
            Event::Custom(message) if message == "deck.next" => self.deck_next(cx),
            _ => {}
        }
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
        // Frameless `--preview` windows have no caption bar; keep a slim top drag strip
        // so desktop prototypes can be moved without adding chrome pixels.
        if let Event::WindowDragQuery(dq) = event {
            if canvas().preview
                && matches!(dq.response.get(), WindowDragQueryResponse::NoAnswer)
                && dq.abs.y < 24.0
            {
                dq.response.set(WindowDragQueryResponse::Caption);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_arguments_parse_or_are_refused() {
        assert_eq!(parse_size("390x844"), Some(dvec2(390.0, 844.0)));
        for bad in ["390", "390x", "x844", "0x844", "-1x844", "390.5x844"] {
            assert_eq!(parse_size(bad), None, "size {bad}");
        }
        assert_eq!(parse_color("#ff8000"), Some(vec4(1.0, 128.0 / 255.0, 0.0, 1.0)));
        assert_eq!(parse_color("000000"), Some(vec4(0.0, 0.0, 0.0, 1.0)));
        for bad in ["fff", "ff80000", "+f8000", "gg0000", "##ff8000"] {
            assert_eq!(parse_color(bad), None, "color {bad}");
        }
        assert_eq!(decode_source("Vmlld3t9Cg==").as_deref(), Ok("View{}\n"));
        assert!(decode_source("Vmlld3t9Cg").is_err(), "unpadded");
        assert!(decode_source("Vm!s").is_err(), "not base64");
        assert!(decode_source("//4=").is_err(), "not UTF-8");
    }
}
