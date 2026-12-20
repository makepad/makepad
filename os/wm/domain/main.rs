//! makepad-wm as a MakepadOS domain: the store's `/apps/makepad_wm/src/main.rs`.
//!
//! The image compiles this file with `font8x16.rs`, `surface.rs`, `input.rs` and
//! `compositor.rs` beside it (the same sources the workspace crate `makepad-os-wm` tests on
//! the host) and runs `main` in a domain of its own. `main` starts the input pump and then
//! drives the `Compositor`:
//!
//! - it sleeps in `wait_work` until something happened: a surface made, committed or gone, or
//!   input queued (no polling: an idle window manager costs nothing);
//! - input from the queue goes through the compositor's rules (focus, `Alt+Tab`, the titlebar
//!   drag) to the apps, in content-local pixels;
//! - the surface list is read again: new surfaces get windows, gone ones lose them, the tiles
//!   are laid out again and each app hears its new size; a new commit damages its window;
//! - the damaged rectangle is composed into the cursor-free frame (each damaged window's
//!   committed pixels copied out of the image into one scratch buffer) and presented: the image
//!   keeps it for remote desktops and puts it, with the cursor over it, on the screen.
//!
//! With the image's GPU compositor (`host::wm_gpu_available()`), the frame is not composed
//! here: `Compositor::build_gpu_scene` lists the desktop as operations and the image runs them
//! on the GPU (`host::wm_gpu_present_scene`), surfaces drawn on the GPU included, with no copy of
//! their pixels through this domain. A scene the image refuses (or one past `WM_GPU_MAX_OPS`)
//! is composed here as before, so a frame is never lost.
//!
//! "Switch OS": the image names the OS a restart returns to (`host::return_os`); once the user
//! confirms the compositor's dialog, a thread of this domain asks the image to restart
//! (`host::switch_os`), so the loop keeps drawing "Restarting into ...". A restart that works never
//! returns; one that returns is shown in the dialog.
//!
//! The input pump is a thread of this domain: it sleeps in the input device's wait, turns each
//! evdev event into window manager events (`input::EvdevTranslator`) and puts them in the
//! image's input queue, the same queue a remote desktop's input goes into.

pub mod compositor;
pub mod font8x16;
pub mod input;
mod input_abi;
pub mod surface;

use compositor::{cursor_rect, Compositor, Dispatch, ReturnOs};
use makepados_host_api as host;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use surface::{
    cursor_shape, WmGpuFrameDesc, WmGpuOp, WmInputEvent, WmRect, WM_EV_CLIPBOARD_READY,
    WM_EV_IME_CANCEL, WM_EV_IME_COMMIT, WM_EV_IME_PREEDIT, WM_EV_TEXT_UTF8, WM_GPU_MAX_OPS,
};

/// As many surfaces as the image holds.
const MAX_SURFACES: usize = 32;
/// The longest title the image keeps.
const TITLE_CAP: usize = 64;
/// The restart thread has not answered (a restart that works never does).
const SWITCH_PENDING: i32 = i32::MIN;

fn to_host(ev: &WmInputEvent) -> host::surface::WmInputEvent {
    host::surface::WmInputEvent { kind: ev.kind, a: ev.a, b: ev.b, mods: ev.mods, timestamp_ns: ev.timestamp_ns }
}

fn from_host(ev: &host::surface::WmInputEvent) -> WmInputEvent {
    WmInputEvent { kind: ev.kind, a: ev.a, b: ev.b, mods: ev.mods, timestamp_ns: ev.timestamp_ns }
}

fn rect_to_host(r: WmRect) -> host::surface::WmRect {
    host::surface::WmRect { x: r.x, y: r.y, w: r.w, h: r.h }
}

fn frame_desc_to_host(d: &WmGpuFrameDesc) -> host::surface::WmGpuFrameDesc {
    host::surface::WmGpuFrameDesc {
        width: d.width,
        height: d.height,
        topology_hash: d.topology_hash,
        dirty: rect_to_host(d.dirty),
        cursor_x: d.cursor_x,
        cursor_y: d.cursor_y,
        cursor_shape: d.cursor_shape,
        cursor_visible: d.cursor_visible,
        _pad: [0; 2],
    }
}

fn gpu_op_to_host(op: &WmGpuOp) -> host::surface::WmGpuOp {
    host::surface::WmGpuOp {
        kind: op.kind,
        surface_id: op.surface_id,
        src_x: op.src_x,
        src_y: op.src_y,
        dst_x: op.dst_x,
        dst_y: op.dst_y,
        width: op.width,
        height: op.height,
        color: op.color,
        alpha: op.alpha,
    }
}

/// The input pump: virtio-input's events, translated, into the window manager's queue.
fn input_pump(screen_w: u32, screen_h: u32) {
    let mut events = [host::input::EvdevEvent::default(); 64];
    let mut translator = input::EvdevTranslator::new(screen_w as i32 / 2, screen_h as i32 / 2);
    let mut out: Vec<WmInputEvent> = Vec::with_capacity(64);
    let mut seen = 0u64;
    while !host::should_stop() {
        // Sleeps until the device has events, 200 ms at most (to see a stop).
        let n = host::input_poll_events(&mut events, 200_000_000);
        if n < 0 {
            eprintln!("makepad-wm: no input device ({n}): the input pump ends");
            return;
        }
        if n > 0 && seen == 0 {
            println!("[makepad-wm] virtio-input: events arriving");
        }
        seen += n as u64;
        for ev in &events[..n as usize] {
            translator.feed(input::EvdevEvent::new(ev.event_type, ev.code, ev.value), screen_w, screen_h, &mut out);
        }
        for ev in out.drain(..) {
            host::input_inject(&to_host(&ev));
        }
    }
}

pub fn main() {
    let (w, h) = host::screen_info();
    if w == 0 || h == 0 {
        eprintln!("makepad-wm: the machine has no screen");
        return;
    }
    let gpu = host::wm_gpu_available();
    println!("makepad-wm: up on a {w}x{h} screen, composing on the {}", if gpu { "GPU" } else { "CPU" });
    let pump = std::thread::Builder::new().name("makepad-wm-input".to_string()).spawn(move || input_pump(w, h));

    let mut comp = Compositor::new(w, h);
    comp.set_return_os(ReturnOs::from_code(host::return_os()));
    // The answer of a restart asked for, until it comes (it does only when it failed).
    let mut switching: Option<Arc<AtomicI32>> = None;
    // One buffer for every window's pixels, reused: it only grows to the largest surface.
    let mut scratch: Vec<u32> = Vec::new();
    let mut out: Vec<Dispatch> = Vec::with_capacity(16);
    let mut ids = [0u32; MAX_SURFACES];
    let mut gone = [0u32; MAX_SURFACES];
    let mut title = [0u8; TITLE_CAP];
    let mut last_seq = 0u32;
    let mut presented_cursor = (-1, -1);
    // The GPU path's buffers, reused: the scene, its chrome, the scene as the image takes it.
    let mut ops: Vec<WmGpuOp> = Vec::with_capacity(if gpu { WM_GPU_MAX_OPS } else { 0 });
    let mut chrome: Vec<u32> = Vec::new();
    let mut host_ops: Vec<host::surface::WmGpuOp> = Vec::with_capacity(if gpu { WM_GPU_MAX_OPS } else { 0 });
    let mut no_title = [0u8; 0];
    let mut gpu_refusals = 0u64;
    while !host::should_stop() {
        last_seq = host::wait_work(last_seq, 100);
        if host::should_stop() {
            break;
        }

        // Input first: a click decides the focus the keys after it go to.
        while let Some(ev) = host::pop_global_input() {
            let local_ev = from_host(&ev);
            match local_ev.kind {
                WM_EV_TEXT_UTF8
                | WM_EV_IME_PREEDIT
                | WM_EV_IME_COMMIT
                | WM_EV_IME_CANCEL
                | WM_EV_CLIPBOARD_READY => {
                    if let Some(focus) = comp.text_focus() {
                        out.push((focus, local_ev));
                    }
                }
                _ => comp.handle_input(local_ev, &mut out),
            }
        }

        // A confirmed "Switch OS": the image restarts the machine on a thread of this domain.
        if let Some(os) = comp.take_switch_os_request() {
            println!("[makepad-wm] Switch OS: restarting into {}", os.label());
            let answer = Arc::new(AtomicI32::new(SWITCH_PENDING));
            let reply = Arc::clone(&answer);
            let spawned = std::thread::Builder::new()
                .name("makepad-wm-switch-os".to_string())
                .spawn(move || reply.store(host::switch_os(), Ordering::Release));
            match spawned {
                Ok(_) => switching = Some(answer),
                Err(e) => {
                    eprintln!("makepad-wm: no thread for the restart: {e}");
                    comp.switch_os_failed(-11);
                }
            }
        }
        if let Some(rc) = switching.as_ref().map(|a| a.load(Ordering::Acquire)).filter(|&rc| rc != SWITCH_PENDING) {
            switching = None;
            eprintln!("makepad-wm: the restart into another OS returned {rc}: still running");
            comp.switch_os_failed(rc);
        }

        // The surfaces as they are now.
        let n = host::list_surfaces(&mut ids).min(MAX_SURFACES);
        let mut n_gone = 0;
        for win in comp.windows() {
            if !ids[..n].contains(&win.surface_id) && n_gone < MAX_SURFACES {
                gone[n_gone] = win.surface_id;
                n_gone += 1;
            }
        }
        for &id in &gone[..n_gone] {
            comp.remove_window(id, &mut out);
            println!("[makepad-wm] window {id} closed, {} left", comp.windows().len());
        }
        for &id in &ids[..n] {
            let Some((desc, len)) = host::read_surface_meta(id, &mut title) else { continue };
            let name = std::str::from_utf8(&title[..len]).unwrap_or("?");
            if comp.window(id).is_none() {
                comp.add_window(id, name, &mut out);
                println!("[makepad-wm] window {id} '{name}' opened, {} in all", comp.windows().len());
            } else {
                comp.set_title(id, name);
            }
            comp.note_generation(id, desc.generation);
        }

        for (id, ev) in out.drain(..) {
            host::dispatch_event(id, &to_host(&ev));
        }

        let cursor = comp.cursor();
        if gpu {
            if cursor != presented_cursor {
                // Where the cursor goes is redrawn on the screen (the frame has no cursor).
                comp.add_damage(cursor_rect(cursor.0, cursor.1));
            }
            let scene = comp.build_gpu_scene(&mut ops, &mut chrome, &mut |id| host::read_surface_meta(id, &mut no_title).map(|(d, _)| (d.width, d.height)));
            if let Some(desc) = scene {
                host_ops.clear();
                for op in &ops {
                    host_ops.push(gpu_op_to_host(op));
                }
                let r = host::wm_gpu_present_scene(&frame_desc_to_host(&desc), &host_ops, &chrome);
                if r == 0 {
                    presented_cursor = cursor;
                    continue;
                }
                gpu_refusals += 1;
                if gpu_refusals == 1 {
                    eprintln!("makepad-wm: the GPU scene was refused ({r}): this frame is composed on the CPU");
                }
                // The CPU draws the whole screen this once: its frame was not kept up meanwhile.
                comp.add_damage(comp.screen());
            } else if !comp.damage().is_empty() {
                // No scene for damage that is there (more operations than the image takes): the
                // CPU draws the whole screen, which it has not kept up while the GPU composed.
                comp.add_damage(comp.screen());
            }
        }
        let drawn = comp.compose(&mut |id, buf| host::read_surface_pixels(id, buf).map(|d| (d.width, d.height)), &mut scratch);
        if drawn.is_some() || cursor != presented_cursor {
            let dirty = drawn.unwrap_or_default();
            host::present_frame(&comp.frame, w, h, rect_to_host(dirty), cursor.0 as u16, cursor.1 as u16, cursor_shape::ARROW, true);
            presented_cursor = cursor;
        }
    }
    if let Ok(pump) = pump {
        let _ = pump.join();
    }
}
