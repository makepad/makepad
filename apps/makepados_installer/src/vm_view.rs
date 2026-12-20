#![forbid(unsafe_code)]

use crate::vm_image::{self, Build, Console};
use makepad_os_core::{
    abi::{VirtioInputEvent, EV_ABS, EV_KEY, EV_REL, EV_SYN},
    touchpad_gesture::{BTN_LEFT, REL_HWHEEL, REL_WHEEL},
};
use makepad_os_kvm::{ImageRun, vm_runner::{BootMetrics, VmArch, VmRunConfig, FB_WIDTH, FB_HEIGHT}};
use makepad_widgets::{
    makepad_platform::{file_dialogs::{FileDialog, FileDialogAction}, thread::{SignalToUI, ThreadOptions}},
    *,
};
use std::{collections::VecDeque, path::PathBuf, sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError}};

enum Request {
    Make(Build),
    Run(ImageRun, Receiver<()>),
}

enum Update {
    Phase(&'static str),
    Started(Console),
    Done(Result<String, String>),
}

struct Worker {
    commands: SyncSender<Request>,
    updates: Receiver<Update>,
}

impl Worker {
    fn new(cx: &Cx) -> Result<Self, String> {
        // One operation in flight, with one completion or progress message
        // pending. Backpressure applies only to the worker.
        let (commands, jobs) = sync_channel(1);
        let (events, updates) = sync_channel(1);
        let options = ThreadOptions { name: Some("installer-image".into()), ..Default::default() };
        cx.thread_spawner().spawn_worker(options, move || {
            let publish = |event| {
                if events.send(event).is_ok() { SignalToUI::set_ui_signal(); }
            };
            while let Ok(request) = jobs.recv() {
                let result = match request {
                    Request::Make(b) => vm_image::make_image(b, |msg| publish(Update::Phase(msg)))
                        .map(|report| report.summary()),
                    Request::Run(run, stop) => vm_image::run_image(run, stop, |c| publish(Update::Started(c)))
                        .map(|m| format!("VM stopped · {}", badge(&m))),
                };
                publish(Update::Done(result));
            }
        }).map_err(|e| format!("Cannot start image worker: {e:?}"))?.detach();
        Ok(Self { commands, updates })
    }
}

fn badge(m: &BootMetrics) -> String {
    let n = |v: Option<u64>| v.map_or_else(|| "–".to_string(), |v| v.to_string());
    if let Some(launch) = m.launch {
        let v = match launch {
            Ok(v) => v,
            Err(e) => return format!("Invalid launch verdict · {e}"),
        };
        let outcome = match (v.miss, m.legacy_failure()) {
            (Some(reason), _) => format!("Miss · {}", reason.as_str()),
            (_, Some(reason)) => reason.into(),
            _ if m.warm_hit => format!("Warm · gen {}", v.generation),
            _ => format!("Not warm · gen {} · linked {}/{} · missing {} · compiled {} · demand {} · urgent {}",
                v.generation, v.linked, v.required, v.missing, v.compiled, v.demand, v.urgent),
        };
        return format!("Front {} · {outcome} · Frame 1  {} µs · elapsed {} µs",
            v.front.as_str(), n(v.first_present_us), v.elapsed_us);
    }
    if let Some(reason) = m.legacy_failure() { return reason.into(); }
    format!("Frame 1  {} ms    code_snap  {} ms    compiled  {}    misses  {}",
        n(m.frame1_ms), n(m.code_snap_ms), n(m.compiled), m.missing_slots)
}

#[derive(Default)]
pub(crate) struct VmView {
    worker: Option<Worker>,
    pending: Option<Request>,
    busy: bool,
    options: bool,
    status: String,
    stop: Option<SyncSender<()>>,
    stopping: bool,
    live: Option<Live>,
    next: NextFrame,
}

impl VmView {
    pub fn start(&mut self, cx: &mut Cx, ui: &WidgetRef) -> bool {
        let run = vm_image::interactive();
        let arch = run.as_ref().map_or_else(|| VmRunConfig::default().arch, |r| r.config.arch);
        ui.drop_down(cx, ids!(vm_arch)).set_selected_item(cx, usize::from(arch == VmArch::Aarch64));
        ui.text_input(cx, ids!(vm_path)).set_text(cx, "makepados.mkpos.img");
        let Some(run) = run else { return false };
        ui.radio_button(cx, ids!(target_apple)).set_active(cx, false, Animate::No);
        ui.radio_button(cx, ids!(target_vm)).set_active(cx, true, Animate::No);
        ui.text_input(cx, ids!(vm_path)).set_text(cx, &run.config.image_path.to_string_lossy());
        self.launch(cx, run);
        true
    }

    pub fn busy(&self) -> bool { self.busy }

    pub fn close_blocked(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        if self.stop.is_some() {
            self.stop();
        } else {
            self.status = "Finishing the image. Please wait before closing.".into();
        }
        self.render(cx, ui);
    }

    fn launch(&mut self, cx: &mut Cx, run: ImageRun) {
        let (tx, stop) = sync_channel(1);
        self.stop = Some(tx);
        self.stopping = false;
        self.submit(cx, Request::Run(run, stop));
    }

    fn stop(&mut self) {
        if let Some(stop) = &self.stop {
            // A full channel already holds the only possible command.
            let _ = stop.try_send(());
            self.stopping = true;
        }
    }

    fn submit(&mut self, cx: &mut Cx, request: Request) {
        if self.worker.is_none() {
            match Worker::new(cx) {
                Ok(worker) => self.worker = Some(worker),
                Err(why) => {
                    self.stop = None;
                    self.status = why;
                    return;
                }
            }
        }
        self.busy = true;
        self.pending = Some(request);
        self.status = "Preparing image…".into();
        self.dispatch();
    }

    fn dispatch(&mut self) {
        if let (Some(worker), Some(job)) = (&self.worker, self.pending.take()) {
            if let Err(e) = worker.commands.try_send(job) { self.pending = Some(match e {
                std::sync::mpsc::TrySendError::Full(job) | std::sync::mpsc::TrySendError::Disconnected(job) => job,
            }); }
        }
    }

    pub fn actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if ui.button(cx, ids!(vm_stop)).clicked(actions) { self.stop(); }
        if self.busy { return; }
        for action in actions {
            if let Some(dialog) = action.downcast_ref::<FileDialogAction>() {
                let id = dialog.id();
                if let Some(path) = dialog.path() {
                    let field = if id == live_id!(vm_kernel) { ids!(vm_kernel) }
                        else if id == live_id!(vm_path) { ids!(vm_path) } else { continue };
                    ui.text_input(cx, field).set_text(cx, &path.to_string_lossy());
                    self.status.clear();
                }
            }
        }
        if ui.button(cx, ids!(vm_kernel_pick)).clicked(actions) {
            cx.open_select_file_dialog(FileDialog::new().set_id(live_id!(vm_kernel)));
        }
        if ui.button(cx, ids!(vm_open)).clicked(actions) {
            cx.open_select_file_dialog(FileDialog::new().set_id(live_id!(vm_path))
                .add_filter("MakepadOS image".into(), vec!["img".into()]));
        }
        if ui.button(cx, ids!(vm_save)).clicked(actions) {
            cx.open_save_file_dialog(FileDialog::new().set_id(live_id!(vm_path))
                .set_filename("makepados.mkpos.img".into()));
        }
        if ui.button(cx, ids!(vm_options)).clicked(actions) { self.options = !self.options; }
        if ui.check_box(cx, ids!(vm_prewarm)).changed(actions) == Some(true) { self.options = true; }
        let make = ui.button(cx, ids!(vm_make)).clicked(actions);
        if !make && !ui.button(cx, ids!(vm_run)).clicked(actions) { return; }
        let arch = if ui.drop_down(cx, ids!(vm_arch)).selected_item() == 0 { VmArch::X86_64 } else { VmArch::Aarch64 };
        let path = |id: &[LiveId]| {
            let text = ui.text_input(cx, id).text();
            (!text.trim().is_empty()).then(|| PathBuf::from(text.trim()))
        };
        let Some(out) = path(ids!(vm_path)) else {
            self.status = "Choose an image path.".into();
            return;
        };
        if make {
            let mut b = Build::new(arch, path(ids!(vm_kernel)).unwrap_or_default(), out);
            b.jit = path(ids!(vm_jit));
            b.std = path(ids!(vm_std));
            b.git = path(ids!(vm_git));
            b.commercial = path(ids!(vm_commercial));
            b.cache = path(ids!(vm_cache));
            b.loader = path(ids!(vm_loader));
            b.signature = path(ids!(vm_sig));
            if ui.drop_down(cx, ids!(vm_app)).selected_item() == 1 { b.app = "dso".into(); }
            b.prewarm = ui.check_box(cx, ids!(vm_prewarm)).active(cx);
            self.options = false;
            self.submit(cx, Request::Make(b));
        } else {
            let config = VmRunConfig { image_path: out, arch, ..Default::default() };
            self.launch(cx, ImageRun { config, serial_log: None });
        }
    }

    pub fn render(&self, cx: &mut Cx, ui: &WidgetRef) {
        let running = self.stop.is_some();
        ui.widget(cx, ids!(vm_form)).set_visible(cx, !running);
        ui.widget(cx, ids!(vm_live)).set_visible(cx, running);
        ui.widget(cx, ids!(vm_files)).set_visible(cx, self.options);
        ui.button(cx, ids!(vm_options)).set_text(cx, if self.options { "Boot files ▾" } else { "Boot files ▸" });
        for id in [ids!(vm_make), ids!(vm_run), ids!(vm_open), ids!(vm_save), ids!(vm_kernel_pick)] {
            ui.button(cx, id).set_enabled(cx, !self.busy);
        }
        ui.button(cx, ids!(vm_stop)).set_enabled(cx, !self.stopping);
        if running && (self.live.is_none() || self.stopping) {
            ui.label(cx, ids!(vm_badge.text)).set_text(cx, if self.stopping { "Stopping and flushing disk…" } else { "Starting virtual machine…" });
        }
        let hint = "Choose a kernel to build a new image, or open an image to run it here.";
        ui.label(cx, ids!(vm_status)).set_text(cx, if self.status.is_empty() { hint } else { &self.status });
    }

    pub fn event(&mut self, cx: &mut Cx, ui: &WidgetRef, event: &Event, visible: bool) {
        if !self.busy { return; }
        if let Some(worker) = &self.worker {
            let mut changed = false;
            loop {
                let update = match worker.updates.try_recv() {
                    Ok(update) => update,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.worker = None;
                        self.pending = None;
                        self.busy = false;
                        self.stop = None;
                        self.live = None;
                        self.status = "Image worker disconnected.".into();
                        changed = true;
                        break;
                    }
                };
                changed = true;
                match update {
                    Update::Phase(msg) => self.status = format!("{msg}…"),
                    Update::Started(console) => {
                        self.live = Some(Live::new(cx, ui, console));
                        self.next = cx.new_next_frame();
                    }
                    Update::Done(result) => {
                        self.busy = false;
                        self.stop = None;
                        self.live = None;
                        ui.image(cx, ids!(vm_frame)).set_texture(cx, None);
                        self.status = result.unwrap_or_else(|e| e);
                    }
                }
            }
            if self.pending.is_some() { self.dispatch(); }
            if changed { self.render(cx, ui); ui.redraw(cx); }
        }
        let Some(live) = &mut self.live else { return };
        if self.next.is_event(event).is_some() {
            if visible { live.refresh(cx, ui); }
            live.flush();
            self.next = cx.new_next_frame();
        }
        if visible { live.input(cx, ui, event); } else { live.release_keys(); }
    }
}

struct Live {
    console: Console,
    generation: u64,
    bgra: Vec<u8>,
    texture: Texture,
    cursor: usize,
    serial: Vec<u8>,
    metrics: BootMetrics,
    backlog: VecDeque<VirtioInputEvent>,
    pressed: Vec<u16>,
    scroll: Vec2d,
}

impl Live {
    fn new(cx: &mut Cx, ui: &WidgetRef, console: Console) -> Self {
        let (width, height) = (FB_WIDTH as usize, FB_HEIGHT as usize);
        let texture = Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
            width, height, data: Some(vec![0xff000000; width * height]), updated: TextureUpdated::Full,
        });
        ui.image(cx, ids!(vm_frame)).set_texture(cx, Some(texture.clone()));
        let metrics = BootMetrics::default();
        ui.label(cx, ids!(vm_badge.text)).set_text(cx, &badge(&metrics));
        ui.label(cx, ids!(vm_serial)).set_text(cx, "Waiting for serial output…");
        Self {
            console, texture, metrics, generation: 0, bgra: vec![0; width * height * 4],
            cursor: 0, serial: Vec::new(), backlog: VecDeque::new(), pressed: Vec::new(), scroll: Vec2d::default(),
        }
    }

    fn refresh(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        // copy_if_changed checks the atomic generation before touching pixels.
        if let Some(generation) = self.console.display.copy_if_changed(self.generation, &mut self.bgra) {
            self.generation = generation;
            let mut pixels = self.texture.take_vec_u32(cx);
            for (dst, src) in pixels.iter_mut().zip(self.bgra.chunks_exact(4)) {
                *dst = u32::from_le_bytes([src[0], src[1], src[2], 255]);
            }
            self.texture.put_back_vec_u32(cx, pixels, None);
            ui.image(cx, ids!(vm_frame)).redraw(cx);
        }
        let start = self.serial.len();
        if !self.console.serial.try_read(&mut self.cursor, &mut self.serial) { return; }
        let Some(end) = self.serial[start..].iter().rposition(|b| matches!(b, b'\r' | b'\n')) else { return };
        let end = start + end + 1;
        let old = self.metrics.clone();
        let mut last = None;
        for line in self.serial[..end].split(|b| matches!(b, b'\r' | b'\n')).filter(|s| !s.is_empty()) {
            self.metrics.observe(&String::from_utf8_lossy(line));
            last = Some(line);
        }
        if let Some(line) = last {
            ui.label(cx, ids!(vm_serial)).set_text(cx, &String::from_utf8_lossy(line));
        }
        if old != self.metrics { ui.label(cx, ids!(vm_badge.text)).set_text(cx, &badge(&self.metrics)); }
        self.serial.drain(..end);
    }

    fn flush(&mut self) {
        while let Some(&event) = self.backlog.front() {
            if self.console.input.try_push(event).is_err() { break; }
            self.backlog.pop_front();
        }
    }

    fn push(&mut self, ty: u16, code: u16, value: i32) {
        let event = VirtioInputEvent::new(ty, code, value);
        if !self.backlog.is_empty() || self.console.input.try_push(event).is_err() {
            self.backlog.push_back(event);
        }
    }

    fn key(&mut self, code: u16, value: i32) {
        if value == 0 {
            let Some(i) = self.pressed.iter().position(|k| *k == code) else { return };
            self.pressed.swap_remove(i);
        } else if !self.pressed.contains(&code) {
            self.pressed.push(code);
        }
        self.push(EV_KEY, code, value);
        self.push(EV_SYN, 0, 0);
    }

    fn release_keys(&mut self) {
        while let Some(code) = self.pressed.pop() {
            self.push(EV_KEY, code, 0);
            self.push(EV_SYN, 0, 0);
        }
    }

    fn pointer(&mut self, rect: Rect, abs: Vec2d) {
        let axis = |offset: f64, size: f64| (65535. * (offset / size).clamp(0., 1.)).round() as i32;
        self.push(EV_ABS, 0, axis(abs.x - rect.pos.x, rect.size.x));
        self.push(EV_ABS, 1, axis(abs.y - rect.pos.y, rect.size.y));
        self.push(EV_SYN, 0, 0);
    }

    fn input(&mut self, cx: &mut Cx, ui: &WidgetRef, event: &Event) {
        if !matches!(event, Event::MouseMove(_) | Event::MouseDown(_) | Event::MouseUp(_) |
            Event::Scroll(_) | Event::KeyDown(_) | Event::KeyUp(_) | Event::WindowLostFocus(_)) { return; }
        let area = ui.widget(cx, ids!(vm_frame)).area();
        let rect = area.rect(cx);
        let button = |b: MouseButton| BTN_LEFT + b.bits().trailing_zeros() as u16;
        match event {
            Event::MouseMove(e) if rect.contains(e.abs) || self.pressed.iter().any(|k| *k >= BTN_LEFT) => {
                self.pointer(rect, e.abs);
            }
            Event::MouseDown(e) if rect.contains(e.abs) => {
                cx.set_key_focus(area);
                self.pointer(rect, e.abs);
                self.key(button(e.button), 1);
            }
            Event::MouseUp(e) => self.key(button(e.button), 0),
            Event::Scroll(e) if rect.contains(e.abs) => {
                // Retain sub-detent trackpad movement between events.
                self.scroll += e.scroll;
                let x = (self.scroll.x / 40.) as i32;
                let y = (self.scroll.y / 40.) as i32;
                self.scroll.x -= f64::from(x) * 40.;
                self.scroll.y -= f64::from(y) * 40.;
                if x != 0 { self.push(EV_REL, REL_HWHEEL, x); }
                if y != 0 { self.push(EV_REL, REL_WHEEL, -y); }
                if x != 0 || y != 0 { self.push(EV_SYN, 0, 0); }
                e.handled_x.set(true);
                e.handled_y.set(true);
            }
            Event::KeyDown(e) => {
                if let Some(code) = evdev(e.key_code) { self.key(code, if e.is_repeat { 2 } else { 1 }); }
            }
            Event::KeyUp(e) => {
                if let Some(code) = evdev(e.key_code) { self.key(code, 0); }
            }
            Event::WindowLostFocus(_) => self.release_keys(),
            _ => {}
        }
    }
}

fn evdev(key: KeyCode) -> Option<u16> {
    use KeyCode::*;
    Some(match key {
        Escape => 1, Key1 => 2, Key2 => 3, Key3 => 4, Key4 => 5, Key5 => 6, Key6 => 7,
        Key7 => 8, Key8 => 9, Key9 => 10, Key0 => 11, Minus => 12, Equals => 13, Backspace => 14, Tab => 15,
        KeyQ => 16, KeyW => 17, KeyE => 18, KeyR => 19, KeyT => 20, KeyY => 21, KeyU => 22, KeyI => 23,
        KeyO => 24, KeyP => 25, LBracket => 26, RBracket => 27, ReturnKey => 28, Control => 29,
        KeyA => 30, KeyS => 31, KeyD => 32, KeyF => 33, KeyG => 34, KeyH => 35, KeyJ => 36, KeyK => 37,
        KeyL => 38, Semicolon => 39, Quote => 40, Backtick => 41, Shift => 42, Backslash => 43,
        KeyZ => 44, KeyX => 45, KeyC => 46, KeyV => 47, KeyB => 48, KeyN => 49, KeyM => 50,
        Comma => 51, Period => 52, Slash => 53, NumpadMultiply => 55, Alt => 56, Space => 57, Capslock => 58,
        F1 => 59, F2 => 60, F3 => 61, F4 => 62, F5 => 63, F6 => 64, F7 => 65, F8 => 66, F9 => 67, F10 => 68,
        Numlock => 69, ScrollLock => 70, Numpad7 => 71, Numpad8 => 72, Numpad9 => 73, NumpadSubtract => 74,
        Numpad4 => 75, Numpad5 => 76, Numpad6 => 77, NumpadAdd => 78, Numpad1 => 79, Numpad2 => 80,
        Numpad3 => 81, Numpad0 => 82, NumpadDecimal => 83, F11 => 87, F12 => 88, NumpadEnter => 96,
        NumpadDivide => 98, PrintScreen => 99, Home => 102, ArrowUp => 103, PageUp => 104, ArrowLeft => 105,
        ArrowRight => 106, End => 107, ArrowDown => 108, PageDown => 109, Insert => 110, Delete => 111,
        NumpadEquals => 117, Pause => 119, Logo => 125, Back => 158, Unknown => return None,
    })
}
