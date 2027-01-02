use {
    crate::{
        area::Area,
        cx::Cx,
        cx_api::CxOsApi,
        draw_pass::{CxDrawPassParent, DrawPassId, TimeFpsClock, TimeFpsFrames},
        event::{
            DrawEvent, Event, KeyFocusEvent, NextFrameEvent, TextClipboardEvent,
            TimerEvent, TriggerEvent,
        },
        makepad_live_id::{id, LiveId},
        makepad_math::Vec2Index,
        makepad_network::NetworkResponse,
    },
    makepad_studio_protocol::{
        hub_protocol::FrameCodec, AppToStudio, EventSample, RunViewFrameData, RunViewFrameRequest,
        RunViewKeyFocusRect, ScreenshotResponse, StudioToApp,
    },
    std::cell::Cell,
    std::collections::HashMap,
    std::rc::Rc,
};

struct EventDispatchGuard {
    active: Rc<Cell<bool>>,
    event_depth: Option<Rc<Cell<u32>>>,
}

impl Drop for EventDispatchGuard {
    fn drop(&mut self) {
        self.active.set(false);
        if let Some(depth) = &self.event_depth {
            depth.set(depth.get().saturating_sub(1));
        }
    }
}

/// File sinks for in-app frame captures (`Cx::capture_next_frame_to_file`).
/// A static mutex rather than Cx state because the metal completion handler
/// that produces the PNG runs off the main thread.
static SCREENSHOT_FILE_SINKS: std::sync::OnceLock<
    std::sync::Mutex<HashMap<u64, std::path::PathBuf>>,
> = std::sync::OnceLock::new();
static SCREENSHOT_FILE_NEXT_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1 << 63);

fn screenshot_file_sinks() -> &'static std::sync::Mutex<HashMap<u64, std::path::PathBuf>> {
    SCREENSHOT_FILE_SINKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Memory sinks for in-app frame captures (`Cx::capture_next_frame`), static for the same reason
/// as the file sinks: the PNG is made off the main thread. A request cancelled after its frame was
/// drained keeps its entry, so the delivery still finds it (and drops the bytes) instead of
/// taking it for a studio request.
static SCREENSHOT_MEMORY_SINKS: std::sync::OnceLock<
    std::sync::Mutex<HashMap<u64, crate::screen_capture::FrameCapture>>,
> = std::sync::OnceLock::new();

fn screenshot_memory_sinks() -> &'static std::sync::Mutex<HashMap<u64, crate::screen_capture::FrameCapture>> {
    SCREENSHOT_MEMORY_SINKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Half the time between presents, so a `time_fps` frame takes the present nearest its due, or 0
/// when there are no presents to go by and it waits for the moment it's due.
fn time_fps_tolerance(frame_interval: f64) -> f64 {
    if frame_interval > 0.0 && frame_interval.is_finite() {
        frame_interval * 0.5
    } else {
        0.0
    }
}

impl Cx {
    #[allow(dead_code)]
    pub(crate) fn repaint_windows(&mut self) {
        for draw_pass_id in self.passes.id_iter() {
            match self.passes[draw_pass_id].parent {
                CxDrawPassParent::Window(_) if self.passes[draw_pass_id].main_draw_list_id.is_some() => {
                    self.passes[draw_pass_id].paint_dirty = true;
                }
                _ => (),
            }
        }
    }

    #[allow(unused)]
    pub(crate) fn any_passes_dirty(&self) -> bool {
        // windows drawn only for a remote headset's frames keep their recordings dirty without
        // asking for a frame: their own next cause paints them
        let held = self.xr_offscreen() && !self.window_redrawn && self.screenshot_requests.is_empty() && self.run_view_frame_requests.is_empty();
        for draw_pass_id in self.passes.id_iter() {
            let pass = &self.passes[draw_pass_id];
            if !pass.paint_dirty { continue; }
            let window = self.pass_root_window(draw_pass_id);
            if window.is_some_and(|window| {
                self.windows[window].paint_paused && !self.windows[window].paint_once
            }) {
                continue;
            }
            if !(held && !pass.repaint_requested && window.is_some()) {
                return true;
            }
        }
        false
    }

    /// When the soonest `time_fps` frame is due, in the clock the backend gives
    /// `compute_pass_repaint_order`, for a loop that paints as soon as it wakes.
    pub(crate) fn time_repaint_at(&self) -> Option<f64> {
        self.time_fps_clock.next_due.filter(|at| at.is_finite())
    }

    /// When a loop that paints on display ticks should ask for the tick the next `time_fps` frame lands on.
    /// That's the tick before the one nearest its due, on the grid `interval` apart through `last_tick`.
    #[cfg(any(target_arch = "wasm32", target_os = "android"))]
    pub(crate) fn time_repaint_tick_wake(&self, last_tick: f64, interval: f64) -> Option<f64> {
        let due = self.time_repaint_at()?;
        if !(interval > 0.0 && interval.is_finite()) {
            return Some(due);
        }
        let ticks = ((due - time_fps_tolerance(interval) - last_tick) / interval).ceil().max(1.0);
        Some(last_tick + (ticks - 1.0) * interval)
    }

    /// When a loop that waits for its backend to start a frame should ask for the next `time_fps` frame: the
    /// first moment it may paint, which puts it on the present nearest its due.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn time_repaint_request_at(&self, frame_interval: f64) -> Option<f64> {
        self.time_repaint_at().map(|due| due - time_fps_tolerance(frame_interval))
    }

    /// The window a pass ultimately presents into (through any chain of
    /// offscreen parents); None for Xr/parentless passes.
    ///
    /// Shared by the per-window paced backends — the macOS display link and the
    /// Windows DXGI frame-latency beat — to decide which passes belong to the
    /// window whose flip is currently being serviced.
    #[allow(dead_code)]
    pub(crate) fn pass_root_window(&self, pass_id: DrawPassId) -> Option<crate::window::WindowId> {
        self.get_pass_window_id(pass_id)
    }

    /// Whether this pass's `repaint_next` (a shader read `draw_pass.time`, or
    /// a draw call had to be skipped) may re-dirty it.
    ///
    /// It used to re-dirty EVERY pass with a main draw list — including
    /// passes their owner did not begin again on the latest redraw, which
    /// still hold a stale draw list, parent and target. Re-running one of
    /// those overwrites the fresh output of the pass that took its place:
    /// the VJ's warp-only beat re-ran the previous beat's whole tween chain
    /// and its stale warp stage (same depth, higher pool id) clobbered
    /// `warp_out` with the old t (audit hazard (a); 999/2000 beats in the
    /// timed alternation probe).
    ///
    /// "Begun on the latest redraw" is read off the draw lists: a pass's main
    /// draw list is rebuilt (`clear_draw_items(redraw_id)`) every time the
    /// pass is begun, so its `redraw_id` is the draw cycle that last began
    /// the pass. The reference is the pass's root window's own main list —
    /// not the global cycle — so a window that did not redraw this cycle
    /// keeps its time-animated child passes alive (multi-window), while a
    /// child left behind by a window that DID redraw is stale. Window passes
    /// are live while their window is open; parentless passes compare against the current cycle.
    /// Explicit `repaint_pass` users are untouched: this gates only the time
    /// repaint, and dirty propagation to parents is unchanged.
    fn pass_live_for_time_repaint(&self, pass_id: DrawPassId) -> bool {
        if self.pass_root_window(pass_id).is_some_and(|window| self.windows[window].paint_paused) {
            return false;
        }
        let pass = &self.passes[pass_id];
        let Some(list_id) = pass.main_draw_list_id else {
            return false;
        };
        // A closed window can't paint, so its pass, or a child pass dirtying it, would stay dirty forever.
        if let CxDrawPassParent::Window(window_id) = pass.parent {
            return self.windows.is_valid(window_id) && self.windows[window_id].is_created;
        }
        let reference = match self.pass_root_window(pass_id) {
            Some(window_id) if self.windows.is_valid(window_id) => {
                if !self.windows[window_id].is_created {
                    return false;
                }
                self.windows[window_id]
                    .main_pass_id
                    .and_then(|main_pass_id| self.passes[main_pass_id].main_draw_list_id)
                    .map(|main_list_id| self.draw_lists[main_list_id].redraw_id)
                    .unwrap_or(self.redraw_id)
            }
            _ => self.redraw_id,
        };
        self.draw_lists[list_id].redraw_id >= reference
    }

    /// `frame_time` is the flip, tick or moment this repaint is for, in the clock the backend runs `time_fps`
    /// frames on, and `frame_interval` the display's refresh when the backend knows it, else 0.
    pub(crate) fn compute_pass_repaint_order(
        &mut self,
        passes_todo: &mut Vec<DrawPassId>,
        frame_time: f64,
        frame_interval: f64,
    ) {
        passes_todo.clear();

        // A pass whose last handle was dropped lets go of its attachments
        // and its place in the tree now, on every backend: its slot is only
        // reset when it is reused, and until then it kept its colour and
        // depth textures (full-frame targets) alive.
        for draw_pass_id in self.passes.id_iter() {
            if self.passes.0.is_free(draw_pass_id.0) {
                let pass = &mut self.passes[draw_pass_id];
                if !pass.color_textures.is_empty()
                    || pass.depth_texture.is_some()
                    || !pass.readers.is_empty()
                {
                    pass.color_textures.clear();
                    pass.depth_texture = None;
                    pass.main_draw_list_id = None;
                    pass.parent = crate::draw_pass::CxDrawPassParent::None;
                    pass.attached_by = None;
                    pass.readers.clear();
                    pass.paint_dirty = false;
                    pass.incomplete = false;
                    pass.left_out = false;
                    pass.kept_recording = false;
                }
            } else if !self.passes[draw_pass_id].readers.is_empty() {
                let mut readers = std::mem::take(&mut self.passes[draw_pass_id].readers);
                readers.retain(|reader| !self.pass_reader_is_stale(reader));
                self.passes[draw_pass_id].readers = readers;
            }
        }

        // Resolve attachment liveness through the whole consumer chain before
        // propagating dirtiness. A descendant's own attachment can still be
        // current inside an orphaned capture; it must not revive that capture.
        // Mark a walk inactive while visiting it so recycled parent cycles
        // cannot keep obsolete passes alive. Each slot is visited once.
        let slot_cap = self.passes.id_iter().count();
        let mut live = vec![None; slot_cap];
        let mut path = Vec::new();
        for draw_pass_id in self.passes.id_iter() {
            let mut walk = draw_pass_id;
            let active = loop {
                if let Some(active) = live[walk.0] {
                    break active;
                }
                live[walk.0] = Some(false);
                path.push(walk);
                if self.pass_attachment_is_stale(walk) && !self.passes[walk].kept_recording {
                    break false;
                }
                match self.passes[walk].parent {
                    CxDrawPassParent::DrawPass(parent) => walk = parent,
                    _ => break true,
                }
            };
            for id in path.drain(..) {
                live[id.0] = Some(active);
            }
        }

        // An orphaned child pass — attached by a draw list that has since
        // been recorded without it (`Cx::pass_attachment_is_stale`) — is not
        // painted, is neither a source nor a sink of dirtiness below, and has
        // its flag cleared so an idle app does not keep requesting frames on
        // its behalf. The one exception is an explicit `repaint_pass`, which
        // paints it this once.
        let mut time_owed = false;
        // A `time_fps` pass holds the pass clock between its frames, and once a frame's due the pass
        // is just dirty, so a paint the backend skips keeps it dirty like any other.
        let tolerance = time_fps_tolerance(frame_interval);
        let mut time_held = false;
        let mut next_due: Option<f64> = None;
        for draw_pass_id in self.passes.id_iter() {
            let requested = self.passes[draw_pass_id].repaint_requested;
            if !requested && live[draw_pass_id.0] != Some(true) {
                self.passes[draw_pass_id].paint_dirty = false;
                // an orphan's picture is final as it stands: nothing it was drawing waits on it
                self.passes[draw_pass_id].incomplete = false;
                self.passes[draw_pass_id].left_out = false;
            }
            let repaint_next = std::mem::take(&mut self.passes[draw_pass_id].repaint_next);
            let pass = &self.passes[draw_pass_id];
            let (was_dirty, frames) = (pass.paint_dirty, pass.time_fps_frames);
            if !(repaint_next || pass.time_owed || frames.due.is_some()) {
                continue;
            }
            let live_for_time = live[draw_pass_id.0] == Some(true)
                && self.pass_live_for_time_repaint(draw_pass_id);
            // A pass that per-window pacing skipped is still dirty, so it keeps owing its frame,
            // but one that can't paint anymore (closed window, stale child) owes nothing.
            if !was_dirty || !live_for_time {
                self.passes[draw_pass_id].time_owed = false;
            }
            if repaint_next && live_for_time {
                self.passes[draw_pass_id].paint_dirty = true;
                self.passes[draw_pass_id].time_owed = true;
            }
            time_owed |= self.passes[draw_pass_id].time_owed;
            let Some(due) = frames.due else {
                continue;
            };
            // Queued and painted since its `time_fps` shaders last asked, so they're gone.
            let is_gone = !frames.asked && !was_dirty;
            if is_gone || !live_for_time || self.passes.0.is_free(draw_pass_id.0) {
                self.passes[draw_pass_id].time_fps_frames = TimeFpsFrames::default();
                continue;
            }
            time_held = true;
            if frame_time >= due - tolerance {
                self.passes[draw_pass_id].paint_dirty = true;
            } else {
                next_due = Some(next_due.map_or(due, |next_due| next_due.min(due)));
            }
        }

        // we need this because we don't mark the entire deptree of passes dirty every small paint
        loop {
            // loop untill we don't propagate anymore
            let mut altered = false;
            for draw_pass_id in self.passes.id_iter() {
                if live[draw_pass_id.0] != Some(true) {
                    continue;
                }
                if self.passes[draw_pass_id].paint_dirty {
                    let other = match self.passes[draw_pass_id].parent {
                        CxDrawPassParent::DrawPass(parent_pass_id) => Some(parent_pass_id),
                        _ => None,
                    };
                    if let Some(other) = other {
                        if !self.passes[other].paint_dirty {
                            self.passes[other].paint_dirty = true;
                            altered = true;
                        }
                    }
                    // A dirty producer dirties its live readers, as it dirties its parent.
                    for i in 0..self.passes[draw_pass_id].readers.len() {
                        let reader = self.passes[draw_pass_id].readers[i].pass;
                        if live[reader.0] == Some(true) && !self.passes[reader].paint_dirty {
                            self.passes[reader].paint_dirty = true;
                            altered = true;
                        }
                    }
                }
            }
            // Liveness runs the OTHER way: a pass that declared itself
            // live-with-parent re-encodes whenever its consumer repaints.
            // The gauss chain rides this — realtime glass — while texture
            // caches, which exist to NOT re-render, never opt in.
            for draw_pass_id in self.passes.id_iter() {
                if self.passes[draw_pass_id].live_with_parent
                    && !self.passes[draw_pass_id].paint_dirty
                    && live[draw_pass_id.0] == Some(true)
                {
                    if let CxDrawPassParent::DrawPass(parent_pass_id) = self.passes[draw_pass_id].parent {
                        if self.passes[parent_pass_id].paint_dirty {
                            self.passes[draw_pass_id].paint_dirty = true;
                            altered = true;
                        }
                    }
                }
            }
            if !altered {
                break;
            }
        }

        // a window pass asked to paint explicitly (a remote grab, `repaint_pass`)
        let mut window_requested = false;
        for draw_pass_id in self.passes.id_iter() {
            let requested = std::mem::take(&mut self.passes[draw_pass_id].repaint_requested);
            if self.passes[draw_pass_id].paint_dirty
                && (live[draw_pass_id.0] == Some(true) || requested)
            {
                self.passes[draw_pass_id].time_fps_frames.asked = false;
                self.passes[draw_pass_id].reads_time = false;
                passes_todo.push(draw_pass_id);
                window_requested |= requested && self.pass_root_window(draw_pass_id).is_some();
            }
        }
        // an offscreen XR display (a remote headset): what is drawn for its frames alone paints no
        // window; the windows paint for everything else of theirs (input, data, animations), at once
        if self.xr_offscreen() {
            // a screenshot or a studio/inspect frame grab waits for a painted window: it paints
            let grab = window_requested || !self.screenshot_requests.is_empty() || !self.run_view_frame_requests.is_empty();
            if !std::mem::take(&mut self.window_redrawn) && !grab {
                let passes = &*self;
                passes_todo.retain(|id| passes.pass_root_window(*id).is_none());
            }
        } else {
            self.window_redrawn = false;
        }
        // A paused window keeps its drawable and all of its producers. Offscreen work is
        // independent. Keep dirty bits so resuming cannot lose updates made while paused.
        passes_todo.retain(|id| self.pass_root_window(*id).is_none_or(|window| {
            self.windows.is_valid(window)
                && (!self.windows[window].paint_paused || self.windows[window].paint_once)
        }));
        for id in passes_todo.iter() {
            if let CxDrawPassParent::Window(window) = self.passes[*id].parent {
                self.windows[window].paint_once = false;
            }
        }
        if passes_todo.iter().any(|id| self.pass_root_window(*id).is_some()) {
            self.window_paints += 1;
        }
        // EXECUTION ORDER IS THE DEPENDENCY TREE, deepest first. A pass's
        // parent is its CONSUMER — the pass that samples the texture it
        // renders — so every dirty pass must execute before its parent.
        // Distance-to-root gives exactly that: sort deepest first; the
        // stable sort keeps pool-id order between passes at equal depth
        // (siblings), which is the order this function always produced for
        // them. The old scan inserted a child directly before its parent
        // only when the parent was ALREADY in the list, so with three or
        // more levels of texture passes and adverse (recycled) pool ids a
        // grandchild could land AFTER the pass that consumes its output,
        // which then read a stale texture (the VJ's post/sim pass chains
        // hit exactly this). A pass's other consumers (`Cx::add_pass_reader`)
        // count like its parent: it goes deeper than every live reader, so a
        // producer two sibling passes sample paints before both, whatever
        // their pool ids. Parentless passes keep their old "run first"
        // contract via the depth bias. Background passes (`DrawPass::set_background`) go
        // after all others, in the same order among themselves: no window frame waits for them.
        const ROOT_NONE_BIAS: u64 = 1 << 32;
        fn depth_of(
            cx: &Cx,
            id: DrawPassId,
            live: &[Option<bool>],
            xr_offscreen: bool,
            memo: &mut [Option<Option<u64>>],
        ) -> Option<u64> {
            if let Some(depth) = memo[id.0] {
                return depth;
            }
            // The outer option marks a visited slot. The inner depth exists
            // only for a path to a root. A visit in progress contributes none.
            memo[id.0] = Some(None);
            let pass = &cx.passes[id];
            let mut depth = match pass.parent {
                CxDrawPassParent::DrawPass(parent) => {
                    depth_of(cx, parent, live, xr_offscreen, memo).map(|d| d + 1)
                }
                CxDrawPassParent::None => Some(ROOT_NONE_BIAS),
                CxDrawPassParent::Xr if xr_offscreen => Some(2 * ROOT_NONE_BIAS),
                _ => Some(0),
            };
            for reader in &pass.readers {
                if live[reader.pass.0] == Some(true) {
                    if let Some(d) = depth_of(cx, reader.pass, live, xr_offscreen, memo) {
                        depth = depth.max(Some(d + 1));
                    }
                }
            }
            memo[id.0] = Some(depth);
            depth
        }
        if passes_todo.len() > 1 {
            let mut depths = vec![None; slot_cap];
            // An offscreen XR pass (`info_flags::XR_OFFSCREEN`) produces textures the app hands on
            // (packs, mirrors them): it runs before everything else, its own producers before it.
            let xr_offscreen = self.xr_offscreen();
            passes_todo.sort_by_cached_key(|id| {
                // An explicitly requested pass in a parent cycle has no root. The
                // old parent walk stopped at slot_cap + 1 for every such pass.
                let depth = depth_of(self, *id, &live, xr_offscreen, &mut depths)
                    .unwrap_or(slot_cap as u64 + 1);
                (self.passes[*id].background, std::cmp::Reverse(depth))
            });
        }
        self.pass_time_rebase = !(time_owed || time_held);
        self.demo_time_repaint = false;
        self.time_fps_clock = TimeFpsClock { frame_time, tolerance, next_due };
    }

    /// Whether a pass's own list was recorded by the current drawing (any of
    /// its draw contexts).
    fn recorded_by_this_drawing(&self, id: DrawPassId) -> bool {
        self.passes[id].main_draw_list_id.is_some_and(|l| !self.draw_lists.is_id_freed(l) && self.draw_lists[l].redraw_id > self.drawing_start)
    }

    /// The frame is drawn again before it painted (the glyph wait, a first
    /// frame waiting for its pipelines): what the last draw event recorded
    /// and attached and has not painted is taken, each pass with the redraw
    /// its list was recorded in, for the next drawing to keep what it does not
    /// record again ([`Cx::keep_unrepeated_recordings`]). The draw event's own
    /// redraws are used, not the current drawing's: a draw context made
    /// outside a draw event since (while the wait pumps events) is a drawing
    /// of its own and would hide them.
    #[allow(dead_code)]
    pub(crate) fn frame_drawn_again(&mut self) {
        let (start, end) = self.redraw_keep.drawn;
        let drawn = |cx: &Self, id: DrawPassId| {
            cx.passes[id].main_draw_list_id.is_some_and(|l| !cx.draw_lists.is_id_freed(l) && cx.draw_lists[l].redraw_id > start && cx.draw_lists[l].redraw_id <= end)
        };
        let taken: Vec<(DrawPassId, u64)> = self
            .passes
            .id_iter()
            .filter(|id| !self.passes.0.is_free(id.0) && drawn(self, *id))
            .filter_map(|id| {
                let pass = &self.passes[id];
                let attached = pass.attached_by.is_some() && !self.pass_attachment_is_stale(id);
                (pass.paint_dirty && attached).then(|| (id, self.draw_lists[pass.main_draw_list_id.unwrap()].redraw_id))
            })
            .collect();
        self.redraw_keep.taken = taken;
    }

    /// After a drawing (`call_draw_event`): a pass an earlier drawing of this
    /// frame recorded and attached (taken by [`Cx::frame_drawn_again`]), or
    /// one kept before and not yet painted whole, which this drawing neither
    /// recorded nor attached again, stays attached (`kept_recording`) and
    /// paints what was recorded. The native backends painted every drawing;
    /// a pass recorded only on some frames (a tile written into a ring when
    /// one is due, a cache drawn now and then) was dropped unpainted when the
    /// frame was drawn again, and what it wrote never came. Not kept: a pass
    /// this drawing recorded again (it is its own), and one whose colour
    /// target a pass this drawing recorded writes (the newer recording owns
    /// that picture). A depth target does not count: it is the drawing's
    /// scratch, often one buffer shared by passes that do not share a picture.
    pub(crate) fn keep_unrepeated_recordings(&mut self) {
        self.redraw_keep.drawn = (self.drawing_start, self.redraw_id);
        let taken = std::mem::take(&mut self.redraw_keep.taken);
        let carried = std::mem::take(&mut self.redraw_keep.kept);
        let targets_of = |pass: &crate::draw_pass::CxDrawPass| -> Vec<crate::texture::TextureId> {
            pass.color_textures.iter().map(|a| a.texture.texture_id()).collect()
        };
        for kept in &carried {
            if !self.passes.0.is_free(kept.pass.0) {
                self.passes[kept.pass].kept_recording = false;
            }
        }
        let fresh: Vec<KeptRecording> = taken.into_iter().filter(|(pass, _)| !self.passes.0.is_free(pass.0)).map(|(pass, redraw)| KeptRecording { pass, redraw, painted: self.passes[pass].painted_serial }).collect();
        let candidates: Vec<KeptRecording> = carried.into_iter().chain(fresh).collect();
        let mut kept: Vec<KeptRecording> = Vec::new();
        for candidate in candidates {
            let id = candidate.pass;
            if self.passes.0.is_free(id.0) || kept.iter().any(|k| k.pass == id) {
                continue;
            }
            let Some(list) = self.passes[id].main_draw_list_id else { continue };
            if self.draw_lists.is_id_freed(list) || self.draw_lists[list].redraw_id != candidate.redraw || !self.pass_attachment_is_stale(id) {
                continue;
            }
            let targets = targets_of(&self.passes[id]);
            let newer = self.passes.id_iter().any(|other| {
                other != id && !self.passes.0.is_free(other.0) && self.recorded_by_this_drawing(other) && targets_of(&self.passes[other]).iter().any(|t| targets.contains(t))
            });
            if !newer {
                self.passes[id].kept_recording = true;
                kept.push(candidate);
            }
        }
        self.redraw_keep.kept = kept;
    }

    /// After a build: a kept pass that has painted whole since it was kept
    /// is an orphan again; one that has not (a window that could not take a
    /// frame, a pipeline still compiling) stays kept.
    #[allow(dead_code)]
    pub(crate) fn release_painted_recordings(&mut self) {
        let kept = std::mem::take(&mut self.redraw_keep.kept);
        for k in kept {
            if self.passes.0.is_free(k.pass.0) {
                continue;
            }
            if self.passes[k.pass].painted_serial > k.painted {
                self.passes[k.pass].kept_recording = false;
            } else {
                self.redraw_keep.kept.push(k);
            }
        }
    }

    /// The passes other than `consumer` that render into `texture` and can
    /// paint: they have a draw list (a withdrawn or frozen one has none) and
    /// are still attached (an orphan, its attaching list recorded again
    /// without it, does not paint unless it is kept).
    #[allow(dead_code)]
    pub(crate) fn producers_that_paint(&self, texture: crate::texture::TextureId, consumer: DrawPassId) -> Vec<DrawPassId> {
        self.passes
            .id_iter()
            .filter(|p| {
                let pass = &self.passes[*p];
                *p != consumer
                    && pass.main_draw_list_id.is_some()
                    && (!self.pass_attachment_is_stale(*p) || pass.kept_recording)
                    && pass.color_textures.iter().any(|a| a.texture.texture_id() == texture)
            })
            .collect()
    }

    /// The `draw_pass.time` for a repaint stamped `now`. Its origin only moves while
    /// nothing time-driven is on screen, so the f32 stays precise however long the app runs.
    pub(crate) fn pass_time(&mut self, now: f64) -> f32 {
        if std::mem::take(&mut self.pass_time_rebase) {
            self.pass_time_origin = now;
        }
        (now - self.pass_time_origin).max(0.0) as f32
    }

    /// Where popups draw as overlays on their parent's surface (Android, iOS), a dirty
    /// popup has to repaint its parent window too. Window passes sort last, so we append.
    #[allow(dead_code)]
    pub(crate) fn queue_popup_parents(&self, passes_todo: &mut Vec<DrawPassId>) {
        for i in 0..passes_todo.len() {
            let CxDrawPassParent::Window(window_id) = self.passes[passes_todo[i]].parent else {
                continue;
            };
            if !self.windows.is_valid(window_id) {
                continue;
            }
            let window = &self.windows[window_id];
            if !window.is_created || !window.is_popup {
                continue;
            }
            let Some(parent_pass_id) = window
                .popup_parent
                .filter(|parent_id| {
                    self.windows.is_valid(*parent_id)
                        && self.windows[*parent_id].is_created
                        && !self.windows[*parent_id].is_popup
                        && !self.windows[*parent_id].paint_paused
                })
                .and_then(|parent_id| self.windows[parent_id].main_pass_id)
            else {
                continue;
            };
            if self.passes[parent_pass_id].main_draw_list_id.is_some()
                && !passes_todo.contains(&parent_pass_id)
            {
                passes_todo.push(parent_pass_id);
            }
        }
    }

    pub(crate) fn need_redrawing(&self) -> bool {
        self.new_draw_event.will_redraw()
    }

    pub(crate) fn dispatch_network_runtime_events(&mut self) {
        self.dispatch_storage_responses();
        use crate::makepad_math::dvec2;
        use crate::window::CxWindowPool;

        let mut responses = Vec::new();
        while let Some(response) = self.net.try_recv() {
            if let Some(backlog) = self.studio_backlog.as_mut() {
                if crate::web_socket::is_studio_socket_response(&response) {
                    backlog.push_back(response);
                    continue;
                }
            }
            if let Some(msgs) = crate::web_socket::consume_studio_socket_response(&response) {
                let window_id = CxWindowPool::id_zero();
                let pos = dvec2(0.0, 0.0);
                for msg in msgs {
                    let _ = self.dispatch_studio_msg(msg, window_id, pos);
                }
                continue;
            }
            match &response {
                NetworkResponse::WsOpened { .. }
                | NetworkResponse::WsMessage { .. }
                | NetworkResponse::WsClosed { .. }
                | NetworkResponse::WsError { .. } => self.handle_script_web_socket_event(&response),
                NetworkResponse::HttpResponse { .. }
                | NetworkResponse::HttpStreamChunk { .. }
                | NetworkResponse::HttpStreamComplete { .. }
                | NetworkResponse::HttpError { .. }
                | NetworkResponse::HttpProgress { .. } => {}
            }
            responses.push(response);
        }
        if !responses.is_empty() {
            self.handle_script_network_events(&responses);
            self.call_event_handler(&Event::NetworkResponses(responses));
        }
    }

    /// Capture the next presented frame of the main window to a PNG file.
    /// The readback + write happen on the GPU completion thread after the next
    /// repaint, so the caller should poll for the file to appear. Piggybacks on
    /// the studio screenshot pipeline: ids above `SCREENSHOT_FILE_ID_BASE` are
    /// routed to `SCREENSHOT_FILE_SINKS` instead of the studio connection.
    /// Returns the capture's request id, so the caller can later
    /// [`cancel_frame_capture`](Self::cancel_frame_capture) it.
    pub fn capture_next_frame_to_file(&mut self, path: std::path::PathBuf) -> u64 {
        let request_id = SCREENSHOT_FILE_NEXT_ID
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        screenshot_file_sinks().lock().unwrap().insert(request_id, path);
        self.screenshot_requests
            .push(makepad_studio_protocol::ScreenshotRequest {
                request_id,
                kind_id: 0,
            });
        self.redraw_all();
        request_id
    }

    /// Capture the next presented frame of the main window as PNG bytes in memory: the same
    /// request as [`capture_next_frame_to_file`](Self::capture_next_frame_to_file), delivered to
    /// the returned [`FrameCapture`](crate::screen_capture::FrameCapture) instead of a file, so
    /// its caller polls it with no file system access. Cancel it with
    /// [`cancel_frame_capture`](Self::cancel_frame_capture) and its `request_id`.
    pub fn capture_next_frame(&mut self) -> crate::screen_capture::FrameCapture {
        let request_id = SCREENSHOT_FILE_NEXT_ID
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let capture = crate::screen_capture::FrameCapture {
            request_id,
            result: Default::default(),
        };
        screenshot_memory_sinks().lock().unwrap_or_else(|e| e.into_inner()).insert(request_id, capture.clone());
        self.screenshot_requests
            .push(makepad_studio_protocol::ScreenshotRequest {
                request_id,
                kind_id: 0,
            });
        self.redraw_all();
        capture
    }

    /// Forget a pending [`capture_next_frame_to_file`] or [`capture_next_frame`]. The GPU readback
    /// cannot be recalled once its frame presents, so a request that has
    /// already been drained keeps its sink entry but with an EMPTY path —
    /// the writer discards those bytes instead of writing a file the
    /// caller has stopped watching (and never mistakes them for a studio
    /// response). A request whose frame has not presented yet is dropped
    /// outright.
    pub fn cancel_frame_capture(&mut self, request_id: u64) {
        let queued = self
            .screenshot_requests
            .iter()
            .any(|request| request.request_id == request_id);
        if queued {
            self.screenshot_requests.retain(|request| request.request_id != request_id);
            screenshot_memory_sinks().lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
        } else if let Some(capture) = screenshot_memory_sinks().lock().unwrap_or_else(|e| e.into_inner()).get_mut(&request_id) {
            // Drained: the delivery still comes, into a slot nobody holds any more.
            capture.result = Default::default();
        }
        let mut sinks = screenshot_file_sinks().lock().unwrap();
        if queued {
            sinks.remove(&request_id);
        } else if sinks.contains_key(&request_id) {
            sinks.insert(request_id, std::path::PathBuf::new());
        }
    }

    /// Drain the pending screenshot requests this pass can answer.
    ///
    /// `window_id` is the window the presenting pass belongs to (None for
    /// offscreen/stdin passes). A `--remote` `/g?w=N` grab only matches its own
    /// window, so a multi-window app can be captured window by window instead of
    /// whichever pass happens to present first. Studio and file-sink requests
    /// are untargeted and match any pass, exactly as before.
    #[allow(dead_code)]
    pub(crate) fn take_studio_screenshot_request_ids_for_window(
        &mut self,
        kind_id: u32,
        window_id: Option<usize>,
    ) -> Vec<u64> {
        let mut request_ids = Vec::new();
        self.screenshot_requests.retain(|request| {
            if request.kind_id == kind_id
                && crate::remote::grab_targets_window(request.request_id, window_id)
            {
                request_ids.push(request.request_id);
                false
            } else {
                true
            }
        });
        request_ids
    }

    /// The frames of these screenshot requests could not be read back or encoded: an in-memory
    /// capture among them learns why (the others: `--remote` grabs are failed by the caller,
    /// file captures and studio requests get nothing, as before). Called by the HAL's readback,
    /// like the delivery below.
    #[allow(dead_code)]
    pub(crate) fn fail_frame_captures(request_ids: &[u64], why: &str) {
        let failed: Vec<_> = {
            let mut memory = screenshot_memory_sinks().lock().unwrap_or_else(|e| e.into_inner());
            request_ids.iter().filter_map(|id| memory.remove(id)).collect()
        };
        for capture in failed {
            capture.put(Err(why.to_string()));
        }
    }

    #[allow(dead_code)]
    pub(crate) fn send_studio_screenshot_response(
        request_ids: Vec<u64>,
        width: u32,
        height: u32,
        png: Vec<u8>,
    ) {
        if request_ids.is_empty() {
            return;
        }
        // `--remote` grabs are answered on the requesting HTTP thread.
        let request_ids = crate::remote::deliver_grabs(
            request_ids,
            width,
            height,
            &png,
        );
        if request_ids.is_empty() {
            return;
        }
        // Ids registered by capture_next_frame get the PNG in memory, those of
        // capture_next_frame_to_file get it written to disk; the rest (if any)
        // still go to studio. The sinks' locks are held only to take the entries:
        // the files are written after, so a UI thread that registers or cancels a
        // capture never waits on this thread's I/O.
        let mut studio_ids = Vec::new();
        let mut captures = Vec::new();
        let mut files = Vec::new();
        {
            let mut memory = screenshot_memory_sinks().lock().unwrap_or_else(|e| e.into_inner());
            let mut sinks = screenshot_file_sinks().lock().unwrap_or_else(|e| e.into_inner());
            for id in request_ids {
                if let Some(capture) = memory.remove(&id) {
                    captures.push(capture);
                } else if let Some(path) = sinks.remove(&id) {
                    // An empty path: cancelled after its frame was drained; discard.
                    if !path.as_os_str().is_empty() {
                        files.push(path);
                    }
                } else {
                    studio_ids.push(id);
                }
            }
        }
        for capture in captures {
            capture.put(Ok(png.clone()));
        }
        for path in files {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(err) = std::fs::write(&path, &png) {
                crate::error!(
                    "capture_next_frame_to_file: write {} failed: {}",
                    path.display(),
                    err
                );
            }
        }
        if studio_ids.is_empty() {
            return;
        }
        Cx::send_studio_message(AppToStudio::Screenshot(ScreenshotResponse {
            request_ids: studio_ids,
            png,
            width,
            height,
        }));
    }

    pub(crate) fn queue_studio_run_view_frame_request(&mut self, request: RunViewFrameRequest) {
        self.run_view_frame_requests
            .retain(|existing| existing.window_id != request.window_id);
        self.run_view_frame_requests.push(request);
        self.redraw_all();
    }

    #[allow(dead_code)]
    pub(crate) fn take_studio_run_view_frame_request(
        &mut self,
        window_id: usize,
    ) -> Option<RunViewFrameRequest> {
        if self.run_view_frame_encode_in_flight {
            return None;
        }
        let index = self
            .run_view_frame_requests
            .iter()
            .rposition(|request| request.window_id == window_id)?;
        Some(self.run_view_frame_requests.swap_remove(index))
    }

    #[allow(dead_code)]
    pub(crate) fn encode_studio_run_view_frame_async(
        &mut self,
        request: RunViewFrameRequest,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    ) {
        if self.run_view_frame_encode_in_flight {
            return;
        }
        self.run_view_frame_encode_in_flight = true;
        let sender = self.run_view_frame_results.sender();
        if let Ok(task) = self.task_pool().submit_internal(crate::thread::Class::Background, move || {
            let result = Cx::prepare_studio_run_view_rgba(&request, width, height, rgba).and_then(
                |(width, height, rgba)| {
                    Cx::encode_rgba_as_png(width, height, &rgba).map(|png| RunViewFrameData {
                        window_id: request.window_id,
                        frame_id: request.frame_id,
                        width,
                        height,
                        codec: Some(FrameCodec::Png),
                        data: png,
                    })
                },
            );
            let _ = sender.send(result);
        }) {
            task.detach();
        }
    }

    fn prepare_studio_run_view_rgba(
        request: &RunViewFrameRequest,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    ) -> Result<(u32, u32, Vec<u8>), String> {
        let expected_len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        if rgba.len() != expected_len {
            return Err(format!(
                "runview frame rgba size mismatch: got {} bytes for {}x{}",
                rgba.len(),
                width,
                height
            ));
        }

        let target_width = request.width.max(1);
        let target_height = request.height.max(1);

        let out = if width == target_width && height == target_height {
            rgba
        } else {
            let mut resized = vec![
                0u8;
                (target_width as usize)
                    .saturating_mul(target_height as usize)
                    .saturating_mul(4)
            ];
            for y in 0..target_height as usize {
                let src_y = ((y as u64) * (height as u64) / (target_height as u64)) as usize;
                for x in 0..target_width as usize {
                    let src_x = ((x as u64) * (width as u64) / (target_width as u64)) as usize;
                    let src = (src_y * width as usize + src_x) * 4;
                    let dst = (y * target_width as usize + x) * 4;
                    resized[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
                }
            }
            resized
        };

        Ok((target_width, target_height, out))
    }

    #[allow(dead_code)]
    pub(crate) fn flush_studio_run_view_frame_results(&mut self) {
        loop {
            let Ok(result) = self.run_view_frame_results.try_recv() else {
                break;
            };
            self.run_view_frame_encode_in_flight = false;
            match result {
                Ok(frame) => Cx::send_studio_message(AppToStudio::RunViewFrame(frame)),
                Err(err) => crate::error!("runview frame encode failed: {}", err),
            }
        }
    }

    fn studio_key_focus_rect_response(&self) -> RunViewKeyFocusRect {
        let area = self.key_focus();
        if !area.is_valid(self) {
            return RunViewKeyFocusRect::default();
        }
        let rect = area.rect(self);
        if rect.size.x <= 0.0 || rect.size.y <= 0.0 {
            return RunViewKeyFocusRect::default();
        }
        RunViewKeyFocusRect {
            x: Some(rect.pos.x),
            y: Some(rect.pos.y),
            width: Some(rect.size.x),
            height: Some(rect.size.y),
        }
    }

    fn send_studio_key_focus_rect_response(&self) {
        Cx::send_studio_message(AppToStudio::RunViewKeyFocusRect(
            self.studio_key_focus_rect_response(),
        ));
    }

    /// Hardware-faithful synthetic mouse move (remote `/m?hw=1`): the event
    /// takes the SAME pointer-lock/pin transform hardware takes
    /// (`locked_mouse_transform`), so a pinned scrub behaves identically
    /// under injection. The ordinary injection path bypasses
    /// send_mouse_move entirely — which is how every bridge verification
    /// of the pin lied about the physical mouse.
    pub fn dispatch_hw_mouse_move(
        &mut self,
        window_id: crate::window::WindowId,
        raw: crate::makepad_math::DVec2,
        delta: crate::makepad_math::DVec2,
        seed: crate::makepad_math::DVec2,
        modifiers: crate::event::KeyModifiers,
        time: f64,
    ) {
        // Remote coordinates already integrate the injected deltas. Pinned captures retain
        // that virtual position; the HAL applies the actual OS pointer lock separately.
        let _ = seed;
        let abs = raw;
        let lock_delta = if self.fingers.has_pinned_capture() { delta } else { crate::makepad_math::DVec2::default() };
        self.call_event_handler(&Event::MouseMove(crate::event::MouseMoveEvent {
            abs,
            lock_delta,
            window_id,
            modifiers,
            time,
            handled: Cell::new(Area::Empty),
        }));
        self.fingers.cycle_hover_area(id!(mouse).into());
        self.fingers.switch_captures();
    }

    /// Hardware-faithful synthetic mouse up, part 1: release an active
    /// scrub pin at the platform layer first — exactly what
    /// macos_window::send_mouse_up does for a physical up.
    pub fn dispatch_hw_pin_release(&mut self) {
        if self.fingers.has_pinned_capture() {
            self.push_unique_platform_op(crate::cx_api::CxOsOp::PinMousePointer(false));
        }
    }

    /// A remote touch at a layout point, delivered the way a touch screen's are.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn dispatch_remote_touch(
        &mut self,
        window_id: crate::window::WindowId,
        abs: crate::makepad_math::DVec2,
        uid: u64,
        state: crate::event::TouchState,
        modifiers: crate::event::KeyModifiers,
        time: f64,
    ) {
        let touches = vec![crate::event::TouchPoint {
            state,
            abs,
            time,
            uid,
            rotation_angle: 0.0,
            force: 0.0,
            radius: crate::makepad_math::dvec2(0.0, 0.0),
            handled: Cell::new(Area::Empty),
            sweep_lock: Cell::new(Area::Empty),
        }];
        let e = crate::event::TouchUpdateEvent {
            time,
            window_id,
            modifiers,
            touches,
        };
        if state == crate::event::TouchState::Cancel {
            self.dispatch_touch_cancel(e, false);
            return;
        }
        self.fingers.process_touch_update_start(time, &e.touches);
        let event = Event::TouchUpdate(e);
        self.call_event_handler(&event);
        if let Event::TouchUpdate(e) = event {
            self.end_touch_update(&e.touches);
        }
    }

    /// Dispatches `e` as is, then a `FingerCancel` for each of its `Cancel` touches to end the presses
    /// `e` didn't reach. Pass `ends_internal_drag` when the backend just dropped a live internal drag.
    pub(crate) fn dispatch_touch_cancel(&mut self, e: crate::event::TouchUpdateEvent, ends_internal_drag: bool) {
        let cancelled: Vec<_> = e.touches.iter()
            .filter(|t| t.state == crate::event::TouchState::Cancel)
            .map(|t| (t.uid, t.abs))
            .collect();
        for (uid, _) in &cancelled {
            self.fingers.take_away_digit(crate::makepad_live_id::live_id_num!(touch, *uid).into());
        }
        self.fingers.process_touch_update_start(e.time, &e.touches);
        let (window_id, time, modifiers) = (e.window_id, e.time, e.modifiers);
        let event = Event::TouchUpdate(e);
        self.call_event_handler(&event);
        for (uid, abs) in cancelled {
            let digit_id: crate::event::DigitId = crate::makepad_live_id::live_id_num!(touch, uid).into();
            self.fingers.cancel_digit(digit_id);
            self.call_event_handler(&Event::FingerCancel(crate::event::FingerCancelEvent {
                window_id,
                digit_id,
                device: crate::event::DigitDevice::Touch { uid },
                abs,
                time,
                modifiers,
            }));
        }
        if ends_internal_drag {
            self.call_event_handler(&Event::DragEnd);
            self.drag_drop.cycle_drag();
        }
        if let Event::TouchUpdate(e) = event {
            self.end_touch_update(&e.touches);
        }
    }

    /// Dispatch a StudioToApp message as an event. Handles input, clipboard,
    /// screenshot, widget dump, and kill. Returns true on Kill (caller should
    /// shut down). Callers handle stdin-specific variants (Swapchain,
    /// WindowGeomChange, Tick) before delegating here.
    /// A host-forwarded pointer position — host logical points, relative to
    /// the host's origin — as the app's layout sees it: relative to the
    /// window, then through the window's dpi override (a native window's
    /// events take the same remap in the platform callbacks).
    pub(crate) fn stdin_pointer_abs(
        &self,
        host: crate::makepad_math::DVec2,
        window_pos: crate::makepad_math::DVec2,
        window_id: crate::window::WindowId,
    ) -> crate::makepad_math::DVec2 {
        let mut abs = crate::makepad_math::dvec2(host.x - window_pos.x, host.y - window_pos.y);
        self.dpi_override_scale(&mut abs, window_id);
        abs
    }

    /// A host's `StudioToApp::MouseCancel`: a real cancellation, not a
    /// release. Every capture of the mouse is cancelled and hears
    /// `Event::FingerCancel` (which hidden widgets admit too); then the
    /// button is released without any MouseUp being dispatched.
    pub(crate) fn dispatch_hosted_mouse_cancel(
        &mut self,
        e: &makepad_studio_protocol::RemoteMouseUp,
        window_id: crate::window::WindowId,
        pos: crate::makepad_math::DVec2,
    ) {
        let digit_id = id!(mouse).into();
        let button = crate::event::MouseButton::from_bits_retain(e.button_raw_bits);
        self.fingers.cancel_digit(digit_id);
        self.call_event_handler(&Event::FingerCancel(crate::event::FingerCancelEvent {
            window_id,
            digit_id,
            device: crate::event::DigitDevice::Mouse { button },
            abs: self.stdin_pointer_abs(crate::makepad_math::dvec2(e.x, e.y), pos, window_id),
            time: e.time,
            modifiers: e.modifiers.into_key_modifiers(),
        }));
        self.fingers.mouse_up(button);
        self.fingers.cycle_hover_area(id!(mouse).into());
    }

    /// The copy or cut chord the host sends: the focused widget's answer goes to the host's
    /// clipboard. A copy or cut of nothing leaves that clipboard as it is.
    fn hosted_clipboard_chord(&mut self, copy: bool) {
        let e = TextClipboardEvent::default();
        self.call_event_handler(&if copy { Event::TextCopy(e.clone()) } else { Event::TextCut(e.clone()) });
        if let Some(write) = e.written() {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(sender) = self.injected_by() {
                *self.injected_clipboard(sender) = write;
                return;
            }
            Cx::send_hosted_clipboard(write);
        }
    }

    pub fn dispatch_studio_msg(
        &mut self,
        msg: StudioToApp,
        window_id: crate::window::WindowId,
        pos: crate::makepad_math::DVec2,
    ) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        let _origin = if msg.is_forwarded_input() { self.hosted_input_scope() } else { None };
        let lock_delta = match &msg {
            StudioToApp::MouseMoveRelative { dx, dy, .. } => crate::makepad_math::dvec2(*dx, *dy),
            _ => Default::default(),
        };
        match msg {
            StudioToApp::InputOrigin { by } => {
                #[cfg(not(target_arch = "wasm32"))]
                { self.remote_activity.hosted_input_by = by; }
                #[cfg(target_arch = "wasm32")]
                let _ = by;
            }
            StudioToApp::WindowFocus { window_id, focused } => {
                let window = self.windows.id_iter().find(|w| w.id() == window_id && self.windows[*w].is_created);
                if let Some(window) = window {
                    #[cfg(not(target_arch = "wasm32"))]
                    if focused {
                        self.hal.focused = Some(window);
                    } else {
                        self.hal_cancel_internal_drag();
                    }
                    self.call_event_handler(&if focused {
                        Event::WindowGotFocus(window)
                    } else {
                        Event::WindowLostFocus(window)
                    });
                    self.app_activity_focus(window, focused);
                }
            }
            StudioToApp::MouseDown(e) => {
                // Synthetic input must take the same activation path as a
                // native click. In particular, an unfocused macOS window
                // must become key before its drag starts.
                self.activate_window_on_pointer_down(window_id);
                let event = crate::event::MouseDownEvent {
                    abs: self.stdin_pointer_abs(crate::makepad_math::dvec2(e.x, e.y), pos, window_id),
                    button: crate::event::MouseButton::from_bits_retain(e.button_raw_bits),
                    window_id,
                    modifiers: e.modifiers.into_key_modifiers(),
                    time: e.time,
                    handled: Cell::new(Area::Empty),
                };
                self.fingers.process_tap_count(event.abs, event.time);
                self.fingers.mouse_down(event.button, window_id);
                self.call_event_handler(&Event::MouseDown(event));
                self.update_pointer_capture_pacing();
            }
            StudioToApp::MouseMove(e) | StudioToApp::MouseMoveRelative { motion: e, .. } => {
                self.call_event_handler(&Event::MouseMove(crate::event::MouseMoveEvent {
                    lock_delta,
                    abs: self.stdin_pointer_abs(crate::makepad_math::dvec2(e.x, e.y), pos, window_id),
                    window_id,
                    modifiers: e.modifiers.into_key_modifiers(),
                    time: e.time,
                    handled: Cell::new(Area::Empty),
                }));
                self.fingers.cycle_hover_area(id!(mouse).into());
                self.fingers.switch_captures();
            }
            StudioToApp::MouseCancel(e) => {
                #[cfg(not(target_arch = "wasm32"))]
                if crate::event::MouseButton::from_bits_retain(e.button_raw_bits).is_primary() {
                    self.hal_cancel_internal_drag();
                }
                self.dispatch_hosted_mouse_cancel(&e, window_id, pos);
                self.update_pointer_capture_pacing();
                self.send_studio_key_focus_rect_response();
            }
            StudioToApp::MouseUp(e) => {
                let event = crate::event::MouseUpEvent {
                    abs: self.stdin_pointer_abs(crate::makepad_math::dvec2(e.x, e.y), pos, window_id),
                    button: crate::event::MouseButton::from_bits_retain(e.button_raw_bits),
                    window_id,
                    modifiers: e.modifiers.into_key_modifiers(),
                    time: e.time,
                };
                let button = event.button;
                self.call_event_handler(&Event::MouseUp(event));
                self.fingers.mouse_up(button);
                self.fingers.cycle_hover_area(id!(mouse).into());
                self.update_pointer_capture_pacing();
                self.send_studio_key_focus_rect_response();
            }
            StudioToApp::Scroll(e) => {
                self.call_event_handler(&Event::Scroll(crate::event::ScrollEvent {
                    abs: self.stdin_pointer_abs(crate::makepad_math::dvec2(e.x, e.y), pos, window_id),
                    scroll: crate::makepad_math::dvec2(e.sx, e.sy),
                    window_id,
                    modifiers: e.modifiers.into_key_modifiers(),
                    handled_x: Cell::new(false),
                    handled_y: Cell::new(false),
                    is_mouse: e.is_mouse,
                    time: e.time,
                    phase: e.phase,
                }));
            }
            StudioToApp::Pinch(e) => {
                self.call_event_handler(&Event::Pinch(crate::event::PinchEvent {
                    abs: self.stdin_pointer_abs(crate::makepad_math::dvec2(e.x, e.y), pos, window_id),
                    window_id,
                    scale: e.scale,
                    phase: e.phase,
                    modifiers: e.modifiers.into_key_modifiers(),
                    time: e.time,
                }));
            }
            StudioToApp::GameInput(states) => {
                // Replace wholesale rather than merge: Studio sends the whole
                // set, so a pad that unplugs disappears by being absent.
                self.game_input_remote = states.into_iter().map(|s| s.into()).collect();
            }
            StudioToApp::KeyDown(e) => {
                self.keyboard.process_key_down(e.clone());
                self.call_event_handler(&Event::KeyDown(e));
            }
            StudioToApp::KeyUp(e) => {
                self.keyboard.process_key_up(e.clone());
                self.call_event_handler(&Event::KeyUp(e));
            }
            StudioToApp::TextInput(e) => {
                self.call_event_handler(&Event::TextInput(e));
            }
            StudioToApp::DropFiles(e) => {
                let abs = self.stdin_pointer_abs(crate::makepad_math::dvec2(e.x, e.y), pos, window_id);
                let modifiers = e.modifiers.into_key_modifiers();
                let items = std::sync::Arc::new(
                    e.paths
                        .into_iter()
                        .map(|path| crate::event::DragItem::FilePath { path, internal_id: None })
                        .collect::<Vec<_>>(),
                );
                self.call_event_handler(&Event::Drag(crate::event::DragEvent {
                    window_id,
                    modifiers,
                    handled: std::sync::Arc::new(std::sync::Mutex::new(false)),
                    abs,
                    items: items.clone(),
                    response: std::sync::Arc::new(std::sync::Mutex::new(crate::event::DragResponse::None)),
                }));
                self.call_event_handler(&Event::Drop(crate::event::DropEvent {
                    window_id,
                    modifiers,
                    handled: std::sync::Arc::new(std::sync::Mutex::new(false)),
                    abs,
                    items,
                }));
                self.call_event_handler(&Event::DragEnd);
            }
            StudioToApp::TextCopy => self.hosted_clipboard_chord(true),
            StudioToApp::TextCut => self.hosted_clipboard_chord(false),
            StudioToApp::Screenshot(request) => {
                self.screenshot_requests.push(request);
                self.redraw_all();
            }
            StudioToApp::RunViewFrameRequest(request) => {
                self.queue_studio_run_view_frame_request(request);
            }
            StudioToApp::A11yState { consumers } => {
                let first = self.a11y_host_consumers == 0 && consumers != 0;
                self.a11y_host_consumers = consumers;
                if self.a11y.set_consumers(consumers | self.a11y_native_consumers) || first {
                    self.a11y.request_full();
                    self.redraw_all();
                }
            }
            StudioToApp::A11yRead { req, window, present } => {
                #[cfg(not(target_arch = "wasm32"))]
                if present {
                    let target = self.windows.id_iter().find(|id| id.id() == window);
                    if let Some(id) = target {
                        let hal_id = crate::event::hal_intake::hal_window_id(id);
                        self.hal.a11y_host_waiters.push((req, hal_id, self.hal.frames.window_submission(hal_id)));
                        self.request_remote_window_present(id);
                    }
                } else {
                    Self::send_studio_message(AppToStudio::A11yReadDone { req, user_seq: self.remote_activity.user_seq() });
                }
                #[cfg(target_arch = "wasm32")]
                let _ = (req, window, present);
            }
            StudioToApp::A11yLookup { req, query } => {
                if self.a11y.request_lookup(crate::a11y::LookupSource::Host(req), &query) {
                    self.redraw_all();
                } else {
                    Self::send_studio_message(AppToStudio::A11yLookupDone { req });
                }
            }
            StudioToApp::A11yAction { bytes, flags } => {
                match makepad_a11y::wire::decode_action(&bytes) {
                    Ok(action) => {
                        let target = self.a11y.node_window(action.node).unwrap_or(window_id);
                        #[cfg(not(target_arch = "wasm32"))]
                        let _origin = (flags & makepad_hal::input::MOD_INJECTED != 0).then(|| crate::remote::remote_input_scope(self));
                        #[cfg(target_arch = "wasm32")]
                        let _ = flags;
                        self.dispatch_a11y_action(target, action);
                    }
                    Err(error) => crate::error!("{error}"),
                }
            }
            StudioToApp::A11yType { req, text } => self.a11y_type_hosted(req, text),
            StudioToApp::Kill => {
                self.call_event_handler(&Event::Shutdown);
                return true;
            }
            StudioToApp::Custom(data) => {
                // a read's flavours, ahead of its answer (handle_host_relay)
                if let Some(flavours) = crate::window_controls::HostedClipboard::parse(&data) {
                    self.clipboard.hosted_flavours = Some(flavours);
                } else if crate::ime::HostedBack::parse(&data).is_some_and(|back| back.handled.is_none()) {
                    let event = Event::BackPressed { handled: std::cell::Cell::new(false) };
                    self.call_event_handler(&event);
                    let Event::BackPressed { handled } = event else { unreachable!() };
                    let reply = crate::ime::HostedBack { handled: Some(handled.get()) }.to_json();
                    // a domain answers its parent (the WM) over the HAL; a hosted process over its socket
                    #[cfg(not(target_arch = "wasm32"))]
                    let sent = self.hal_send_parent_message(&reply);
                    #[cfg(target_arch = "wasm32")]
                    let sent = false;
                    if !sent {
                        Self::send_studio_message(AppToStudio::Custom(reply));
                    }
                } else if let Some(shown) = makepad_studio_protocol::HostedVisible::parse(&data) {
                    let hidden = !shown.visible;
                    if self.hosted_hidden != hidden {
                        self.hosted_hidden = hidden;
                        if !hidden {
                            // What the host could not show meanwhile is stale.
                            self.redraw_all();
                        }
                    }
                } else if let Some(dropdown) = makepad_studio_protocol::HostedDropdown::parse(&data) {
                    // The host turned away from this app's tray dropdown: a popup dismissed.
                    #[cfg(not(target_arch = "wasm32"))]
                    if dropdown.op == makepad_studio_protocol::dropdown_op::DISMISS {
                        self.hal_hosted_popup_dismissed(dropdown.window_id);
                    }
                    #[cfg(target_arch = "wasm32")]
                    let _ = dropdown;
                } else if let Some(window) = crate::window_controls::HostedWindow::parse(&data) {
                    #[cfg(not(target_arch = "wasm32"))]
                    if window.op == crate::window_controls::hosted_window_op::CLOSE_REQUEST {
                        self.hal_hosted_close_request(window.window_id);
                    }
                    #[cfg(target_arch = "wasm32")]
                    let _ = window;
                } else if let Some(fullscreen) = crate::ime::HostedFullscreen::parse(&data) {
                    // A fullscreen window draws no caption (widgets `Window`), and its geometry
                    // says it is fullscreen (`WindowHandle::is_fullscreen`), as a native one's does.
                    let window_id = self.windows.id_iter().find(|w| w.id() == fullscreen.window_id);
                    if let Some(window_id) = window_id {
                        if self.windows[window_id].hosted_fullscreen != fullscreen.on {
                            self.windows[window_id].hosted_fullscreen = fullscreen.on;
                            let old_geom = self.windows[window_id].window_geom.clone();
                            self.windows[window_id].window_geom.is_fullscreen = fullscreen.on;
                            let new_geom = self.windows[window_id].window_geom.clone();
                            self.call_event_handler(&Event::WindowGeomChange(crate::event::WindowGeomChangeEvent { window_id, old_geom, new_geom }));
                            self.redraw_all();
                        }
                    }
                } else if let Some(query) = makepad_studio_protocol::HostedDragQuery::parse(&data) {
                    // The host asks the app's window drag query (the one a
                    // native backend asks for a borderless window).
                    use crate::event::WindowDragQueryResponse as R;
                    let response = std::rc::Rc::new(std::cell::Cell::new(R::NoAnswer));
                    // The window the point is in (a multi-window app's later windows sit at
                    // their own origins in the child's window space), in its own points.
                    let host = crate::makepad_math::dvec2(query.x, query.y);
                    let (window_id, pos) = if self.windows.len() == 0 {
                        (crate::window::CxWindowPool::id_zero(), crate::makepad_math::dvec2(0.0, 0.0))
                    } else {
                        self.windows.window_id_contains(host)
                    };
                    let abs = if self.windows.len() == 0 { host } else { self.stdin_pointer_abs(host, pos, window_id) };
                    self.call_event_handler(&Event::WindowDragQuery(crate::event::WindowDragQueryEvent {
                        window_id,
                        abs,
                        response: response.clone(),
                    }));
                    let answer = match response.get() {
                        R::NoAnswer => makepad_studio_protocol::drag_answer::NO_ANSWER,
                        R::Client => makepad_studio_protocol::drag_answer::CLIENT,
                        R::Caption => makepad_studio_protocol::drag_answer::CAPTION,
                        R::SysMenu => makepad_studio_protocol::drag_answer::SYS_MENU,
                    };
                    // What a double click there does: the window's own declaration.
                    let fullscreen = self.windows.len() != 0 && self.windows.is_valid(window_id) && self.windows[window_id].double_click_fullscreen;
                    let double_click = if fullscreen { makepad_studio_protocol::drag_double::FULLSCREEN } else { makepad_studio_protocol::drag_double::MAXIMISE };
                    Self::send_studio_message(AppToStudio::Custom(
                        makepad_studio_protocol::HostedDragAnswer { id: query.id, response: answer, double_click }.to_json(),
                    ));
                } else {
                    self.call_event_handler(&Event::Custom(data));
                }
            }
            StudioToApp::Relay(relay) => self.handle_host_relay(relay),
            StudioToApp::KeepAlive | StudioToApp::None => {}
            StudioToApp::LiveChange { file_name, content } => {
                self.script_data
                    .live_reload
                    .queue_file_change(file_name, content);
            }
            // Stdin-specific: Tick, Swapchain, WindowGeomChange are handled
            // by callers before delegating here. In windowed mode they are
            // no-ops (the native event loop handles them).
            StudioToApp::Tick
            | StudioToApp::Swapchain(_)
            | StudioToApp::WindowGeomChange { .. }
            | StudioToApp::NativeApp(_)
            | StudioToApp::TweakRay(_) => {}
        }
        false
    }

    /// Wake and redraw after an installed compiler patch, including while idle.
    #[cfg(relax)]
    fn poll_live_patch(&mut self) {
        self.take_in_live_patches(false);
    }

    /// Takes in the installed compiler patches this context has not (re-runs the designs they
    /// changed, redraws). On a patch's wake; `now`: also before its wake is served, for a grab,
    /// whose frame shows every patch installed before it was asked for.
    #[cfg(relax)]
    pub(crate) fn take_in_live_patches(&mut self, now: bool) {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        static INSTALLED: AtomicBool = AtomicBool::new(false);
        static CHANGED: AtomicBool = AtomicBool::new(false);
        // the patch count the designs were last re-run for (std::relax::patched)
        static SEEN: AtomicU64 = AtomicU64::new(0);
        extern "C" fn wake() {
            CHANGED.store(true, Ordering::Release);
            crate::thread::SignalToUI::set_internal_signal();
        }
        if !INSTALLED.swap(true, Ordering::Relaxed) {
            std::relax::on_patch(wake);
            // patches before this run's first look built nothing of this run: skip them
            let mut seen = 0;
            std::relax::patched(&mut seen);
            SEEN.store(seen, Ordering::Relaxed);
            self.live_patches = seen;
        }
        let woke = CHANGED.swap(false, Ordering::AcqRel);
        if !woke && !now {
            return;
        }
        // a design (script_mod!) is evaluated once, from its `script_mod` fn: when a patch
        // changed that code, the patched files' designs run again from it; when it changed what
        // they build but not their text, they run again keeping what code set (design_rerun).
        // A body-only edit only redraws (a handle_event edit in an app's main.rs re-ran the
        // whole app's design: 330 ms from patch to frame, 1.3 s the first time)
        let mut seen = SEEN.load(Ordering::Relaxed);
        let patched = std::relax::patched(&mut seen);
        if !woke && seen == SEEN.load(Ordering::Relaxed) {
            return;
        }
        self.take_live_patch(&patched);
        if seen != SEEN.load(Ordering::Relaxed) {
            self.first_draw.note_patch();
        }
        SEEN.store(seen, Ordering::Relaxed);
        self.live_patches = seen;
        // files the app read that the save changed: after its code and designs are in, so a
        // file that needs the save's new code is taken in by it
        if !patched.resources.is_empty() {
            self.call_event_handler(&Event::ResourcesChanged(crate::event::ResourcesChangedEvent { paths: patched.resources }));
        }
        self.redraw_all();
        // the wake may be a restart request (std::relax::restart_requested)
        crate::restart::poll_requested();
    }

    /// Drain the global control channel and dispatch each message as an event.
    /// Must be called from the event loop (not from inside an event handler).
    /// Also services the `--remote` HTTP control surface, which every backend
    /// therefore gets by calling this one function.
    pub fn poll_control_channel(&mut self) {
        #[cfg(relax)]
        self.poll_live_patch();
        use crate::makepad_math::dvec2;
        use crate::web_socket::CONTROL_CHANNEL;
        use crate::window::CxWindowPool;
        crate::remote::poll(self);
        // makepad inspect's queries for a VM of this thread that is idle now (`src`, `vm get`)
        crate::makepad_script::inspect_query::serve_idle();
        let msgs: Vec<StudioToApp> = {
            let lock = CONTROL_CHANNEL.lock().unwrap();
            if let Some(rx) = lock.as_ref() {
                rx.try_iter().collect()
            } else {
                return;
            }
        };
        let window_id = CxWindowPool::id_zero();
        let pos = dvec2(0.0, 0.0);
        for msg in msgs {
            self.dispatch_studio_msg(msg.unbatched(), window_id, pos);
        }
    }

    pub(crate) fn run_live_edit_if_needed(&mut self, _backend: &str) {
        // Three independent triggers, fanning out to two events. The
        // critical distinction between FileChange and Manual is whether
        // we follow LiveEdit up with an immediate ScriptReapply pass in
        // the SAME tick — manual triggers (rotation) defer it to the next
        // tick to keep each tick's work bounded, since rotation can fire
        // multiple WindowGeomChange events back-to-back during the
        // animation and each Apply walk over the full widget tree is
        // non-trivial on mobile hardware.
        //
        // 1. `LiveEditTrigger::FileChange` — file watcher delivered a
        //    hot-reloaded `script_mod!` block (or studio websocket sent
        //    a `LiveChange`). The DSL itself changed: its draw objects
        //    are new, so `reset_for_design_rerun` drops the object-keyed
        //    shader cache (the content-keyed function cache stays, and
        //    only the edited module's shaders generate again). Any preference
        //    re-broadcast in the LiveEdit handler propagates immediately
        //    via the same-tick `ScriptReapply` follow-up — file changes
        //    are a live-coding scenario where the user wants to see the
        //    update right away. `LiveEditTrigger::CodePatch` is the same
        //    pass applied with `Apply::Rebake`: a compiler patch changed
        //    what the designs build (a layout, an item) but not their
        //    text, so what code set at run time stays.
        //
        // 2. `LiveEditTrigger::Manual` — `cx.request_live_edit()` was
        //    called (canonical case: safe-area insets changed on iOS
        //    rotation, where `mod.widgets.SAFE_INSET_PAD_*` heap
        //    primitives need to be re-baked into `script_mod!` block
        //    expressions). The DSL did NOT change; we skip
        //    `reset_for_live_reload` (no shader code changed), and we
        //    skip the immediate ScriptReapply follow-up — if the
        //    LiveEdit handler set `pending_script_reapply` (e.g. an app
        //    re-broadcasting preferences), it lands on the next event-
        //    loop tick. Without this split, rotation incurred a visible
        //    1-2s lag from doing two full Apply walks per geom change.
        //
        // 3. `LiveEditTrigger::None` + `pending_script_reapply` — set by
        //    `cx.request_script_reapply()` after runtime mutations to a
        //    *shared* heap *object* (`script_eval!` overriding
        //    `mod.widgets.IMG_MSG_FIT.max`, etc.). Re-running script_mod
        //    would clobber those overrides; we fire `Event::ScriptReapply`
        //    which re-applies the captured `app_value` with
        //    `Apply::ScriptReapply` — no script_mod re-run, runtime
        //    overrides preserved, imperative-setter fields early-return.
        use crate::live_reload::LiveEditTrigger;
        let had_reload = self.has_pending_live_edit_reload();
        if had_reload {
            self.script_data.live_reload.live_edit_active = true;
        }
        match self.handle_live_edit() {
            trigger @ (LiveEditTrigger::FileChange | LiveEditTrigger::CodePatch) => {
                let t0 = Cx::time_now();
                self.draw_shaders.reset_for_design_rerun();
                self.pending_script_reapply = false;
                // a code patch that left every design's text as it was keeps what code set
                self.live_edit_apply = if trigger == LiveEditTrigger::CodePatch {
                    crate::makepad_script::Apply::Rebake
                } else {
                    crate::makepad_script::Apply::Reload
                };
                self.call_event_handler(&Event::LiveEdit);
                self.redraw_all();
                crate::trace!("design", "live edit event {:.1} ms; {} shader(s), {} to compile", (Cx::time_now() - t0) * 1e3, self.draw_shaders.shaders.len(), self.draw_shaders.compile_set.len());
                if self.pending_script_reapply {
                    self.pending_script_reapply = false;
                    self.call_event_handler(&Event::ScriptReapply);
                    self.redraw_all();
                }
            }
            LiveEditTrigger::Manual => {
                // A style reload re-evaluates Splash modules under the names
                // they had, so their bodies' script addresses now hold new
                // code: the object and function-address shader caches would
                // hand back the previous shaders (or another template's).
                // Only the code-keyed cache stays valid.
                if self.pending_style_reload {
                    self.draw_shaders.reset_for_live_reload();
                }
                // Clear `pending_script_reapply` defensively — LiveEdit's
                // script_mod re-run clobbers heap overrides anyway, and an
                // app-level handler that re-broadcasts sets a fresh flag
                // that lands on the next tick.
                self.pending_script_reapply = false;
                // The DSL did not change, so re-apply with `Rebake`: the
                // re-run only exists to pick up new `SAFE_INSET_PAD_*`
                // values, and imperative runtime state must survive it.
                self.live_edit_apply = crate::makepad_script::Apply::Rebake;
                self.call_event_handler(&Event::LiveEdit);
                self.redraw_all();
            }
            LiveEditTrigger::None => {
                if self.pending_script_reapply {
                    self.pending_script_reapply = false;
                    self.call_event_handler(&Event::ScriptReapply);
                    self.redraw_all();
                }
            }
        }
        if had_reload {
            self.script_data.live_reload.live_edit_active = false;
            self.script_data.live_reload.live_edit_seq += 1;
            crate::remote::resolve_reload_waiters(self);
        }
    }

    /// Process a pending file/override reload from the event loop or a test.
    /// Call outside event handlers. Returns true if a file/override reload pass ran.
    pub fn process_live_edit(&mut self) -> bool {
        let before = self.live_edit_seq();
        self.run_live_edit_if_needed("manual");
        self.live_edit_seq() != before
    }

    #[allow(dead_code)]
    pub fn encode_rgba_as_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
        use makepad_zune_png::{
            makepad_zune_core::{
                bit_depth::BitDepth, colorspace::ColorSpace, options::EncoderOptions,
            },
            PngEncoder,
        };
        let options = EncoderOptions::default()
            .set_width(width as usize)
            .set_height(height as usize)
            .set_depth(BitDepth::Eight)
            .set_colorspace(ColorSpace::RGBA);
        let mut encoder = PngEncoder::new(rgba, options);
        let mut out = Vec::new();
        encoder
            .encode(&mut out)
            .map_err(|err| format!("png encode failed: {err:?}"))?;
        Ok(out)
    }

    // event handler wrappers

    fn invoke_event_handler(&mut self, event: &Event) {
        let event_handler = self.event_handler.clone();
        // The active flag excludes aliasing, while the Rc keeps this stable
        // allocation alive even if the handler mutates `Cx`.
        unsafe {
            (&mut *event_handler.get())(self, event);
        }
    }

    fn event_dispatch_is_reentrant(&self, event: &Event) -> bool {
        if self.event_handler_dispatch_active.get() {
            crate::error!(
                "Rejected synchronous re-entry while dispatching event {}",
                event.name()
            );
            return true;
        }
        false
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn reset_event_dispatch_state(&mut self) {
        self.event_handler_dispatch_active.set(false);
        self.perf_monitor.event_depth.set(0);
    }

    pub(crate) fn inner_call_event_handler(&mut self, event: &Event) {
        let _phase = crate::thread::ui_event_phase(event);
        if self.event_dispatch_is_reentrant(event) {
            return;
        }
        self.event_id += 1;
        // PerfMonitor "event" channel: time only the OUTERMOST dispatch —
        // Paint recurses into this from the Timer handler on macos.
        let perf_timing = self.perf_monitor.enabled();
        if perf_timing {
            self.perf_monitor
                .event_depth
                .set(self.perf_monitor.event_depth.get() + 1);
        }
        let dispatch_guard = EventDispatchGuard {
            active: self.event_handler_dispatch_active.clone(),
            event_depth: perf_timing.then(|| self.perf_monitor.event_depth.clone()),
        };
        self.event_handler_dispatch_active.set(true);
        let perf_t0 = (perf_timing && self.perf_monitor.event_depth.get() == 1)
            .then(Cx::monotonic_now);
        if (Cx::has_studio_web_socket()
            && !crate::web_socket::STUDIO_STDOUT_MODE.load(std::sync::atomic::Ordering::SeqCst))
            || Cx::local_profile_capture_enabled()
        {
            let start = self.seconds_since_app_start();
            self.invoke_event_handler(event);
            let end = self.seconds_since_app_start();
            Cx::send_studio_message(AppToStudio::EventSample(EventSample {
                event_u32: event.to_u32(),
                start: start,
                event_meta: if let Event::Timer(TimerEvent { timer_id, .. }) = event {
                    *timer_id
                } else {
                    0
                },
                end: end,
            }))
        } else {
            self.invoke_event_handler(event);
        }
        drop(dispatch_guard);
        // A claim during this event cancelled presses that were already
        // handled earlier in it: each loser gets its terminal cancelled
        // FingerUp now, before any further input, from a dispatch of its own.
        let pending = self.fingers.take_pending_cancels(0.0);
        if !pending.is_empty() {
            let now = self.seconds_since_app_start();
            for mut cancel in pending {
                cancel.time = now;
                self.inner_call_event_handler(&Event::FingerCancel(cancel));
            }
        }
        if perf_timing {
            if let Some(t0) = perf_t0 {
                self.perf_monitor.add(
                    crate::perf_monitor::PERF_CHANNEL_EVENT,
                    ((Cx::monotonic_now() - t0).max(0.0) * 1_000_000.0) as u64,
                );
            }
        }

        if Cx::has_studio_web_socket() {
        }

        // Reset widget query invalidation after all views have processed it.
        // We wait until event_id is at least 1 events past the invalidation event
        // to ensure the cache clear has propagated through the widget hierarchy
        // during the previous event cycle.
        if let Some(event_id) = self.widget_query_invalidation_event {
            if self.event_id > event_id + 1 {
                self.widget_query_invalidation_event = None;
            }
        }
    }

    /// Deliver everything the last event or draw left queued (actions
    /// posted from other threads and from handlers, triggers, a key-focus
    /// change requested while drawing, window geometry changes, a cleared
    /// hover) now, at the current time. The virtual clock does this before
    /// it advances a frame: otherwise such work ran with whatever event came
    /// next, before or after the advance depending on the machine's load,
    /// and a timer it started (a caret blink) landed a frame apart from run
    /// to run.
    #[cfg(not(target_arch = "wasm32"))]
    #[cfg_attr(target_os = "android", allow(dead_code))] // only the remote bridge settles events, and Android has none
    pub(crate) fn settle_deferred_events(&mut self) {
        self.pump_action_receiver_if_started();
        self.handle_triggers();
        self.handle_actions();
        self.inner_key_focus_change();
        self.handle_pending_window_geom_changes();
        self.handle_pending_clear_hover();
    }

    pub(crate) fn inner_key_focus_change(&mut self) {
        if let Some((prev, focus)) = self.keyboard.cycle_key_focus_changed() {
            self.inner_call_event_handler(&Event::KeyFocus(KeyFocusEvent { prev, focus }));
        }
        // A text input that lost the key focus may have asked for a hide after the one that took it cancelled it.
        if std::mem::take(&mut self.keyboard.is_text_ime_hide_cancelled) {
            self.keyboard.is_text_ime_hide_deferred = false;
        }
    }

    pub fn handle_triggers(&mut self) {
        // post op events like signals, triggers and key-focus
        let mut counter = 0;
        while self.triggers.len() != 0 {
            counter += 1;
            let spare = std::mem::take(&mut self.spare_triggers);
            let triggers = std::mem::replace(&mut self.triggers, spare);
            let event = Event::Trigger(TriggerEvent { triggers });
            self.inner_call_event_handler(&event);
            if let Event::Trigger(TriggerEvent { mut triggers }) = event {
                let used = triggers.len();
                triggers.clear();
                if triggers.capacity() > 64 && used < triggers.capacity() / 8 {
                    triggers.shrink_to(used);
                }
                self.spare_triggers = triggers;
            }
            self.inner_key_focus_change();
            if counter > 100 {
                crate::error!("Trigger feedback loop detected");
                break;
            }
        }
    }

    pub fn handle_actions(&mut self) {
        // post op events like signals, triggers and key-focus
        let mut counter = 0;
        while self.new_actions.len() != 0 {
            counter += 1;
            let mut actions = Vec::new();
            std::mem::swap(&mut self.new_actions, &mut actions);
            self.inner_call_event_handler(&Event::Actions(actions));
            self.inner_key_focus_change();
            if counter > 100 {
                crate::error!("Action feedback loop detected");
                crate::error!("New actions {:#?}", self.new_actions);
                break;
            }
        }
    }

    /// Dispatch any `WindowGeomChange` events queued by code that ran during
    /// the current event dispatch (typically `Cx::set_window_dpi_override`
    /// called from a widget handler). Drained the same way as `handle_actions`
    /// — swap, dispatch each, repeat until quiescent. Each dispatch is a
    /// fresh `inner_call_event_handler` call after the previous dispatch has
    /// completed, so it is not rejected as synchronous re-entry.
    pub fn handle_pending_window_geom_changes(&mut self) {
        let mut counter = 0;
        while !self.pending_window_geom_changes.is_empty() {
            counter += 1;
            let mut events = Vec::new();
            std::mem::swap(&mut self.pending_window_geom_changes, &mut events);
            for event in events {
                self.inner_call_event_handler(&Event::WindowGeomChange(event));
                self.inner_key_focus_change();
            }
            if counter > 100 {
                crate::error!("WindowGeomChange feedback loop detected");
                break;
            }
        }
    }

    /// How many queued synthetic events one dispatch turn sends out; the rest go next frame.
    const MAX_SYNTHETIC_EVENTS_PER_TURN: usize = 32;

    /// Dispatches the events queued with `Cx::push_synthetic_event`, as the platform dispatches
    /// its own: a key goes into `keys_down`, a `VirtualKeyboard` event sets the keyboard's height,
    /// and the key focus settles after each. Events the dispatched ones queue go out too, while
    /// `budget` lasts; the rest wait for the next frame, never dropped.
    pub(crate) fn handle_pending_synthetic_events(&mut self, budget: &mut usize) {
        while *budget > 0 {
            let Some(event) = self.pending_synthetic_events.pop_front() else {
                return;
            };
            *budget -= 1;
            match &event {
                Event::VirtualKeyboard(e) => self.keyboard.note_virtual_keyboard_event(e),
                Event::KeyDown(e) => self.keyboard.process_key_down(*e),
                Event::KeyUp(e) => self.keyboard.process_key_up(*e),
                _ => {}
            }
            self.inner_call_event_handler(&event);
            self.inner_key_focus_change();
        }
        if !self.pending_synthetic_events.is_empty() {
            crate::log!(
                "{} synthetic events left after {} in one dispatch turn: the rest go out next frame",
                self.pending_synthetic_events.len(),
                Self::MAX_SYNTHETIC_EVENTS_PER_TURN
            );
            self.new_next_frame();
        }
    }

    /// Clears all widgets' hover/pressed visuals by dispatching one
    /// `Event::ClearHover` once the current event and its actions finish,
    /// for when an overlay kept the normal hover-outs from arriving.
    pub fn clear_all_hovers(&mut self) {
        self.clear_hover_queued = true;
    }

    pub(crate) fn handle_pending_clear_hover(&mut self) {
        if self.clear_hover_queued {
            self.clear_hover_queued = false;
            self.inner_call_event_handler(&Event::ClearHover);
            self.handle_actions();
        }
    }

    pub(crate) fn call_event_handler(&mut self, event: &Event) {
        #[cfg(not(target_arch = "wasm32"))]
        self.first_draw.note_event(event);
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(event, Event::Shutdown) {
            self.splash_trace_exit();
        }
        // Under `makepad run` with an agent watching (makepad inspect), the dispatch is a retry
        // boundary: a panic in it parks for the agent, and when the agent resumes it with
        // `retry` (after a hot patch) the event is dispatched again with the patched code.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(r) = relax_retry::hooks() {
            let name = event.name();
            loop {
                (r.enter)(name.as_ptr(), name.len());
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.call_event_handler_once(event)));
                (r.leave)();
                match res {
                    Ok(()) => return,
                    Err(p) => {
                        if !(r.take)() {
                            std::panic::resume_unwind(p);
                        }
                    }
                }
            }
        }
        self.call_event_handler_once(event)
    }

    /// The signal hooks (`Cx::signal_hooks`): before the app hears an `Event::Signal`, and on a
    /// beat whose wake was a hook's own signal (`SignalToUI::set_for_hooks`) alone.
    pub(crate) fn run_signal_hooks(&mut self) {
        for hook in self.signal_hooks.clone() {
            hook(self);
        }
    }

    fn call_event_handler_once(&mut self, event: &Event) {
        let _phase = crate::thread::ui_event_phase(event);
        if self.event_dispatch_is_reentrant(event) {
            return;
        }
        if let Event::VirtualKeyboard(keyboard_event) = event {
            self.keyboard.note_virtual_keyboard_event(keyboard_event);
        }
        match event {
            Event::MousePointerLockChanged(locked) => self.mouse_pointer_locked = *locked,
            // A window that loses the focus loses the lock with it.
            Event::WindowLostFocus(_) => self.mouse_pointer_locked = false,
            _ => {}
        }
        crate::remote::note_user_event(self, event);
        match event {
            Event::Signal => crate::frame_sources::signal(),
            Event::Timer(t) => crate::frame_sources::timer_fired(t.timer_id),
            _ => {}
        }
        if let Event::Signal = event {
            self.run_signal_hooks();
        }
        for i in 0..self.event_hooks.len() {
            (self.event_hooks[i])(self, event);
        }
        if let Event::Shutdown = event {
            // every quit path ends here (a window close, a lost session): the shutdown starts
            crate::cx::relax_quit_started();
            // An open `/cap/start` file is finished before the app goes.
            crate::remote::finish_capture_on_shutdown(self);
        }
        if let Some(drag) = self.drag_drop.internal_drag_event(event) {
            if let crate::event::InternalDragEvent::End = drag {
                // The Escape that calls a drag off belongs to the drag, as in an OS drag: the app
                // never hears it, so its release has no cancel scope to close.
                self.cancel_scopes.handle_event(event, false, true, None);
            } else {
                // The pointer event goes out first and the drag one is appended, the
                // way every other backend orders it: a widget that ends its gesture on
                // FingerUp never sees one otherwise, and stays stuck mid-drag.
                self.drag_drop.suspend_internal_drag();
                self.call_event_handler(event);
                self.drag_drop.resume_internal_drag();
            }
            match drag {
                crate::event::InternalDragEvent::Drag(event) => {
                    self.call_event_handler(&Event::Drag(event));
                    self.drag_drop.cycle_drag();
                }
                crate::event::InternalDragEvent::Drop(event) => {
                    self.call_event_handler(&Event::Drop(event));
                    self.drag_drop.cycle_drag();
                    self.call_event_handler(&Event::DragEnd);
                    self.drag_drop.cycle_drag();
                }
                crate::event::InternalDragEvent::End => {
                    self.call_event_handler(&Event::DragEnd);
                    self.drag_drop.cycle_drag();
                }
            }
            return;
        }
        if matches!(event, Event::Startup) {
            // what other threads posted so far (`Cx::post_action`) reaches the app after this
            self.started = true;
            crate::thread::SignalToUI::set_action_signal();
            // Tries the in-app soft keyboard on a desktop: it becomes the input path and, as on a
            // phone, shows for every text field (the desktop's keyboard counts as none).
            #[cfg(not(target_arch = "wasm32"))]
            if std::env::var("MAKEPAD_VIRTUAL_KEYBOARD").as_deref() == Ok("1") {
                self.keyboard.use_renderstack_keyboard = true;
                self.keyboard.set_physical_keyboard_state(false);
            }
            self.initialize_memory_budget();
            // The workers boot now, before the app exists, so the first job
            // never waits for a thread (a Web Worker takes hundreds of ms).
            self.warm_task_pool();
        }
        if !matches!(event, Event::Shutdown) {
            crate::thread::service_scheduler(self, event);
        }

        // A scrub pin listens for the button-up ITSELF: release must never
        // depend on a widget hit path. Schedule the cursor release here,
        // but do NOT clear the capture's pin flag yet — the flag must
        // survive THIS dispatch so every suppression gate (hover, new
        // captures, the tweak pick pass) still stands down while the owner
        // receives its FingerUp; clearing early let the pick pass eat the
        // up. The flag dies WITH the capture in fingers.mouse_up, which
        // every platform calls right after this dispatch.
        if let Event::MouseUp(e) = event {
            if e.button.is_primary() && self.fingers.has_pinned_capture() {
                self.platform_ops
                    .push_back(crate::cx_api::CxOsOp::PinMousePointer(false));
            }
        }
        // The exploded z-layer view is LIVE: the intercept claims only
        // its own keys and the orbit drag (on raw screen coordinates), then
        // the router re-addresses every other pointer event to the plane
        // its ray lands on so ordinary dispatch — hover, wheel scrolling,
        // the tweaker's pick — works on the exploded app. (After the pin
        // hook: leaving mid-drag must never strand a hidden cursor.)
        let intercepted = self.sploded_intercept(event);
        let starts_scroll_gesture = matches!(event, Event::Scroll(e) if self.fingers.scroll_latch.starts_finger_gesture(e));
        // Settle ownership before widget dispatch, including presses consumed by a
        // platform overlay so their release cannot cancel a second thing underneath.
        let widget_owner = self.cancel_scopes.resolve_widget_owner(event, starts_scroll_gesture, intercepted, |swipe_window, lookup| {
            self.cancel_scope_resolver.and_then(|resolve| resolve(self, swipe_window, lookup))
        });
        self.cancel_scopes.handle_event(event, starts_scroll_gesture, intercepted, widget_owner);
        if intercepted {
            return;
        }
        let routed = self.sploded_route(event);
        let event = routed.as_ref().unwrap_or(event);
        if let Event::PermissionResult(result) = event {
            self.handle_camera_permission_result(result);
        }
        // A press ends the scroll gesture in progress, as it ends a wheel scroll in browsers.
        let is_press = match event {
            Event::MouseDown(_) => true,
            Event::TouchUpdate(e) => e.touches.iter().any(|t| t.state == crate::event::TouchState::Start),
            _ => false,
        };
        if is_press {
            self.fingers.scroll_latch.reset();
        }
        // Moving the pointer off a wheel scroll's owner once the wheel rests ends that owner's scroll.
        if let Event::MouseMove(e) = event {
            if self.fingers.scroll_latch.is_wheel_resting(e.time) {
                for axis in [Vec2Index::X, Vec2Index::Y] {
                    let owner = self.fingers.scroll_latch.owner(axis);
                    if !owner.is_empty() && !owner.clipped_rect(self).contains(e.abs) {
                        self.fingers.scroll_latch.release(axis);
                    }
                }
            }
        }
        if let Event::Scroll(e) = event {
            // A sweep lock is checked as each owner handles the event instead, since an open modal
            // holds one and lifts it only while its content handles events.
            let are_owners_live = [Vec2Index::X, Vec2Index::Y].map(|axis| {
                let owner = self.fingers.scroll_latch.owner(axis);
                owner.is_valid(self) && self.is_scrolling_allowed_within(&owner)
            });
            self.fingers.scroll_latch.begin_event(e, are_owners_live);
        }
        self.inner_call_event_handler(event);
        if let Event::Scroll(e) = event {
            self.fingers.scroll_latch.end_event(e);
        }
        // One budget for the whole turn, both drains below.
        let mut synthetic_budget = Self::MAX_SYNTHETIC_EVENTS_PER_TURN;
        self.handle_pending_synthetic_events(&mut synthetic_budget);
        // Dispatch any synthetic geom changes queued during the original
        // handler (e.g. runtime dpi_override updates) before triggers and
        // actions, so layout-dependent reactions see the new geometry.
        self.handle_pending_window_geom_changes();
        self.inner_key_focus_change();
        self.handle_triggers();
        self.handle_actions();
        // Drain script task queues after each event dispatch cycle so
        // widget->script calls run immediately instead of waiting for tick/timer paths.
        self.handle_script_tasks();
        // Action handlers and script callbacks can queue synthetic events too.
        self.handle_pending_synthetic_events(&mut synthetic_budget);
        // Script callbacks can enqueue actions/triggers; flush them in the same cycle.
        self.handle_pending_window_geom_changes();
        self.inner_key_focus_change();
        self.handle_triggers();
        self.handle_actions();
        self.handle_pending_clear_hover();
        if matches!(event, Event::Shutdown) {
            crate::thread::service_scheduler(self, event);
            #[cfg(any(
                target_os = "android",
                target_os = "linux",
                target_os = "macos",
                target_os = "ios",
                target_os = "tvos",
                target_os = "windows"
            ))]
            self.finish_native_storage_writes();
            self.close_task_pool();
            self.thread_spawner.close_runtime();
        }
    }

    /// A platform caught a panic that unwound out of an event or draw
    /// dispatch and goes on. What an unwound frame cannot put back itself
    /// is put back here: the script VM has parked itself (the `with_vm`
    /// family catches, parks and resumes) and the draw contexts returned
    /// their stacks on drop, so what remains is a draw whose redraw list
    /// went down with the frame — everything is asked to draw again — and
    /// a check that the VM really did come back.
    #[allow(dead_code)]
    pub(crate) fn recover_after_caught_panic(&mut self) {
        self.in_draw_event = false;
        self.in_draw_redraws.clear();
        // contained at the turn: no dispatch is running any more. An unwind that skipped the
        // dispatch guard (a fault turned into a panic in code without a landing pad for it) left
        // the flag set, and every later event -- NextFrame, Draw, QuitRequested, Shutdown -- was
        // rejected as re-entrant: the app looked alive but never drew again nor shut down (its
        // pool threads leaked, so `session relaunch` was refused)
        self.event_handler_dispatch_active.set(false);
        self.perf_monitor.event_depth.set(0);
        if self.script_vm.is_none() {
            crate::error!(
                "the script VM did not survive an unwound event handler: every later script entry will be refused as re-entrant"
            );
        }
        self.redraw_all();
    }

    #[allow(dead_code)]
    pub(crate) fn set_physical_keyboard_state(&mut self, connected: bool) {
        self.keyboard.set_physical_keyboard_state(connected);
    }

    #[allow(dead_code)]
    pub(crate) fn update_physical_keyboard_state(&mut self, connected: bool) {
        if let Some(event) = self.keyboard.update_physical_keyboard_state(connected) {
            self.call_event_handler(&Event::PhysicalKeyboard(event));
        }
    }

    // helpers

    /*
    pub (crate) fn call_all_keys_up(&mut self) {
        let keys_down = self.keyboard.all_keys_up();
        for key_event in keys_down {
            self.call_event_handler(&Event::KeyUp(key_event))
        }
    }*/

    pub(crate) fn call_draw_event(&mut self, time: f64) {
        let time = crate::remote::app_clock::now().unwrap_or(time);
        let mut draw_event = DrawEvent::default();
        std::mem::swap(&mut draw_event, &mut self.new_draw_event);
        draw_event.time = time;
        if self.a11y.on { self.a11y_begin_frame(draw_event.redraw_all); }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.a11y_answer_drawn = self.a11y_take_answer_frame();
        }
        // one drawing, however many draw contexts the handler makes
        self.drawing_id += 1;
        self.drawing_start = self.redraw_id;
        self.in_draw_redraws.clear();
        self.in_draw_event = true;
        self.drawing_xr_frame = std::mem::take(&mut self.xr_frame_due);
        // A draw that unwound (e.g., a panic the platform caught) can't leave a KeyboardView's scope behind.
        self.ime_scope = 0;
        crate::frame_trace::note_drawn();
        // The flag comes down whether the draw returned or unwound: a
        // platform that catches the panic and goes on must not have every
        // later `redraw` refused as "already drawing".
        self.pass_load.draw_begin();
        let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.call_event_handler(&Event::Draw(draw_event))
        }));
        self.pass_load.draw_end();
        self.in_draw_event = false;
        self.drawing_xr_frame = false;
        if let Err(payload) = drawn {
            // an app that panics in every draw still reaches the end of its collect run
            #[cfg(not(target_arch = "wasm32"))]
            self.collect_after_draw();
            std::panic::resume_unwind(payload);
        }
        self.carry_in_draw_redraws();
        self.validate_scoped_sweep_locks_after_draw();
        self.keep_unrepeated_recordings();
        if let Some(mut hook) = self.post_draw_hook.take() {
            hook(self);
            if self.post_draw_hook.is_none() {
                self.post_draw_hook = Some(hook);
            }
        }

        self.a11y_finish_frame();

        // The frame's recording boundary: every draw list has finished
        // recording. The geometries dropped since the last redraw are freed
        // now, except those a live draw call still names (see
        // `CxGeometryPool`); the scan runs only when something was dropped.
        if self.geometries.has_unreleased() {
            self.draw_lists.referenced_geometries_into(&mut self.referenced_geometries);
            self.geometries.release_unreferenced(&self.referenced_geometries);
        }

        #[cfg(not(target_arch = "wasm32"))]
        self.collect_after_draw();

        if Cx::has_studio_web_socket() {
        }
    }

    /// One beat's NextFrame dispatch, as the event loop makes it (public for the widget
    /// crates' tests, which drive a bare `Cx` the way the loop does).
    #[doc(hidden)]
    pub fn call_next_frame_event(&mut self, time: f64) {
        #[cfg(target_arch = "wasm32")]
        self.dispatch_clipboard_reads();
        // Under the virtual clock a NextFrame is a frame of `/step`, never
        // of the backend's paint beat; the pending set waits for one.
        if crate::remote::app_clock::enabled() && !self.app_clock.dispatching_frame {
            return;
        }
        let time = crate::remote::app_clock::now().unwrap_or(time);
        let spare = std::mem::take(&mut self.spare_next_frames);
        let mut set = std::mem::replace(&mut self.new_next_frames, spare);
        // Frames for some widgets alone go down their branches only while no frame for every
        // widget is pending; with one, they all go out with it. The buffer is the last
        // dispatch's, so a steady stream of them allocates nothing.
        let targeted = self.next_frame_route.take_requests(&mut self.new_next_frames_targeted);
        let targets_alone = set.is_empty() && !targeted.is_empty();
        set.extend(targeted.iter().map(|(_, frame)| *frame));

        self.performance_stats.process_frame_data(time);

        if set.contains(&self.textures.1.readbacks.legacy_retry) {
            self.textures.1.readbacks.legacy_retry = Default::default();
            let waiting = self.textures.1.readbacks.legacy_waiting.clone();
            for texture in waiting {
                self.request_render_texture_capture(&texture);
                // The context is still full: later captures keep their place.
                if self.textures.1.readbacks.legacy_waiting.contains(&texture) { break; }
            }
        }

        let event = Event::NextFrame(NextFrameEvent {
            set,
            time: time,
            frame: if crate::remote::app_clock::enabled() {
                crate::remote::app_clock::frame()
            } else {
                self.repaint_id
            },
        });
        match &event {
            Event::NextFrame(frame) if targets_alone => {
                let guard = self.next_frame_route.begin(frame, targeted);
                self.call_event_handler(&event);
                drop(guard);
                // A target the widgets didn't hand its frame gets it with every widget next.
                let pending = &mut self.new_next_frames;
                self.next_frame_route.finish(|frame| {
                    pending.insert(frame);
                });
            }
            _ => {
                self.next_frame_route.recycle(targeted);
                self.call_event_handler(&event);
            }
        }
        if let Event::NextFrame(NextFrameEvent { mut set, .. }) = event {
            // `NextFrame::is_event` clones the set at its capacity: one burst must not stay in it.
            let used = set.len();
            set.clear();
            if set.capacity() > 64 && used < set.capacity() / 8 {
                set.shrink_to(used);
            }
            self.spare_next_frames = set;
        }
    }
}

/// Does the pass `consumer` sample the colour target of another pass that
/// has yet to paint, or painted with draws left out (still dirty)?
///
/// The repaint order only knows the parent chain (a parent is painted after
/// its children), but a pass can sample any other pass's target: siblings
/// under one host (a compositor's source and output passes), or a target a
/// later pass in the order renders. Such a consumer records pixels that are
/// about to change, so the backends keep it dirty and paint it again after
/// its source, as they do for their own skipped draws. Without this a
/// consumer painted before its source (or while a pipeline of the source
/// was still compiling, which only showed under load) came out clean with
/// a black or stale sample, and a host waiting for a clean paint read it.
/// Cheap: only render-target textures are looked up, against the passes.
#[allow(dead_code)]
pub(crate) fn samples_incomplete_target(
    passes: &crate::draw_pass::CxDrawPassPool,
    textures: &crate::texture::CxTexturePool,
    texture: crate::texture::TextureId,
    consumer: DrawPassId,
    repaint: u64,
) -> bool {
    sampled_picture(passes, textures, texture, consumer, repaint).to_paint
}

/// Completeness of one pass paint on backends without a separate FrameBuilder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct PassPaintOutcome {
    pub(crate) whole: bool,
    pub(crate) drew_all: bool,
}

impl Default for PassPaintOutcome {
    fn default() -> Self {
        Self { whole: true, drew_all: true }
    }
}

impl PassPaintOutcome {
    #[allow(dead_code)]
    pub(crate) fn left_out(&mut self) {
        self.whole = false;
        self.drew_all = false;
    }

    #[allow(dead_code)]
    pub(crate) fn sampled(&mut self, picture: SampledPicture, has_allocation: bool) {
        if picture.unfinished || (picture.to_paint && !has_allocation) {
            self.whole = false;
        }
    }
}

impl Cx {
    /// Record the outcome of painting `pass_id` at submission `serial`.
    #[allow(dead_code)]
    pub(crate) fn finish_pass_paint(
        &mut self,
        pass_id: DrawPassId,
        outcome: PassPaintOutcome,
        serial: u64,
    ) {
        let before = self.passes[pass_id].painted_serial;
        self.passes[pass_id].painted(outcome.whole, outcome.drew_all, self.repaint_id);
        if outcome.whole {
            self.passes[pass_id].painted_whole_in(serial, before);
        }
    }

    /// Re-dirty live passes whose last paint was incomplete (e.g. draws dropped
    /// while WebGL programs compiled, or sampled an incomplete producer).
    /// `compute_pass_repaint_order` propagates dirtiness to parents and live readers.
    #[allow(dead_code)]
    pub(crate) fn repaint_incomplete_passes(&mut self) -> usize {
        let mut dirtied = 0;
        for id in self.passes.id_iter() {
            if self.passes.0.is_free(id.0) {
                continue;
            }
            let pass = &mut self.passes[id];
            if pass.main_draw_list_id.is_some() && pass.incomplete {
                pass.paint_dirty = true;
                dirtied += 1;
            }
        }
        dirtied
    }
}

/// The picture a pass samples from other passes' colour target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct SampledPicture {
    /// A producer still has to paint it ([`samples_incomplete_target`]): the
    /// consumer paints again after it. Not a producer the consumer feeds (a
    /// feedback read: a probe field's relight reads the field its own chain
    /// paints after it): counted, a settled loop re-dirtied itself at every
    /// paint and repainted every pass it feeds each frame, so a scene that
    /// stood still never stopped painting.
    pub(crate) to_paint: bool,
    /// A producer's picture is unfinished (`CxDrawPass::incomplete`: painted
    /// with a draw left out, or keeping an older picture, while a pipeline
    /// compiles): the consumer's paint is not whole. Nothing is owed a
    /// repaint for it (the pipeline's answer repaints every pass). Of a
    /// producer still to paint, only what it left out itself counts
    /// (`CxDrawPass::left_out`): what it sampled is judged again when it
    /// paints. Counted as well, a feedback loop (a probe field whose next
    /// rays read its last frame) never painted whole after one draw left
    /// out: each pass sampled the unfinished picture of the one before, and
    /// the window drawn from it was never grabbed (11-11).
    pub(crate) unfinished: bool,
}

/// What `consumer` samples in `texture` while repaint `repaint` (`Cx::repaint_id`) is built, in
/// one look over the passes. A target several passes of one recording write (a ping-pong:
/// one pass writes it, the next reads it, a third writes it again) holds, for a pass painted
/// after one of its writers in this repaint, that writer's picture: the writers still to paint
/// overwrite it only after the consumer read it, so they owe it nothing. Counted as owed, the
/// pass between the writers was dirty after every repaint and its chain never painted whole.
/// A consumer painted before every writer of the repaint reads the last picture painted
/// before it, owed a paint after each writer still to come, as before.
#[allow(dead_code)]
pub(crate) fn sampled_picture(
    passes: &crate::draw_pass::CxDrawPassPool,
    textures: &crate::texture::CxTexturePool,
    texture: crate::texture::TextureId,
    consumer: DrawPassId,
    repaint: u64,
) -> SampledPicture {
    let mut picture = SampledPicture::default();
    if !textures[texture].format.is_render() {
        return picture;
    }
    // Some(unfinished) once a writer painted in this repaint
    let mut fresh: Option<bool> = None;
    for producer in passes.id_iter() {
        let pass = &passes[producer];
        // A writer that painted in this repaint, before the consumer, holds the picture the
        // consumer reads: one still to paint overwrites the target after the consumer.
        let painted_now = repaint != 0 && pass.painted_repaint == repaint && !pass.paint_dirty;
        if producer == consumer || !(pass.paint_dirty || pass.incomplete || painted_now) {
            continue;
        }
        if !pass.color_textures.iter().any(|attachment| attachment.texture.texture_id() == texture) {
            continue;
        }
        if painted_now {
            fresh = Some(fresh.unwrap_or(false) | pass.incomplete);
        } else {
            // A producer the consumer feeds (its consumer, painted after it by construction) is a
            // feedback read: the consumer reads its last picture by design and owes it no paint.
            picture.to_paint |= pass.paint_dirty && !feeds(passes, consumer, producer);
            picture.unfinished |= if pass.paint_dirty { pass.left_out } else { pass.incomplete };
        }
    }
    match fresh {
        Some(unfinished) => SampledPicture { to_paint: false, unfinished },
        None => picture,
    }
}

/// Whether `pass` paints into `consumer` through its chain of parents: `consumer` samples its
/// output, so it paints after `pass`.
fn feeds(passes: &crate::draw_pass::CxDrawPassPool, pass: DrawPassId, consumer: DrawPassId) -> bool {
    let mut id = pass;
    // a cycle in stale parent links (recycled pass slots) ends the walk
    for _ in 0..passes.0.pool.len() {
        match passes[id].parent {
            CxDrawPassParent::DrawPass(parent) if parent == consumer => return true,
            CxDrawPassParent::DrawPass(parent) => id = parent,
            _ => return false,
        }
    }
    false
}

/// A drawing kept for a frame drawn again (`Cx::keep_unrepeated_recordings`):
/// the pass, the redraw its list was recorded in, and its `painted_serial`
/// when it was kept.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct KeptRecording {
    pub(crate) pass: DrawPassId,
    pub(crate) redraw: u64,
    pub(crate) painted: u64,
}

/// What [`Cx::frame_drawn_again`] took and what is kept.
#[derive(Default)]
pub(crate) struct RedrawKeep {
    pub(crate) taken: Vec<(DrawPassId, u64)>,
    pub(crate) kept: Vec<KeptRecording>,
    /// The redraws the last draw event's draw contexts took: after the first,
    /// up to the second.
    pub(crate) drawn: (u64, u64),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{draw_list::{DrawList, DrawListId}, draw_pass::DrawPass, event::{NextFrame, Trigger}};
    use std::{cell::Cell, rc::Rc};

    #[test]
    fn a_frame_for_some_widgets_alone_goes_to_them_and_one_they_miss_goes_to_all_next() {
        type Seen = Rc<std::cell::RefCell<Vec<(Option<Vec<u64>>, Vec<u64>)>>>;
        let seen: Seen = Default::default();
        let reach = Rc::new(Cell::new(0u64));
        let (log, reach_in) = (seen.clone(), reach.clone());
        let mut cx = Cx::new(Box::new(move |cx, event| {
            if let Event::NextFrame(ne) = event {
                let mut ids: Vec<u64> = ne.set.iter().map(|frame| frame.0).collect();
                ids.sort();
                log.borrow_mut().push((cx.next_frame_targets(ne).map(<[u64]>::to_vec), ids));
                if reach_in.get() != 0 {
                    cx.note_next_frame_reached(reach_in.get());
                }
            }
        }));
        let frame = |cx: &mut Cx| {
            seen.borrow_mut().clear();
            cx.call_next_frame_event(0.0);
            seen.borrow().clone()
        };

        let a = cx.new_next_frame_for(7);
        assert!(cx.has_pending_next_frames() && cx.next_frame_is_pending(a), "a targeted request wakes the loop");
        reach.set(7);
        assert_eq!(frame(&mut cx), [(Some(vec![7]), vec![a.0])], "it goes to its target alone");
        assert!(!cx.has_pending_next_frames(), "reached, it is done");

        let b = cx.new_next_frame_for(9);
        reach.set(0);
        assert_eq!(frame(&mut cx), [(Some(vec![9]), vec![b.0])]);
        assert!(cx.next_frame_is_pending(b), "missed, it is asked for again");
        assert_eq!(frame(&mut cx), [(None, vec![b.0])], "and goes to every widget");

        let app = cx.new_next_frame_app();
        assert_eq!(frame(&mut cx), [(Some(vec![]), vec![app.0])], "a frame for the app alone has no widget to reach");
        assert!(!cx.has_pending_next_frames());

        let all = cx.new_next_frame();
        let c = cx.new_next_frame_for(9);
        assert_eq!(frame(&mut cx), [(None, vec![all.0, c.0])], "with a frame for every widget pending, all go out together");
        assert!(!cx.has_pending_next_frames());

        let event = Event::NextFrame(NextFrameEvent { set: [c].into_iter().collect(), time: 0.0, frame: 1 });
        cx.call_event_handler(&event);
        assert_eq!(seen.borrow().last(), Some(&(None, vec![c.0])), "a frame event not sent by the route goes everywhere");
    }

    /// Each dispatch sends what was asked for since the last one alone, collected in the buffer
    /// of the dispatch before.
    #[test]
    fn next_frames_and_triggers_reuse_their_buffers() {
        let seen: Rc<std::cell::RefCell<Vec<u64>>> = Default::default();
        let log = seen.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| match event {
            Event::NextFrame(ne) => {
                log.borrow_mut().extend(ne.set.iter().map(|frame| frame.0));
                cx.new_next_frame();
            }
            Event::Trigger(te) => log.borrow_mut().extend(te.triggers.values().flatten().map(|trigger| trigger.id.0)),
            _ => {}
        }));
        let mut asked = cx.new_next_frame();
        for _ in 0..4 {
            cx.call_next_frame_event(0.0);
            assert_eq!(std::mem::take(&mut *seen.borrow_mut()), [asked.0]);
            asked = NextFrame(asked.0 + 1);
            assert!(cx.next_frame_is_pending(asked), "asked for during the dispatch");
            assert!(cx.spare_next_frames.is_empty() && cx.spare_next_frames.capacity() > 0);
        }
        for _ in 0..5000 {
            cx.new_next_frame();
        }
        for _ in 0..3 {
            cx.call_next_frame_event(0.0);
        }
        assert!(cx.new_next_frames.capacity() <= 64 && cx.spare_next_frames.capacity() <= 64, "a burst's buffer is let go");

        seen.borrow_mut().clear();
        for id in 1..4 {
            cx.send_trigger(Area::Empty, Trigger { id: LiveId(id), from: Area::Empty });
            cx.handle_triggers();
            assert_eq!(std::mem::take(&mut *seen.borrow_mut()), [id]);
            assert!(cx.triggers.is_empty() && cx.spare_triggers.is_empty() && cx.spare_triggers.capacity() > 0);
        }
    }

    #[test]
    fn the_pointer_lock_follows_the_platform() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        assert!(!cx.is_mouse_pointer_locked());
        cx.call_event_handler(&Event::MousePointerLockChanged(true));
        assert!(cx.is_mouse_pointer_locked(), "the browser granted it");
        cx.call_event_handler(&Event::WindowLostFocus(crate::window::CxWindowPool::id_zero()));
        assert!(!cx.is_mouse_pointer_locked(), "a window that loses the focus loses the lock");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn hosted_child_sends_the_refusal_with_its_action_completion() {
        use crate::web_socket::TEST_ACTION_REPLIES;
        use makepad_a11y::{ActionRequest, ActionResult, Actions, Node, NodeId, Role};

        let mut cx = Cx::new(Box::new(|cx, event| {
            if let Event::A11yAction(action) = event {
                cx.refuse_injected_input("declined");
                cx.a11y.record_action(action.req, ActionResult::Handled);
            }
        }));
        let window = crate::window::CxWindowPool::id_zero();
        let pos = crate::makepad_math::dvec2(0.0, 0.0);
        cx.dispatch_studio_msg(StudioToApp::A11yState { consumers: makepad_a11y::consumer::HOST }, window, pos);
        cx.a11y.begin_frame();
        let root = cx.a11y.begin_node(1, None);
        cx.a11y.begin_window(window);
        cx.a11y.end_window();
        cx.a11y.end_node(root, Node { role: Role::Button, actions: Actions::PRESS, ..Default::default() }, Area::Empty);
        cx.a11y_finish_frame();

        TEST_ACTION_REPLIES.with(|sent| sent.replace(Some(Vec::new())));
        for (req, flags) in [(1, 0), (2, makepad_hal::input::MOD_INJECTED)] {
            let mut bytes = Vec::new();
            makepad_a11y::wire::encode_action(&ActionRequest {
                req, node: NodeId::widget(1), action: Actions::PRESS, arg: Default::default(),
            }, &mut bytes);
            cx.dispatch_studio_msg(StudioToApp::A11yAction { bytes, flags }, window, pos);
        }
        assert!(cx.hal_handle_platform_ops());
        let replies = TEST_ACTION_REPLIES.with(|sent| sent.take()).unwrap();
        assert!(matches!(replies.as_slice(), [
            AppToStudio::A11yActionDone { req: 1, result: local },
            AppToStudio::InputRefused { req: 2, reason },
            AppToStudio::A11yActionDone { req: 2, result: injected },
        ] if *local == ActionResult::Handled as u8 && reason == "declined" && *injected == *local), "{replies:?}");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn hosted_child_answers_each_type_after_dispatch() {
        use crate::web_socket::TEST_ACTION_REPLIES;

        let typed = Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = typed.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| {
            if let Event::TextInput(event) = event {
                assert!(cx.injected_by().is_some(), "hosted typing must be injected");
                seen.borrow_mut().push(event.input.clone());
                if event.input == "blocked" { cx.refuse_injected_input("declined"); }
            }
        }));
        let window = crate::window::CxWindowPool::id_zero();
        let pos = crate::makepad_math::dvec2(0.0, 0.0);
        cx.dispatch_studio_msg(StudioToApp::A11yState { consumers: makepad_a11y::consumer::HOST }, window, pos);
        TEST_ACTION_REPLIES.with(|sent| sent.replace(Some(Vec::new())));
        for (req, text) in [(1, "blocked"), (2, "accepted")] {
            cx.dispatch_studio_msg(StudioToApp::A11yType { req, text: text.into() }, window, pos);
        }
        assert!(cx.hal_handle_platform_ops());
        let replies = TEST_ACTION_REPLIES.with(|sent| sent.take()).unwrap();
        assert_eq!(typed.borrow().as_slice(), ["blocked", "accepted"]);
        assert!(matches!(replies.as_slice(), [
            AppToStudio::InputRefused { req: 1, reason },
            AppToStudio::A11yTypeDone { req: 1 },
            AppToStudio::A11yTypeDone { req: 2 },
        ] if reason == "declined"), "{replies:?}");
    }

    #[test]
    fn a_frame_capture_in_memory_gets_its_frame_or_why_not_and_a_cancelled_one_nothing() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        // Drained as a presenting pass drains it, then answered as the readback answers.
        let drain = |cx: &mut Cx, id: u64| cx.screenshot_requests.retain(|r| r.request_id != id);
        let shot = cx.capture_next_frame();
        assert!(shot.take().is_none(), "nothing before its frame");
        drain(&mut cx, shot.request_id());
        Cx::send_studio_screenshot_response(vec![shot.request_id()], 2, 2, b"png".to_vec());
        assert_eq!(shot.take(), Some(Ok(b"png".to_vec())), "the frame's PNG once it is delivered");
        assert!(shot.take().is_none(), "the PNG is taken once");

        let failed = cx.capture_next_frame();
        drain(&mut cx, failed.request_id());
        Cx::fail_frame_captures(&[failed.request_id()], "the window readback failed");
        assert_eq!(failed.take(), Some(Err("the window readback failed".into())), "why its frame could not be read back");

        // Cancelled after its frame was drained: the delivery still comes, and goes nowhere.
        let cancelled = cx.capture_next_frame();
        drain(&mut cx, cancelled.request_id());
        cx.cancel_frame_capture(cancelled.request_id());
        Cx::send_studio_screenshot_response(vec![cancelled.request_id()], 2, 2, b"png".to_vec());
        assert!(cancelled.take().is_none(), "a capture cancelled after its drain gets nothing");

        let queued = cx.capture_next_frame();
        cx.cancel_frame_capture(queued.request_id());
        assert!(!cx.screenshot_requests.iter().any(|r| r.request_id == queued.request_id()), "a queued capture's request is dropped");
    }

    #[test]
    fn a_pass_sampling_a_target_still_to_paint_is_incomplete() {
        use crate::draw_pass::DrawPassClearColor;
        use crate::makepad_math::vec4;
        use crate::texture::{Texture, TextureFormat, TextureSize};
        // A compositor's shape: two sibling passes, the consumer samples the
        // producer's target. The consumer is painted first among equals; if
        // the producer is still dirty then (not painted yet, or it left draws
        // out while a pipeline compiled), the consumer's sample is not final.
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let target = |cx: &mut Cx| {
            Texture::new_with_format(cx, TextureFormat::RenderBGRAu8 {
                size: TextureSize::Fixed { width: 4, height: 4 },
                initial: true,
            })
        };
        let consumer = DrawPass::new(&mut cx);
        let producer = DrawPass::new(&mut cx);
        let (consumer_target, producer_target) = (target(&mut cx), target(&mut cx));
        consumer.add_color_texture(&mut cx, &consumer_target, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
        producer.add_color_texture(&mut cx, &producer_target, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
        let (c, p) = (consumer.draw_pass_id(), producer.draw_pass_id());
        let sampled = producer_target.texture_id();

        cx.passes[p].paint_dirty = true;
        assert!(samples_incomplete_target(&cx.passes, &cx.textures, sampled, c, cx.repaint_id));
        // painted: the sample is final
        cx.passes[p].paint_dirty = false;
        assert!(!samples_incomplete_target(&cx.passes, &cx.textures, sampled, c, cx.repaint_id));
        // a pass reading its own target (ping-pong) is not waiting on itself
        cx.passes[c].paint_dirty = true;
        assert!(!samples_incomplete_target(&cx.passes, &cx.textures, consumer_target.texture_id(), c, cx.repaint_id));
        // only render targets have a producer
        let image = Texture::new_with_format(&mut cx, TextureFormat::VecBGRAu8_32 {
            width: 1, height: 1, data: Some(vec![0]), updated: crate::texture::TextureUpdated::Full,
        });
        assert!(!samples_incomplete_target(&cx.passes, &cx.textures, image.texture_id(), c, cx.repaint_id));
    }

    #[test]
    fn a_pass_sampling_an_unfinished_picture_is_not_whole() {
        use crate::draw_pass::DrawPassClearColor;
        use crate::makepad_math::vec4;
        use crate::texture::{Texture, TextureFormat, TextureSize};
        // The producer painted with a draw left out (or kept an older
        // picture) while its pipeline compiled: what it shows is not what it
        // recorded, dirty or not.
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let consumer = DrawPass::new(&mut cx);
        let producer = DrawPass::new(&mut cx);
        let target = Texture::new_with_format(&mut cx, TextureFormat::RenderBGRAu8 {
            size: TextureSize::Fixed { width: 4, height: 4 },
            initial: true,
        });
        producer.add_color_texture(&mut cx, &target, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
        let (c, p) = (consumer.draw_pass_id(), producer.draw_pass_id());
        let sampled = |cx: &Cx, by| sampled_picture(&cx.passes, &cx.textures, target.texture_id(), by, cx.repaint_id);
        let picture = |to_paint, unfinished| SampledPicture { to_paint, unfinished };
        cx.passes[p].hold_picture();
        assert_eq!(sampled(&cx, c), picture(false, true));
        assert!(!samples_incomplete_target(&cx.passes, &cx.textures, target.texture_id(), c, cx.repaint_id), "nothing to repaint for it");
        assert_eq!(sampled(&cx, p), picture(false, false), "not waiting on itself");
        // dirty as well (to paint after the consumer, or held for a queued
        // shader): the consumer paints again and is not whole either
        cx.passes[p].paint_dirty = true;
        assert_eq!(sampled(&cx, c), picture(true, true));
        // painted whole: the sample is final
        cx.passes[p].painted(true, true, 3);
        cx.passes[p].paint_dirty = false;
        assert_eq!(sampled(&cx, c), picture(false, false));
        // withdrawn after a partial paint: nothing draws from it until it records again
        cx.passes[p].painted(false, false, 4);
        assert_eq!(sampled(&cx, c), picture(false, true));
        producer.withdraw(&mut cx);
        assert_eq!(sampled(&cx, c), picture(false, false));
        // orphaned (nothing attaches it any more): its picture is final as it stands
        let list = DrawList::new(&mut cx);
        let recording_gen = cx.next_uniform_gen();
        let uniforms_gen = cx.next_uniform_gen();
        cx.draw_lists[list.id()].clear_draw_items(1, recording_gen, uniforms_gen);
        cx.attach_child_pass(p, c, Some(list.id()));
        cx.passes[p].painted(false, false, 5);
        let recording_gen = cx.next_uniform_gen();
        let uniforms_gen = cx.next_uniform_gen();
        cx.draw_lists[list.id()].clear_draw_items(2, recording_gen, uniforms_gen);
        cx.compute_pass_repaint_order(&mut Vec::new(), 0.0, 0.0);
        assert_eq!(sampled(&cx, c), picture(false, false));
    }

    /// A feedback loop (a probe field whose next rays read its last frame: relight reads the
    /// field, the field is drawn from relight's output) paints whole the frame after its last
    /// draw left out; a pass that keeps leaving its own draw out stays unfinished. Counted as
    /// the producer's whole paint, the one draw left out at its start latched the loop: each
    /// pass sampled the unfinished picture of the one before, and the window drawn from it was
    /// never grabbed (probe GI, 11-11).
    #[test]
    fn a_feedback_loop_paints_whole_once_no_draw_is_left_out() {
        use crate::draw_pass::DrawPassClearColor;
        use crate::makepad_math::vec4;
        use crate::texture::{Texture, TextureFormat, TextureSize};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let target = |cx: &mut Cx| Texture::new_with_format(cx, TextureFormat::RenderBGRAu8 {
            size: TextureSize::Fixed { width: 4, height: 4 },
            initial: true,
        });
        let (pass_a, pass_b) = (DrawPass::new(&mut cx), DrawPass::new(&mut cx));
        let (ta, tb) = (target(&mut cx), target(&mut cx));
        pass_a.add_color_texture(&mut cx, &ta, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
        pass_b.add_color_texture(&mut cx, &tb, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
        let (a, b) = (pass_a.draw_pass_id(), pass_b.draw_pass_id());
        // one frame: `a` reads the picture `b` painted last, then `b` paints from `a`'s; each is
        // whole when it drew all its draws (`drew`) from whole pictures, as the frame build judges
        let frame = |cx: &mut Cx, n: u64, drew: [bool; 2]| {
            cx.passes[a].paint_dirty = true;
            cx.passes[b].paint_dirty = true;
            for (i, (pass, reads)) in [(a, tb.texture_id()), (b, ta.texture_id())].into_iter().enumerate() {
                let picture = sampled_picture(&cx.passes, &cx.textures, reads, pass, n);
                cx.passes[pass].painted(drew[i] && !picture.unfinished, drew[i], n);
                cx.passes[pass].paint_dirty = false;
            }
            (cx.passes[a].incomplete, cx.passes[b].incomplete)
        };
        assert_eq!(frame(&mut cx, 1, [false, true]), (true, true), "frame 0: a draw of `a` left out, and `b` drew from it");
        assert_eq!(frame(&mut cx, 2, [true, true]), (false, false), "frame 1: nothing left out, the loop is whole");
        assert_eq!(cx.passes[b].painted_serial, 2, "and its paint counts");
        for n in 3..6 {
            assert_eq!(frame(&mut cx, n, [false, true]), (true, true), "frame {n}: `a` leaves its own draw out again");
        }
        // `b` still to paint is owed a paint by an unrelated reader of its picture, not by one
        // that paints into it (`a` under `b`: `b` samples it, so `a` paints first and reads
        // `b`'s last picture by design). Counted, a loop that stood still dirtied itself at
        // every paint and repainted every pass it feeds each frame (fast GI under a held
        // scene, 11-22).
        cx.passes[b].paint_dirty = true;
        let unrelated = sampled_picture(&cx.passes, &cx.textures, tb.texture_id(), a, 6);
        assert!(unrelated.to_paint, "an unrelated reader is owed `b`'s paint");
        cx.passes[a].parent = CxDrawPassParent::DrawPass(b);
        let feedback = sampled_picture(&cx.passes, &cx.textures, tb.texture_id(), a, 6);
        assert!(!feedback.to_paint, "a feedback read is owed nothing");
        assert_eq!(feedback.unfinished, unrelated.unfinished, "and sees the same picture of `b`");
    }

    /// A window owns every pass of a post chain, however long; a cycle has no owner.
    #[test]
    fn a_long_chain_of_passes_belongs_to_its_window() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let window = crate::window::WindowHandle::new(&mut cx);
        let passes: Vec<_> = (0..100).map(|_| DrawPass::new(&mut cx)).collect();
        let ids: Vec<_> = passes.iter().map(|p| p.draw_pass_id()).collect();
        for pair in ids.windows(2) { cx.passes[pair[0]].parent = CxDrawPassParent::DrawPass(pair[1]); }
        cx.passes[ids[99]].parent = CxDrawPassParent::Window(window.window_id());
        assert_eq!(cx.get_pass_window_id(ids[0]), Some(window.window_id()));
        cx.passes[ids[99]].parent = CxDrawPassParent::DrawPass(ids[0]);
        assert_eq!(cx.get_pass_window_id(ids[0]), None);
    }

    /// A target two passes of one recording write: `a` writes `t`, `b` reads it into `u`, `c`
    /// writes `t` again from `u` (a denoiser's wavelet passes, two targets for four passes). `b`
    /// reads the picture `a` painted in the same repaint; `c`, still to paint then, owes it
    /// nothing. Counted as owed, `b` stayed dirty after every repaint, the chain never painted
    /// whole, and whatever waited on its whole paint (the next step's recording) never came.
    #[test]
    fn a_target_two_passes_write_paints_whole_in_one_repaint() {
        use crate::draw_pass::DrawPassClearColor;
        use crate::makepad_math::vec4;
        use crate::texture::{Texture, TextureFormat, TextureId, TextureSize};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let target = |cx: &mut Cx| Texture::new_with_format(cx, TextureFormat::RenderBGRAu8 {
            size: TextureSize::Fixed { width: 4, height: 4 },
            initial: true,
        });
        let (pass_a, pass_b, pass_c) = (DrawPass::new(&mut cx), DrawPass::new(&mut cx), DrawPass::new(&mut cx));
        let (t, u) = (target(&mut cx), target(&mut cx));
        let clear = DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0));
        pass_a.add_color_texture(&mut cx, &t, clear.clone());
        pass_b.add_color_texture(&mut cx, &u, clear.clone());
        pass_c.add_color_texture(&mut cx, &t, clear);
        let (a, b, c) = (pass_a.draw_pass_id(), pass_b.draw_pass_id(), pass_c.draw_pass_id());
        // One repaint in the frame build's order: a pass's dirty flag clears as it paints, its
        // read is judged as a draw call's is, a read owed a paint leaves it dirty again.
        let repaint = |cx: &mut Cx, n: u64, order: &[(DrawPassId, Option<TextureId>)]| {
            for &(pass, reads) in order {
                cx.passes[pass].paint_dirty = false;
                let picture = reads.map_or(SampledPicture::default(), |reads| sampled_picture(&cx.passes, &cx.textures, reads, pass, n));
                cx.passes[pass].paint_dirty |= picture.to_paint;
                cx.passes[pass].painted(!picture.unfinished, true, n);
            }
        };
        let chain = [(a, None), (b, Some(t.texture_id())), (c, Some(u.texture_id()))];
        for n in 1..3 {
            for pass in [a, b, c] {
                cx.passes[pass].paint_dirty = true;
            }
            repaint(&mut cx, n, &chain);
            assert_eq!([a, b, c].map(|pass| cx.passes[pass].paint_dirty), [false; 3], "repaint {n}: no pass is owed another paint");
            assert_eq!([a, b, c].map(|pass| cx.passes[pass].painted_serial), [n; 3], "repaint {n}: the chain painted whole");
        }
        // `a` left a draw out (a pipeline compiling): `b` read its unfinished picture
        cx.passes[a].paint_dirty = true;
        cx.passes[b].paint_dirty = true;
        cx.passes[a].painted(false, false, 3);
        cx.passes[a].paint_dirty = false;
        let picture = sampled_picture(&cx.passes, &cx.textures, t.texture_id(), b, 3);
        assert_eq!(picture, SampledPicture { to_paint: false, unfinished: true }, "the reader of an unfinished picture is not whole");
    }

    #[test]
    fn only_a_producer_with_a_draw_list_can_paint_a_given_back_target() {
        use crate::draw_pass::DrawPassClearColor;
        use crate::makepad_math::vec4;
        use crate::texture::{Texture, TextureFormat, TextureSize};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let consumer = DrawPass::new(&mut cx);
        let (producer, _list) = pass_with_current_list(&mut cx);
        let target = Texture::new_with_format(&mut cx, TextureFormat::RenderBGRAu8 {
            size: TextureSize::Fixed { width: 4, height: 4 },
            initial: true,
        });
        producer.add_color_texture(&mut cx, &target, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
        let (c, p) = (consumer.draw_pass_id(), producer.draw_pass_id());
        assert_eq!(cx.producers_that_paint(target.texture_id(), c), vec![p]);
        assert!(cx.producers_that_paint(target.texture_id(), p).is_empty(), "not its own producer");
        // orphaned (its attaching list recorded again without it): it does
        // not paint either, unless it is kept
        let host = DrawList::new(&mut cx);
        let record = |cx: &mut Cx, redraw: u64| {
            let recording_gen = cx.next_uniform_gen();
            let uniforms_gen = cx.next_uniform_gen();
            cx.draw_lists[host.id()].clear_draw_items(redraw, recording_gen, uniforms_gen);
        };
        record(&mut cx, 5);
        cx.attach_child_pass(p, c, Some(host.id()));
        assert_eq!(cx.producers_that_paint(target.texture_id(), c), vec![p]);
        record(&mut cx, 6);
        assert!(cx.producers_that_paint(target.texture_id(), c).is_empty());
        cx.passes[p].kept_recording = true;
        assert_eq!(cx.producers_that_paint(target.texture_id(), c), vec![p]);
        cx.passes[p].kept_recording = false;
        // withdrawn (its attachments stay): it cannot paint, so nothing is owed
        producer.withdraw(&mut cx);
        assert!(cx.producers_that_paint(target.texture_id(), c).is_empty());
    }

    #[test]
    fn a_paint_moves_painted_serial_only_when_whole() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let pass = DrawPass::new(&mut cx);
        let p = pass.draw_pass_id();
        // a draw left out: the serial stays, the picture is unfinished
        cx.passes[p].painted(false, false, 7);
        assert_eq!(cx.passes[p].painted_serial, 0);
        assert!(cx.passes[p].incomplete);
        // whole: the serial moves and the picture is final
        cx.passes[p].painted(true, true, 8);
        assert_eq!(cx.passes[p].painted_serial, 8);
        assert!(!cx.passes[p].incomplete);
        // kept its older picture for a compiling pipeline: nothing to paint
        // until the answer, and unfinished for whoever samples it
        cx.passes[p].paint_dirty = true;
        cx.passes[p].hold_picture();
        assert!(!cx.passes[p].paint_dirty);
        assert!(cx.passes[p].incomplete);
        assert_eq!(cx.passes[p].painted_serial, 8);
    }

    #[test]
    fn incomplete_pass_paint_waits_for_shader_completion_then_lands_whole_paint() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (child, parent, cached) = (DrawPass::new(&mut cx), DrawPass::new(&mut cx), DrawPass::new(&mut cx));
        let (c, p, k) = (child.draw_pass_id(), parent.draw_pass_id(), cached.draw_pass_id());
        let lists = [DrawList::new(&mut cx), DrawList::new(&mut cx), DrawList::new(&mut cx)];
        for (pass, list) in [c, p, k].into_iter().zip(&lists) {
            cx.passes[pass].main_draw_list_id = Some(list.id());
            cx.passes[pass].paint_dirty = false;
        }
        cx.passes[c].parent = CxDrawPassParent::DrawPass(p);
        let target = paint_test_target(&mut cx, &child);
        let id = target.texture_id();
        cx.textures[id].alloc_render(1, 1);
        let sampled = |cx: &Cx| sampled_picture(&cx.passes, &cx.textures, id, p, cx.repaint_id);
        let serials = cx.textures.1.serials.clone();

        cx.repaint_id = 1;
        let cached_frame = serials.submit();
        cx.finish_pass_paint(k, PassPaintOutcome::default(), cached_frame);
        serials.complete(cached_frame);

        cx.repaint_id = 2;
        let mut outcome = PassPaintOutcome::default();
        outcome.left_out();
        cx.finish_pass_paint(c, outcome, serials.submit());
        let picture = sampled(&cx);
        assert!(picture.unfinished);
        let mut outcome = PassPaintOutcome::default();
        outcome.sampled(picture, cx.textures[id].alloc.is_some());
        assert!(!outcome.whole && outcome.drew_all);
        let partial_parent = serials.submit();
        cx.finish_pass_paint(p, outcome, partial_parent);
        serials.complete(partial_parent);
        assert!(!c.painted_whole_once_since(&cx, 2) && !p.painted_whole_once_since(&cx, 2));
        assert!(cx.passes[c].incomplete && cx.passes[c].left_out);
        assert!(cx.passes[p].incomplete && !cx.passes[p].left_out);
        assert_eq!(cx.repaint_incomplete_passes(), 2);
        assert!(cx.passes[c].paint_dirty && cx.passes[p].paint_dirty);
        assert!(!cx.passes[k].incomplete && !cx.passes[k].paint_dirty);
        assert!(k.holds_whole_paint_since(&cx, 1, cached_frame));

        cx.repaint_id = 3;
        cx.passes[c].paint_dirty = false;
        let whole_child = serials.submit();
        cx.finish_pass_paint(c, PassPaintOutcome::default(), whole_child);
        cx.passes[p].paint_dirty = false;
        let picture = sampled(&cx);
        assert!(!picture.unfinished && !picture.to_paint);
        let mut outcome = PassPaintOutcome::default();
        outcome.sampled(picture, cx.textures[id].alloc.is_some());
        let whole_parent = serials.submit();
        cx.finish_pass_paint(p, outcome, whole_parent);

        assert!(!c.painted_whole_once_since(&cx, 2), "submission alone cannot publish the picture");
        serials.complete(whole_child);
        assert!(c.painted_whole_once_since(&cx, 2));
        assert!(!cx.passes[c].incomplete && !cx.passes[c].left_out);
        assert!(!p.painted_whole_once_since(&cx, 2), "the parent waits for its own submission");
        serials.complete(whole_parent);
        assert!(p.painted_whole_once_since(&cx, 2) && c.holds_whole_paint_since(&cx, 2, whole_child));
        assert_eq!(cx.repaint_incomplete_passes(), 0);
    }

    fn paint_test_target(cx: &mut Cx, pass: &DrawPass) -> crate::texture::Texture {
        use crate::draw_pass::DrawPassClearColor;
        use crate::texture::{Texture, TextureFormat, TextureSize};
        let target = Texture::new_with_format(cx, TextureFormat::RenderBGRAu8 {
            size: TextureSize::Fixed { width: 1, height: 1 }, initial: true,
        });
        pass.add_color_texture(cx, &target, DrawPassClearColor::ClearWith(Default::default()));
        target
    }

    #[test]
    fn sampled_unallocated_target_still_to_paint_is_not_whole_until_producer_paints() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (producer, consumer) = (DrawPass::new(&mut cx), DrawPass::new(&mut cx));
        let (p, c) = (producer.draw_pass_id(), consumer.draw_pass_id());
        let target = paint_test_target(&mut cx, &producer);
        let id = target.texture_id();
        let serials = cx.textures.1.serials.clone();
        cx.repaint_id = 1;
        cx.passes[p].paint_dirty = true;
        let picture = sampled_picture(&cx.passes, &cx.textures, id, c, cx.repaint_id);
        assert!(picture.to_paint && !picture.unfinished && cx.textures[id].alloc.is_none());
        let mut outcome = PassPaintOutcome::default();
        outcome.sampled(picture, cx.textures[id].alloc.is_some());
        assert!(!outcome.whole && outcome.drew_all);
        cx.finish_pass_paint(c, outcome, serials.submit());
        assert_eq!(cx.passes[c].painted_serial, 0);
        assert_eq!(cx.passes[c].whole_paints, [(0, 0); 4]);

        cx.repaint_id = 2;
        cx.passes[p].paint_dirty = false;
        cx.textures[id].alloc_render(1, 1);
        cx.finish_pass_paint(p, PassPaintOutcome::default(), serials.submit());
        let picture = sampled_picture(&cx.passes, &cx.textures, id, c, cx.repaint_id);
        let mut outcome = PassPaintOutcome::default();
        outcome.sampled(picture, cx.textures[id].alloc.is_some());
        let frame = serials.submit();
        cx.finish_pass_paint(c, outcome, frame);
        serials.complete(frame);
        assert!(c.painted_whole_once_since(&cx, 1), "the new sample lands after its producer paints");
    }

    #[test]
    fn failed_shader_compile_terminates_incomplete_state_in_one_repaint() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let pass = DrawPass::new(&mut cx);
        let p = pass.draw_pass_id();
        let list = DrawList::new(&mut cx);
        cx.passes[p].main_draw_list_id = Some(list.id());
        let serials = cx.textures.1.serials.clone();
        cx.repaint_id = 1;
        let mut pending = PassPaintOutcome::default();
        pending.left_out();
        cx.finish_pass_paint(p, pending, serials.submit());
        assert_eq!(cx.repaint_incomplete_passes(), 1);
        assert!(cx.passes[p].paint_dirty);

        // The failed program left the compile queue. Its draw is skipped permanently.
        cx.repaint_id = 2;
        cx.passes[p].paint_dirty = false;
        cx.finish_pass_paint(p, PassPaintOutcome::default(), serials.submit());
        assert!(!cx.passes[p].incomplete && !cx.passes[p].left_out);
        assert_eq!(cx.repaint_incomplete_passes(), 0);
        assert!(!cx.passes[p].paint_dirty);
    }

    #[test]
    fn a_recording_painted_again_every_frame_lands_with_its_first_whole_paint() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let pass = DrawPass::new(&mut cx);
        let p = pass.draw_pass_id();
        let serials = cx.textures.1.serials.clone();
        // a whole paint goes to the GPU, and every pass is marked to paint again next frame
        let paint = |cx: &mut Cx, repaint: u64| {
            let frame = serials.submit();
            let before = cx.passes[p].painted_serial;
            cx.passes[p].painted(true, true, repaint);
            cx.passes[p].painted_whole_in(frame, before);
            cx.passes[p].paint_dirty = true;
            frame
        };
        // recorded at repaint 5, painted again every frame, the GPU a frame behind
        let mut on_gpu = paint(&mut cx, 5);
        assert!(!pass.painted_whole_once_since(&cx, 5), "its first paint is still on the GPU");
        for repaint in 6..12 {
            let frame = paint(&mut cx, repaint);
            serials.complete(on_gpu);
            on_gpu = frame;
            assert!(pass.painted_whole_once_since(&cx, 5), "a whole paint of it completed (repaint {repaint})");
        }
        assert!(!pass.painted_whole_once_since(&cx, 12), "a later recording waits for a paint of its own");
        // a frame the backend completed with draws left out takes its paint back
        let frame = paint(&mut cx, 12);
        cx.passes[p].frame_left_out(frame);
        serials.complete(frame);
        assert!(!pass.painted_whole_once_since(&cx, 12), "a paint with draws left out does not land it");
        let frame = paint(&mut cx, 13);
        serials.complete(frame);
        assert!(pass.painted_whole_once_since(&cx, 12), "the next whole paint does");
    }

    #[test]
    fn a_drawing_is_one_draw_event_however_many_draw_contexts_it_makes() {
        let mut cx = Cx::new(Box::new(|cx, event| {
            if let Event::Draw(_) = event {
                // a main window's draw context, then a second window's
                cx.begin_draw_context();
                cx.begin_draw_context();
            }
        }));
        let first = cx.drawing_id();
        cx.call_draw_event(0.0);
        assert_eq!(cx.drawing_id(), first + 1);
        assert_eq!(cx.redraw_id, cx.drawing_start + 2, "both draw contexts belong to it");
        // a draw context made outside a draw event (an offscreen bake) is a drawing of its own
        cx.begin_draw_context();
        assert_eq!(cx.drawing_id(), first + 2);
        cx.begin_draw_context();
        assert_eq!(cx.drawing_id(), first + 3);
    }

    type Draw = Rc<std::cell::RefCell<Box<dyn FnMut(&mut Cx, &DrawEvent)>>>;

    /// A Cx whose draw event runs `draw` (set per frame) in one draw context.
    fn drawing_cx() -> (Cx, Draw) {
        let draw: Draw = Rc::new(std::cell::RefCell::new(Box::new(|_, _| {})));
        let d = draw.clone();
        let cx = Cx::new(Box::new(move |cx, event| {
            if let Event::Draw(de) = event {
                cx.begin_draw_context();
                (d.borrow_mut())(cx, de);
            }
        }));
        (cx, draw)
    }

    /// `list` records as a draw context records it (`DrawList2d::begin_maybe` redrawing).
    fn record_list(cx: &mut Cx, list: DrawListId) {
        let (recording_gen, uniforms_gen) = (cx.next_uniform_gen(), cx.next_uniform_gen());
        let redraw = cx.redraw_id;
        cx.draw_lists[list].clear_draw_items(redraw, recording_gen, uniforms_gen);
    }

    #[test]
    fn a_list_marked_while_hidden_records_when_reached() {
        let (mut cx, _) = drawing_cx();
        let (pass, window) = pass_with_current_list(&mut cx);
        let [kept, page, inner] = std::array::from_fn(|_| DrawList::new(&mut cx));
        let inner_id = inner.id();
        for list in [&window, &kept, &page, &inner] {
            cx.draw_lists[list.id()].draw_pass_id = Some(pass.draw_pass_id());
        }
        for (parent, child) in [(&window, &kept), (&kept, &page), (&page, &inner)] {
            cx.draw_lists[child.id()].codeflow_parent_id = Some(parent.id());
            cx.draw_lists[parent.id()].append_sub_list(1, child.id());
        }
        record_list(&mut cx, kept.id()); // The page is now detached.
        cx.record_list_when_reached(inner_id);
        assert!(!cx.new_draw_event.will_redraw(), "the mark asks for no frame");
        assert!(cx.draw_lists[inner_id].record_when_reached, "the requested list is marked");
        assert!(cx.draw_lists[page.id()].record_when_reached, "its detached page is marked");
        assert!(!cx.draw_lists[kept.id()].record_when_reached, "the attached parent is left alone");
        assert!(!cx.draw_lists[window.id()].record_when_reached, "the window is left alone");

        cx.call_draw_event(0.0);
        cx.call_draw_event(0.0);
        let event = DrawEvent::default();
        assert!(event.draw_list_will_redraw(&cx, inner_id), "the inner list still needs to record");
        assert!(event.draw_list_will_redraw(&cx, page.id()), "the page still needs to record");
        assert!(!event.draw_list_will_redraw(&cx, kept.id()), "the attached parent can be kept");
        record_list(&mut cx, page.id());
        assert!(!event.draw_list_will_redraw(&cx, page.id()), "recording the page clears its mark");
        assert!(event.draw_list_will_redraw(&cx, inner_id), "recording the page leaves the inner mark");

        let other_pass = DrawPass::new(&mut cx);
        cx.draw_lists[inner_id].draw_pass_id = Some(other_pass.draw_pass_id());
        cx.record_list_when_reached(inner_id);
        assert!(!cx.draw_lists[page.id()].record_when_reached, "the detached ancestor in another pass is left alone");

        drop(inner);
        let reused = DrawList::new(&mut cx);
        assert_eq!(reused.id().index(), inner_id.index(), "the marked slot was reused");
        cx.record_list_when_reached(inner_id);
        assert!(!event.draw_list_will_redraw(&cx, reused.id()), "the new owner starts unmarked and ignores the old id");
    }

    #[test]
    fn a_subtree_redraw_reaches_every_retained_ancestor() {
        let (mut cx, draw) = drawing_cx();
        let lists = std::array::from_fn::<_, 4, _>(|_| DrawList::new(&mut cx));
        let [parent, child, grandchild, sibling] = lists.each_ref().map(|list| list.id());
        cx.draw_lists[child].codeflow_parent_id = Some(parent);
        cx.draw_lists[grandchild].codeflow_parent_id = Some(child);
        cx.draw_lists[sibling].codeflow_parent_id = Some(parent);
        for (with_children, during_draw) in [(false, false), (true, false), (true, true)] {
            let request = move |cx: &mut Cx| {
                if with_children { cx.redraw_list_and_children(grandchild); } else { cx.redraw_list(grandchild); }
            };
            if !during_draw { request(&mut cx); }
            *draw.borrow_mut() = Box::new(move |cx, de| {
                if during_draw { request(cx); }
                let affected = [parent, child, grandchild, sibling].map(|list| de.draw_list_will_redraw(cx, list));
                assert_eq!(affected, [true, true, true, false], "with_children={with_children}, during_draw={during_draw}");
                record_list(cx, grandchild);
            });
            cx.call_draw_event(0.);
        }
    }

    #[test]
    fn a_redraw_in_the_draw_records_a_list_not_recorded_yet_in_it_and_a_recorded_one_next_frame() {
        let (mut cx, draw) = drawing_cx();
        let lists = [DrawList::new(&mut cx), DrawList::new(&mut cx), DrawList::new(&mut cx)];
        let [first, panel, row] = [lists[0].id(), lists[1].id(), lists[2].id()];
        cx.draw_lists[row].codeflow_parent_id = Some(panel);
        let seen = Rc::new(Cell::new(None));
        let s = seen.clone();
        *draw.borrow_mut() = Box::new(move |cx, de| {
            record_list(cx, first);
            // a pull-model panel sees its row change before the walk reaches them, and the
            // list already recorded changes too
            cx.redraw_list(row);
            cx.redraw_list(first);
            s.set(Some((de.draw_list_will_redraw(cx, row), de.draw_list_will_redraw(cx, panel), de.draw_list_will_redraw(cx, first))));
            record_list(cx, panel);
            record_list(cx, row);
        });
        let start = cx.frame_requests();
        cx.call_draw_event(0.0);
        assert_eq!(seen.get(), Some((true, true, false)), "the row and the panel around it record in this frame, the first list not again");
        assert_eq!(cx.new_draw_event.draw_lists, vec![first], "the first list records in the next frame");
        assert_eq!(cx.frame_requests(), start + 1, "and asks for it");
        // a frame that asks for nothing asks for no frame after it
        *draw.borrow_mut() = Box::new(move |cx, _| {
            for list in [first, panel, row] {
                record_list(cx, list);
            }
        });
        cx.call_draw_event(0.0);
        assert!(cx.new_draw_event.draw_lists.is_empty());
        assert_eq!(cx.frame_requests(), start + 1);
    }

    #[test]
    fn a_redraw_in_the_draw_of_a_list_it_never_reaches_records_in_the_next_frame() {
        let (mut cx, draw) = drawing_cx();
        let lists = [DrawList::new(&mut cx), DrawList::new(&mut cx)];
        let [shown, kept] = [lists[0].id(), lists[1].id()];
        // `kept` sits inside a list this frame reuses: the walk never comes to it
        *draw.borrow_mut() = Box::new(move |cx, _| {
            record_list(cx, shown);
            cx.redraw_list(kept);
        });
        let start = cx.frame_requests();
        cx.call_draw_event(0.0);
        assert_eq!(cx.new_draw_event.draw_lists, vec![kept]);
        assert_eq!(cx.frame_requests(), start + 1);
        *draw.borrow_mut() = Box::new(move |cx, de| {
            assert!(de.draw_list_will_redraw(cx, kept));
            record_list(cx, kept);
        });
        cx.call_draw_event(0.0);
        assert!(cx.new_draw_event.draw_lists.is_empty());
        assert_eq!(cx.frame_requests(), start + 1);
    }

    #[test]
    fn a_draw_that_redraws_its_own_list_does_not_spin() {
        let (mut cx, draw) = drawing_cx();
        let list = DrawList::new(&mut cx);
        let id = list.id();
        let start = cx.frame_requests();
        // before its turn, every frame (a widget that redraws on what it reads as it draws):
        // spent by the frame itself, no frame after it
        *draw.borrow_mut() = Box::new(move |cx, de| {
            cx.redraw_list(id);
            assert!(de.draw_list_will_redraw(cx, id));
            record_list(cx, id);
        });
        for _ in 0..3 {
            cx.call_draw_event(0.0);
            assert!(cx.new_draw_event.draw_lists.is_empty());
            assert_eq!(cx.frame_requests(), start);
        }
        // while it records: not recorded twice in the frame, once more in the next
        *draw.borrow_mut() = Box::new(move |cx, de| {
            record_list(cx, id);
            cx.redraw_list(id);
            assert!(!de.draw_list_will_redraw(cx, id));
        });
        cx.call_draw_event(0.0);
        assert_eq!(cx.new_draw_event.draw_lists, vec![id]);
        assert_eq!(cx.frame_requests(), start + 1);
    }

    /// The scripted drawing of the redraw tests: a main window's draw context
    /// records the UI, then a second window's (an output window) records a
    /// host list that attaches a history pass every drawing and a ring's
    /// tile write when a tile is due. `tile_in_first_context` records the
    /// tile under the first context instead.
    struct RedrawScript {
        ui: DrawListId,
        host_list: DrawListId,
        host: DrawPassId,
        ring: (DrawPassId, DrawListId),
        history: (DrawPassId, DrawListId),
        newer: Option<(DrawPassId, DrawListId)>,
        tile_due: bool,
        tile_in_first_context: bool,
    }

    fn scripted_cx() -> (Cx, Rc<std::cell::RefCell<Option<RedrawScript>>>) {
        let script: Rc<std::cell::RefCell<Option<RedrawScript>>> = Rc::new(std::cell::RefCell::new(None));
        let s = script.clone();
        let cx = Cx::new(Box::new(move |cx, event| {
            if !matches!(event, Event::Draw(_)) {
                return;
            }
            let s = s.borrow();
            let Some(s) = s.as_ref() else { return };
            let record = |cx: &mut Cx, list: DrawListId| {
                let recording_gen = cx.next_uniform_gen();
                let uniforms_gen = cx.next_uniform_gen();
                let redraw = cx.redraw_id;
                cx.draw_lists[list].clear_draw_items(redraw, recording_gen, uniforms_gen);
            };
            let tile = |cx: &mut Cx| {
                record(cx, s.ring.1);
                cx.passes[s.ring.0].paint_dirty = true;
            };
            cx.begin_draw_context();
            record(cx, s.ui);
            if s.tile_due && s.tile_in_first_context {
                tile(cx);
            }
            cx.begin_draw_context();
            record(cx, s.host_list);
            record(cx, s.history.1);
            cx.passes[s.history.0].paint_dirty = true;
            cx.attach_child_pass(s.history.0, s.host, Some(s.host_list));
            if s.tile_due {
                if !s.tile_in_first_context {
                    tile(cx);
                }
                cx.attach_child_pass(s.ring.0, s.host, Some(s.host_list));
            }
            if let Some((newer, list)) = s.newer {
                record(cx, list);
                cx.passes[newer].paint_dirty = true;
                cx.attach_child_pass(newer, s.host, Some(s.host_list));
            }
        }));
        (cx, script)
    }

    #[test]
    fn a_frame_drawn_again_paints_what_an_earlier_drawing_of_it_recorded() {
        let (mut cx, script) = scripted_cx();
        let host = DrawPass::new(&mut cx);
        let (ui, host_list) = (DrawList::new(&mut cx), DrawList::new(&mut cx));
        let (ring, ring_list) = pass_with_current_list(&mut cx);
        let (history, history_list) = pass_with_current_list(&mut cx);
        let (ring_id, history_id) = (ring.draw_pass_id(), history.draw_pass_id());
        *script.borrow_mut() = Some(RedrawScript {
            ui: ui.id(), host_list: host_list.id(), host: host.draw_pass_id(),
            ring: (ring_id, ring_list.id()), history: (history_id, history_list.id()),
            newer: None, tile_due: true, tile_in_first_context: true,
        });
        let set = |f: &dyn Fn(&mut RedrawScript)| f(script.borrow_mut().as_mut().unwrap());
        let mut todo = Vec::new();

        // The first drawing records the tile, under the first of its two
        // draw contexts; its glyphs are not there yet.
        cx.call_draw_event(0.0);
        cx.frame_drawn_again();
        set(&|s| s.tile_due = false);
        // Drawn again (no tile due) and still waiting for glyphs: drawn a
        // third time.
        cx.call_draw_event(0.0);
        assert!(cx.pass_attachment_is_stale(ring_id), "the later drawing dropped the tile");
        cx.frame_drawn_again();
        cx.call_draw_event(0.0);
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(todo.contains(&ring_id), "the tile the first drawing recorded paints");
        assert!(todo.contains(&history_id));
        assert!(cx.pass_attachment_is_stale(ring_id), "kept, its attachment stamp as it was recorded");

        // A build that could not paint it (a window that took no frame):
        // kept through the next frame, which records no tile either.
        cx.release_painted_recordings();
        cx.call_draw_event(0.0);
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(todo.contains(&ring_id), "kept until it paints whole");
        // Painted whole: an orphan again, as any pass a frame does not record.
        cx.repaint_id += 1;
        let repaint = cx.repaint_id;
        cx.passes[ring_id].painted(true, true, repaint);
        cx.passes[ring_id].paint_dirty = false;
        cx.release_painted_recordings();
        cx.call_draw_event(0.0);
        cx.passes[ring_id].paint_dirty = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(!todo.contains(&ring_id));
        assert!(!cx.passes[ring_id].kept_recording);

        // A pass the later drawing records again is its own.
        set(&|s| s.tile_due = true);
        cx.call_draw_event(0.0);
        cx.frame_drawn_again();
        cx.call_draw_event(0.0);
        assert!(!cx.passes[ring_id].kept_recording);
    }

    #[test]
    fn a_draw_context_made_while_the_wait_pumps_does_not_hide_the_drawing_taken() {
        let (mut cx, script) = scripted_cx();
        let host = DrawPass::new(&mut cx);
        let (ui, host_list) = (DrawList::new(&mut cx), DrawList::new(&mut cx));
        let (ring, ring_list) = pass_with_current_list(&mut cx);
        let (history, history_list) = pass_with_current_list(&mut cx);
        let ring_id = ring.draw_pass_id();
        *script.borrow_mut() = Some(RedrawScript {
            ui: ui.id(), host_list: host_list.id(), host: host.draw_pass_id(),
            ring: (ring_id, ring_list.id()), history: (history.draw_pass_id(), history_list.id()),
            newer: None, tile_due: true, tile_in_first_context: false,
        });
        cx.call_draw_event(0.0);
        // the glyph wait pumps events, and something makes a draw context
        // outside a draw event (a drawing of its own) before the take
        cx.begin_draw_context();
        cx.frame_drawn_again();
        script.borrow_mut().as_mut().unwrap().tile_due = false;
        cx.call_draw_event(0.0);
        assert!(cx.passes[ring_id].kept_recording, "the tile the first drawing recorded is kept");
    }

    #[test]
    fn a_frame_drawn_again_keeps_a_pass_whose_depth_buffer_a_newer_pass_shares() {
        use crate::draw_pass::{DrawPassClearColor, DrawPassClearDepth};
        use crate::makepad_math::vec4;
        use crate::texture::{Texture, TextureFormat, TextureSize};
        let (mut cx, script) = scripted_cx();
        let host = DrawPass::new(&mut cx);
        let (ui, host_list) = (DrawList::new(&mut cx), DrawList::new(&mut cx));
        let (ring, ring_list) = pass_with_current_list(&mut cx);
        let (history, history_list) = pass_with_current_list(&mut cx);
        let (newer, newer_list) = pass_with_current_list(&mut cx);
        let size = TextureSize::Fixed { width: 4, height: 4 };
        let colour = |cx: &mut Cx| Texture::new_with_format(cx, TextureFormat::RenderBGRAu8 { size: size.clone(), initial: true });
        let (ring_target, newer_target) = (colour(&mut cx), colour(&mut cx));
        let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32 { size: size.clone(), initial: true });
        let clear = DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0));
        ring.set_color_texture(&mut cx, &ring_target, clear.clone());
        newer.set_color_texture(&mut cx, &newer_target, clear);
        ring.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::ClearWith(1.0));
        newer.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::ClearWith(1.0));
        let ring_id = ring.draw_pass_id();
        *script.borrow_mut() = Some(RedrawScript {
            ui: ui.id(), host_list: host_list.id(), host: host.draw_pass_id(),
            ring: (ring_id, ring_list.id()), history: (history.draw_pass_id(), history_list.id()),
            newer: None, tile_due: true, tile_in_first_context: false,
        });
        cx.call_draw_event(0.0);
        cx.frame_drawn_again();
        {
            let mut s = script.borrow_mut();
            let s = s.as_mut().unwrap();
            s.tile_due = false;
            s.newer = Some((newer.draw_pass_id(), newer_list.id()));
        }
        cx.call_draw_event(0.0);
        assert!(cx.passes[ring_id].kept_recording, "a shared depth buffer is scratch, not a contested picture");
    }

    #[test]
    fn a_frame_drawn_again_does_not_keep_a_pass_over_a_newer_recording_of_its_target() {
        use crate::draw_pass::DrawPassClearColor;
        use crate::makepad_math::vec4;
        use crate::texture::{Texture, TextureFormat, TextureSize};
        let (mut cx, script) = scripted_cx();
        let host = DrawPass::new(&mut cx);
        let (ui, host_list) = (DrawList::new(&mut cx), DrawList::new(&mut cx));
        let (ring, ring_list) = pass_with_current_list(&mut cx);
        let (history, history_list) = pass_with_current_list(&mut cx);
        let (newer, newer_list) = pass_with_current_list(&mut cx);
        let target = Texture::new_with_format(&mut cx, TextureFormat::RenderBGRAu8 {
            size: TextureSize::Fixed { width: 4, height: 4 },
            initial: true,
        });
        let clear = DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0));
        ring.set_color_texture(&mut cx, &target, clear.clone());
        newer.set_color_texture(&mut cx, &target, clear);
        let ring_id = ring.draw_pass_id();
        *script.borrow_mut() = Some(RedrawScript {
            ui: ui.id(), host_list: host_list.id(), host: host.draw_pass_id(),
            ring: (ring_id, ring_list.id()), history: (history.draw_pass_id(), history_list.id()),
            newer: None, tile_due: true, tile_in_first_context: false,
        });
        cx.call_draw_event(0.0);
        cx.frame_drawn_again();
        {
            let mut s = script.borrow_mut();
            let s = s.as_mut().unwrap();
            s.tile_due = false;
            s.newer = Some((newer.draw_pass_id(), newer_list.id()));
        }
        cx.call_draw_event(0.0);
        assert!(!cx.passes[ring_id].kept_recording, "the newer recording owns the target");
    }

    #[test]
    fn orphaned_child_pass_is_not_repainted_until_reattached() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let parent = DrawPass::new(&mut cx);
        let child = DrawPass::new(&mut cx);
        let list = DrawList::new(&mut cx);
        let (parent_id, child_id) = (parent.draw_pass_id(), child.draw_pass_id());
        let mut todo = Vec::new();

        // Recorded at redraw 1, attaching the child: painted, and its
        // liveness rides on the parent.
        let recording_gen = cx.next_uniform_gen();
        let uniforms_gen = cx.next_uniform_gen();
        cx.draw_lists[list.id()].clear_draw_items(1, recording_gen, uniforms_gen);
        cx.attach_child_pass(child_id, parent_id, Some(list.id()));
        cx.passes[child_id].live_with_parent = true;
        cx.passes[parent_id].paint_dirty = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [child_id, parent_id], "a producer paints before its consumer");
        // A background producer paints after it: its consumer reads its last picture.
        child.set_background(&mut cx, true);
        cx.passes[child_id].paint_dirty = true;
        cx.passes[parent_id].paint_dirty = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [parent_id, child_id], "a background pass paints after the others");
        child.set_background(&mut cx, false);

        // Recorded again at redraw 2 without the child: orphaned. Neither the
        // parent's repaint nor a direct dirty flag paints it, and the flag is
        // cleared so nothing keeps the frame loop awake for it.
        let recording_gen = cx.next_uniform_gen();
        let uniforms_gen = cx.next_uniform_gen();
        cx.draw_lists[list.id()].clear_draw_items(2, recording_gen, uniforms_gen);
        cx.passes[parent_id].paint_dirty = true;
        cx.passes[child_id].paint_dirty = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(!todo.contains(&child_id));
        assert!(todo.contains(&parent_id));
        assert!(!cx.passes[child_id].paint_dirty);

        // An explicit request paints an orphan this once.
        cx.repaint_pass(child_id);
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(todo.contains(&child_id));
        cx.passes[child_id].paint_dirty = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(!todo.contains(&child_id));

        // Re-attached by the current recording: live again.
        cx.attach_child_pass(child_id, parent_id, Some(list.id()));
        cx.passes[child_id].paint_dirty = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(todo.contains(&child_id));

        // A freed attaching list orphans too.
        drop(list);
        cx.passes[child_id].paint_dirty = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(!todo.contains(&child_id));
    }

    #[test]
    fn a_producer_paints_before_its_readers_at_either_pool_id() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let root = DrawPass::new(&mut cx);
        let (early, early_list) = pass_with_current_list(&mut cx);
        let (child, child_list) = pass_with_current_list(&mut cx);
        let (late, late_list) = pass_with_current_list(&mut cx);
        let (root, early, child, late) =
            (root.draw_pass_id(), early.draw_pass_id(), child.draw_pass_id(), late.draw_pass_id());
        cx.set_pass_parent(early, root);
        cx.set_pass_parent(late, root);
        cx.set_pass_parent(child, early);
        cx.passes[child].paint_dirty = true;
        cx.passes[late].paint_dirty = true;
        let mut todo = Vec::new();
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [child, early, late, root], "siblings without reads keep pool-id order");

        cx.add_pass_reader(late, early, Some(early_list.id()));
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [child, late, early, root], "the later sibling paints before its reader");

        cx.add_pass_reader(late, child, Some(child_list.id()));
        cx.passes[child].paint_dirty = false;
        cx.passes[early].paint_dirty = false;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [late, child, early, root], "a dirty producer repaints both readers, deepest reader first");

        let input = DrawPass::new(&mut cx);
        let input = input.draw_pass_id();
        cx.set_pass_parent(input, late);
        cx.passes[input].paint_dirty = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [input, late, child, early, root], "a producer's children inherit its reader-adjusted depth");
        cx.passes[input].paint_dirty = false;

        cx.begin_draw_context();
        record_list(&mut cx, early_list.id());
        record_list(&mut cx, child_list.id());
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [child, early, late, root], "recording again without the reads restores pool-id order");

        cx.add_pass_reader(early, late, Some(late_list.id()));
        cx.passes[child].paint_dirty = false;
        cx.passes[late].paint_dirty = false;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [early, late, root], "the earlier sibling repaints its higher-id reader");
    }

    #[test]
    fn a_read_follows_its_recording_and_reader_lifetime() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (root, root_list) = pass_with_current_list(&mut cx);
        let (reader, reader_list) = pass_with_current_list(&mut cx);
        let producer = DrawPass::new(&mut cx);
        let (root, reader_id, producer) =
            (root.draw_pass_id(), reader.draw_pass_id(), producer.draw_pass_id());
        cx.attach_child_pass(reader_id, root, Some(root_list.id()));
        cx.set_pass_parent(producer, root);
        cx.add_pass_reader(producer, reader_id, Some(reader_list.id()));
        cx.begin_draw_context();
        record_list(&mut cx, root_list.id());
        cx.passes[producer].paint_dirty = true;
        let mut todo = Vec::new();
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [producer, root], "a read cannot revive an orphaned reader");
        cx.passes[reader_id].kept_recording = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [producer, reader_id, root], "a kept reader still samples the producer");

        let sublist = DrawList::new(&mut cx);
        cx.add_pass_reader(producer, reader_id, Some(sublist.id()));
        drop(sublist);
        cx.passes[reader_id].paint_dirty = false;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [producer, root], "freeing the latest declaring list ends the read");

        cx.add_pass_reader(producer, reader_id, None);
        drop(reader);
        let replacement = DrawPass::new(&mut cx);
        assert_eq!(replacement.draw_pass_id(), reader_id, "the new pass exercises the recycled reader slot");
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [producer, root], "a replacement pass does not inherit a read");
    }

    #[test]
    fn cyclic_pass_dependencies_terminate() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let first = DrawPass::new(&mut cx);
        let second = DrawPass::new(&mut cx);
        let (a, b) = (first.draw_pass_id(), second.draw_pass_id());
        cx.set_pass_parent(a, b);
        cx.set_pass_parent(b, a);
        cx.repaint_pass(b);
        cx.repaint_pass(a);
        let mut todo = Vec::new();
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, [a, b], "requested passes in a parent cycle retain their pool-id order");

        second.detach(&mut cx);
        cx.add_pass_reader(b, a, None);
        cx.passes[a].paint_dirty = false;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        todo.sort_by_key(|id| id.0);
        assert_eq!(todo, [a, b], "a cycle through a reader queues each dirty pass once");
    }

    fn pass_with_current_list(cx: &mut Cx) -> (DrawPass, DrawList) {
        let pass = DrawPass::new(cx);
        let list = DrawList::new(cx);
        let recording_gen = cx.next_uniform_gen();
        let uniforms_gen = cx.next_uniform_gen();
        let redraw_id = cx.redraw_id;
        cx.draw_lists[list.id()].clear_draw_items(redraw_id, recording_gen, uniforms_gen);
        cx.passes[pass.draw_pass_id()].main_draw_list_id = Some(list.id());
        (pass, list)
    }

    /// With a remote headset's offscreen XR display, what is drawn for its frames alone paints no
    /// window (the desktop does not render continuously for the headset), while every other
    /// cause of the window (input, data, an animation, a popover) paints it at once, and a
    /// screenshot or remote grab (and an explicit repaint) paints it too.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_headset_frame_paints_no_window_but_the_window_stays_live() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.hal.info = Some(makepad_hal::HalInfo { flags: makepad_hal::info_flags::XR_OFFSCREEN, ..Default::default() });
        assert!(cx.xr_offscreen());
        let window = crate::window::WindowHandle::new(&mut cx).window_id();
        cx.windows[window].is_created = true;
        let (pass, _list) = pass_with_current_list(&mut cx);
        let pass = pass.draw_pass_id();
        cx.passes[pass].parent = CxDrawPassParent::Window(window);
        cx.windows[window].main_pass_id = Some(pass);
        let mut todo = Vec::new();
        // the headset's frame redrew the window's list: not painted, no frame asked for it
        cx.window_redrawn = false;
        cx.in_xr_update = true;
        cx.note_window_redraw();
        cx.in_xr_update = false;
        cx.passes[pass].paint_dirty = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(!todo.contains(&pass), "a headset frame alone paints no window");
        assert!(!cx.any_passes_dirty(), "and asks for no frame");
        // the window's own cause: painted at once
        cx.note_window_redraw();
        assert!(cx.any_passes_dirty(), "the window's own change asks for a frame");
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(todo.contains(&pass), "the window's own change paints it");
        // a grab: painted at once
        cx.passes[pass].paint_dirty = true;
        cx.screenshot_requests.push(makepad_studio_protocol::ScreenshotRequest { request_id: 7, kind_id: 0 });
        assert!(cx.any_passes_dirty(), "a grab wakes the loop");
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(todo.contains(&pass), "a grab paints the window");
        cx.screenshot_requests.clear();
        // a remote present request (repaint_pass) likewise
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(!todo.contains(&pass));
        cx.request_remote_window_present(window);
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(todo.contains(&pass), "an explicit repaint paints the window");
        // and only the window: a child pass that already painted its list keeps its picture
        // (painted again, a pass that reads its own last picture stepped on, and two grabs of a
        // still window differed)
        let (child, _child_list) = pass_with_current_list(&mut cx);
        let child = child.draw_pass_id();
        cx.passes[child].parent = CxDrawPassParent::DrawPass(pass);
        cx.repaint_pass_and_child_passes(pass);
        cx.note_window_redraw();
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(todo.contains(&child), "the child paints with its window");
        cx.passes[child].paint_dirty = false;
        cx.request_remote_window_present(window);
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(todo.contains(&pass) && !todo.contains(&child), "a remote present repaints the window alone: {todo:?}");
    }

    #[test]
    fn time_repaint_only_repaints_the_passes_that_asked() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (animated, _animated_list) = pass_with_current_list(&mut cx);
        let (idle, _idle_list) = pass_with_current_list(&mut cx);
        let (animated, idle_id) = (animated.draw_pass_id(), idle.draw_pass_id());
        let mut todo = Vec::new();

        cx.passes[animated].repaint_next = true;
        cx.demo_time_repaint = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(todo, vec![animated]);
        assert!(!cx.passes[idle_id].paint_dirty);

        // The flag is used up: without another request nothing repaints.
        cx.passes[animated].paint_dirty = false;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(todo.is_empty());

        // A picture that never read the clock does not change with it.
        idle.set_own_time(&mut cx, Some(2.0));
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert!(todo.is_empty(), "an owner time alone repaints nothing that ignores it");
        assert!(!cx.passes[idle_id].request_time_repaint(0.0, &mut cx.time_fps_clock), "its paint now reads the clock");
        for time in [3.0, 4.0] {
            idle.set_own_time(&mut cx, Some(time));
            cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
            assert_eq!(todo, [idle_id], "a changed owner clock repaints the recording");
            cx.passes[idle_id].paint_dirty = false;
            for fps in [0.0, 12.0] {
                assert!(!cx.passes[idle_id].request_time_repaint(fps, &mut cx.time_fps_clock));
            }
            assert!(cx.time_fps_clock.next_due.is_none(), "an owner clock schedules no wake");
            idle.set_own_time(&mut cx, Some(time));
            cx.compute_pass_repaint_order(&mut todo, 1.0, 0.0);
            assert!(todo.is_empty(), "holding the owner's time leaves the recording clean");
        }
    }

    #[test]
    fn pass_clock_rebases_only_while_nothing_owes_a_time_frame() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (pass, _list) = pass_with_current_list(&mut cx);
        let pass = pass.draw_pass_id();
        let (owned, _owned_list) = pass_with_current_list(&mut cx);
        let owned_id = owned.draw_pass_id();
        owned.set_own_time(&mut cx, Some(42.0));
        let mut todo = Vec::new();

        assert_eq!(cx.pass_time(100.0), 0.0);
        assert_eq!(cx.pass_time(100.5), 0.5);

        // An animating pass holds the origin, even on a beat that skips painting it.
        cx.passes[pass].repaint_next = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(cx.pass_time(101.0), 1.0);
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        let stamp = cx.pass_time(101.5);
        assert_eq!(stamp, 1.5);
        let uniforms_gen = cx.next_uniform_gen();
        cx.passes[owned_id].set_time(stamp, uniforms_gen);
        assert_eq!(cx.passes[owned_id].pass_uniforms.time, 42.0);
        cx.passes[owned_id].paint_dirty = false;

        // Once it painted without asking again, the next repaint starts the clock over.
        cx.passes[pass].paint_dirty = false;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        let stamp = cx.pass_time(200.0);
        assert_eq!(stamp, 0.0);
        let uniforms_gen = cx.next_uniform_gen();
        cx.passes[owned_id].set_time(stamp, uniforms_gen);
        assert_eq!(cx.passes[owned_id].pass_uniforms.time, 42.0, "a frame-clock rebase preserves owner time");
        owned.set_own_time(&mut cx, None);
        let uniforms_gen = cx.next_uniform_gen();
        cx.passes[owned_id].set_time(stamp, uniforms_gen);
        assert_eq!(cx.passes[owned_id].pass_uniforms.time, stamp, "None restores frame stamps");
        assert_eq!(cx.pass_time(200.25), 0.25);

        // A pass that still owes a frame but was left behind by a redraw can't paint, so it owes nothing.
        cx.passes[pass].repaint_next = true;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(cx.pass_time(201.0), 1.0);
        cx.redraw_id += 1;
        cx.compute_pass_repaint_order(&mut todo, 0.0, 0.0);
        assert_eq!(cx.pass_time(300.0), 0.0);
    }

    #[test]
    fn platform_monotonic_time_moves_forward() {
        let wall = Cx::time_now();
        let start = Cx::monotonic_now();
        assert!(wall > 0.0);
        assert!((wall - start).abs() > 1_000_000.0);

        let mut previous = start;
        let mut later = start;
        for _ in 0..1_000_000 {
            std::hint::spin_loop();
            later = Cx::monotonic_now();
            assert!(later >= previous);
            previous = later;
            if later > start {
                break;
            }
        }
        assert!(later - start > 0.0);
    }

    #[test]
    fn synchronous_event_handler_reentry_is_rejected() {
        let calls = Rc::new(Cell::new(0));
        let handler_calls = calls.clone();
        let mut cx = Cx::new(Box::new(move |cx, _event| {
            handler_calls.set(handler_calls.get() + 1);
            cx.call_event_handler(&Event::Signal);
        }));

        cx.call_event_handler(&Event::Signal);
        assert_eq!(calls.get(), 1);
        assert!(!cx.event_handler_dispatch_active.get());

        cx.call_event_handler(&Event::Signal);
        assert_eq!(calls.get(), 2);
    }

    /// A host's `StudioToApp::MouseCancel` reaches the child as a real
    /// cancellation — `Event::FingerCancel`, which hidden widgets admit —
    /// never as a MouseUp, and the mouse's press is retired afterwards.
    #[test]
    fn a_hosted_mouse_cancel_is_a_finger_cancel_not_a_mouse_up() {
        let seen = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let log = seen.clone();
        let mut cx = Cx::new(Box::new(move |_cx, event| {
            log.borrow_mut().push(event.name().to_string());
        }));
        let window = crate::window::WindowId(0, 0);
        cx.fingers.mouse_down(crate::event::MouseButton::PRIMARY, window);
        cx.fingers.capture_digit(id!(mouse).into(), Area::Empty, Area::Empty, 0.0, crate::makepad_math::dvec2(5.0, 5.0));
        assert!(cx.fingers.any_areas_captured());
        // The studio arm is exactly this plus the app-only capture pacing.
        cx.dispatch_hosted_mouse_cancel(
            &makepad_studio_protocol::RemoteMouseUp {
                button_raw_bits: crate::event::MouseButton::PRIMARY.bits(),
                x: 5.0,
                y: 5.0,
                ..Default::default()
            },
            window,
            crate::makepad_math::dvec2(0.0, 0.0),
        );
        let seen = seen.borrow();
        assert!(seen.iter().any(|n| n == "FingerCancel"), "no FingerCancel: {seen:?}");
        assert!(!seen.iter().any(|n| n == "MouseUp"), "the cancel was dispatched as a MouseUp: {seen:?}");
        assert!(!cx.fingers.any_areas_captured(), "the cancelled press was not retired");
    }

    #[test]
    fn panicking_event_handler_is_restored() {
        let calls = Rc::new(Cell::new(0));
        let panic_once = Rc::new(Cell::new(true));
        let handler_calls = calls.clone();
        let handler_panic_once = panic_once.clone();
        let mut cx = Cx::new(Box::new(move |_cx, _event| {
            handler_calls.set(handler_calls.get() + 1);
            if handler_panic_once.replace(false) {
                panic!("intentional event-handler panic");
            }
        }));
        cx.perf_monitor.set_enabled(true);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cx.call_event_handler(&Event::Signal);
        }));
        assert!(result.is_err());
        assert!(!cx.event_handler_dispatch_active.get());
        assert_eq!(cx.perf_monitor.event_depth.get(), 0);

        cx.call_event_handler(&Event::Signal);
        assert_eq!(calls.get(), 2);
    }
}

/// Hosted-child frame demand, shared by every `--stdin-loop` backend. The
/// host ticks a child only while the child says it has something to do:
/// after a Tick it announces a frame (`RequestAnimationFrame`) or the
/// delay of its next timer (`WakeIn`), and a worker thread that raises a
/// UI signal wakes its loop to service the new work. An idle child needs no periodic Tick.
#[cfg(not(target_arch = "wasm32"))]
mod hosted_demand {
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A wake request is on its way to the host and no Tick has answered it.
    static WAKE_SENT: AtomicBool = AtomicBool::new(false);

    pub fn request_frame() {
        if !WAKE_SENT.swap(true, Ordering::AcqRel) {
            super::Cx::send_studio_message(super::AppToStudio::RequestAnimationFrame);
        }
    }

    pub fn wake_from_thread() {
        // A HAL client services signals in its own pump, then announces visible work.
        // Its host socket also wakes that pump: asking the host for a frame here would
        // turn each incoming Tick into another frame request, even while idle or hidden.
        crate::thread::wake_ui_event_loop();
    }

    pub fn tick_began() {
        WAKE_SENT.store(false, Ordering::Release);
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Cx {
    /// Wake a hosted child on worker signals. Socket-read loops ask the host for a
    /// Tick; the HAL wakes its event pump and announces demand after servicing signals.
    pub(crate) fn stdin_install_wake(&mut self) {
        // Each host message used to raise the UI signal too: a full-app
        // `Event::Signal` per Tick (a hosted Stage pumped 100+ times a second idle).
        self.studio_socket_wakes_loop_only();
        hosted_demand::tick_began();
        crate::makepad_network::install_ui_waker(Some(crate::makepad_network::UiWaker::new(
            hosted_demand::wake_from_thread,
        )));
    }

    /// A Tick is being consumed: wakes raised from now on are new ones.
    pub(crate) fn stdin_tick_began(&mut self) {
        hosted_demand::tick_began();
    }

    /// A hidden hosted child keeps its frame work (next-frame callbacks, draws) until the
    /// shared HostedVisible dispatch shows it again -- except while a remote request needs a
    /// frame (a grab, a step, input that waits for its frame): the remote is never starved.
    pub(crate) fn hosted_frames_held(&self) -> bool {
        self.hosted_hidden && !crate::remote::needs_ticks()
    }

    /// A held draw keeps its dirty passes and NextFrame callbacks until it can build a frame.
    pub(crate) fn frames_held(&self) -> bool {
        self.hosted_frames_held()
    }

    /// At most one frame request until the host answers with a Tick, none while frames are held.
    pub(crate) fn stdin_request_frame(&self) {
        if !self.frames_held() {
            hosted_demand::request_frame();
        }
    }

    /// End of a Tick: tell the host what this child still needs. A pending
    /// frame (next-frame callbacks, a redraw) asks for the next Tick; else
    /// the earliest timer says in how long. Nothing pending says nothing.
    pub(crate) fn stdin_announce_demand(&self, timers: &crate::os::shared_framebuf::PollTimers) {
        // As in call_next_frame_event, a virtual clock advances callbacks only on /step.
        let next_frames_due = self.has_pending_next_frames() && !crate::remote::app_clock::enabled();
        if !self.frames_held() && (next_frames_due || self.need_redrawing()) {
            self.stdin_request_frame();
        } else if let Some(delay) = timers.next_due_in() {
            Self::send_studio_message(AppToStudio::WakeIn(delay));
        }
    }
}

/// Hosted-child input pacing, shared by every `--stdin-loop` backend.
impl Cx {
    /// Collapse one drained host batch before dispatch: every `Tick` but
    /// the last goes (one draw per drain, however far behind the child
    /// fell), and a `MouseMove` that another `MouseMove` follows directly
    /// is replaced by it (a frame can only show the pointer's latest
    /// position). Everything else keeps its order, so a Down/Up/Scroll
    /// still sees the move that preceded it.
    #[cfg(not(target_arch = "wasm32"))]
    /// Only the Ticks of a batch fold into its last; every pointer sample
    /// stays (a touch child's velocity tracker needs each one).
    #[allow(dead_code)]
    pub(crate) fn stdin_coalesce_host_ticks(msgs: &mut Vec<StudioToApp>) {
        let ticks = msgs.iter().filter(|msg| matches!(msg, StudioToApp::Tick)).count();
        if ticks < 2 {
            return;
        }
        let mut seen = 0;
        msgs.retain(|msg| {
            if matches!(msg, StudioToApp::Tick) {
                seen += 1;
                seen == ticks
            } else {
                true
            }
        });
    }

    #[allow(dead_code)]
    pub(crate) fn stdin_coalesce_host_batch(msgs: &mut Vec<StudioToApp>) {
        let ticks = msgs
            .iter()
            .filter(|msg| matches!(msg, StudioToApp::Tick))
            .count();
        let move_runs = msgs.windows(2).any(|pair| {
            matches!(
                (&pair[0], &pair[1]),
                (StudioToApp::MouseMove(_), StudioToApp::MouseMove(_))
            )
        });
        if ticks < 2 && !move_runs {
            return;
        }
        let mut seen_ticks = 0;
        let mut out: Vec<StudioToApp> = Vec::with_capacity(msgs.len());
        for msg in msgs.drain(..) {
            match msg {
                StudioToApp::Tick => {
                    seen_ticks += 1;
                    if seen_ticks == ticks {
                        out.push(StudioToApp::Tick);
                    }
                }
                StudioToApp::MouseMove(e) => {
                    if matches!(out.last(), Some(StudioToApp::MouseMove(_))) {
                        out.pop();
                    }
                    out.push(StudioToApp::MouseMove(e));
                }
                other => out.push(other),
            }
        }
        *msgs = out;
    }

    /// Pull every host batch that is already queued into `into`, so a
    /// child that fell behind sees its whole backlog at once and can
    /// coalesce it. Returns true when the socket closed or failed; the
    /// caller dispatches what it has and then leaves its loop.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn stdin_drain_host_batches(&mut self, into: &mut Vec<StudioToApp>) -> bool {
        use crate::makepad_micro_serde::*;
        use crate::web_socket::WebSocketMessage;
        use makepad_studio_protocol::StudioToAppVec;
        loop {
            match self.try_recv_studio_websocket_message() {
                Some(WebSocketMessage::Binary(data)) => {
                    match StudioToAppVec::decode_bin(&data) {
                        Ok((msgs, errors)) => {
                            for error in errors {
                                crate::error!("{error}");
                            }
                            into.extend(msgs.0)
                        }
                        Err(err) => crate::error!(
                            "Cant parse studio websocket binary payload in --stdin-loop: {:?}",
                            err
                        ),
                    }
                }
                Some(WebSocketMessage::String(text)) => match StudioToApp::deserialize_json(&text) {
                    Ok(msg) => into.push(msg.unbatched()),
                    Err(_) => {
                        if !text.trim().is_empty() {
                            crate::warning!(
                                "Ignoring unexpected studio websocket text: {}",
                                text.trim()
                            );
                        }
                    }
                },
                Some(WebSocketMessage::Error(err)) => {
                    crate::error!("Studio websocket error in --stdin-loop: {}", err);
                    return true;
                }
                Some(WebSocketMessage::Closed) => return true,
                Some(WebSocketMessage::Opened) => {}
                None => return false,
            }
        }
    }
}

/// makepad inspect's retry boundary hooks (dlsym'd once; absent in a rustc build): set while an
/// agent watches the app.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod relax_retry {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;

    pub struct Hooks {
        on: &'static AtomicBool,
        pub enter: extern "C" fn(*const u8, usize),
        pub leave: extern "C" fn(),
        pub take: extern "C" fn() -> bool,
    }

    pub fn hooks() -> Option<&'static Hooks> {
        static H: OnceLock<Option<Hooks>> = OnceLock::new();
        H.get_or_init(|| {
            extern "C" {
                fn dlsym(handle: *mut std::ffi::c_void, name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
            }

            #[cfg(target_os = "macos")]
            let default = -2isize as *mut std::ffi::c_void;
            #[cfg(not(target_os = "macos"))]
            let default = std::ptr::null_mut();
            let get = |n: &std::ffi::CStr| unsafe { dlsym(default, n.as_ptr()) };
            let (on, enter, leave, take) = (get(c"relax_retry_on"), get(c"relax_retry_enter"), get(c"relax_retry_leave"), get(c"relax_retry_take"));
            if on.is_null() || enter.is_null() || leave.is_null() || take.is_null() {
                return None;
            }
            Some(unsafe {
                Hooks {
                    on: &*(on as *const AtomicBool),
                    enter: std::mem::transmute::<*mut std::ffi::c_void, extern "C" fn(*const u8, usize)>(enter),
                    leave: std::mem::transmute::<*mut std::ffi::c_void, extern "C" fn()>(leave),
                    take: std::mem::transmute::<*mut std::ffi::c_void, extern "C" fn() -> bool>(take),
                }
            })
        })
        .as_ref()
        .filter(|h| h.on.load(Ordering::Relaxed))
    }
}

#[cfg(test)]
mod renderstack_keyboard_tests {
    use super::*;
    use crate::{
        area::RectArea,
        draw_list::DrawList,
        event::{
            CharOffset, KeyCode, KeyEvent, PhysicalKeyboardEvent, TextInputEvent, TouchPoint,
            TouchState, VirtualKeyboardEvent,
        },
        ime::{ImeVocabulary, InputMode, ReturnKeyType, SoftKeyboardConfig, TextInputConfig},
        makepad_math::{dvec2, Rect},
    };
    use std::{cell::RefCell, rc::Rc};

    fn field(cx: &mut Cx, rect_id: usize) -> Area {
        let list = DrawList::new(cx);
        Area::Rect(RectArea { draw_list_id: list.id(), rect_id, redraw_id: 0 })
    }

    fn text(input: &str) -> Event {
        Event::TextInput(TextInputEvent { input: input.into(), ..Default::default() })
    }

    fn key(key_code: KeyCode) -> KeyEvent {
        KeyEvent { key_code, ..Default::default() }
    }

    #[test]
    fn ime_state_mirror_tracks_config_text_and_dismissal() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (a, b) = (field(&mut cx, 0), field(&mut cx, 1));
        let caret = Rect { pos: dvec2(12.0, 3.0), size: dvec2(1.0, 18.0) };
        let config = TextInputConfig {
            soft_keyboard: SoftKeyboardConfig { return_key_type: ReturnKeyType::Send, ..Default::default() },
            is_multiline: true,
            ..Default::default()
        };
        assert!(!cx.keyboard.ime_visible(), "nothing asked for the keyboard yet");
        cx.show_text_ime_with_config(a, caret, config);
        assert!(cx.keyboard.ime_visible(), "an editable field shows it");
        assert_eq!((cx.keyboard.ime_config(), cx.keyboard.ime_cursor_rect()), (config, caret), "its config and caret are kept");
        let read_only = TextInputConfig { is_read_only: true, ..config };
        cx.show_text_ime_with_config(a, caret, read_only);
        assert!(!cx.keyboard.ime_visible(), "a read-only field shows the caret only");
        let no_keyboard = TextInputConfig { soft_keyboard: SoftKeyboardConfig { input_mode: InputMode::None, ..Default::default() }, ..config };
        cx.show_text_ime_with_config(a, caret, no_keyboard);
        assert!(!cx.keyboard.ime_visible(), "InputMode::None asks for no keyboard");
        cx.show_text_ime_with_config(a, caret, config);

        let at = |n| CharOffset(n);
        cx.sync_ime_state("hi".into(), at(2)..at(2), None);
        let state = cx.keyboard.ime_text_state().clone();
        assert_eq!((state.text.as_str(), state.selection.clone(), state.composition.clone(), state.revision), ("hi", at(2)..at(2), None, 1));
        assert_eq!(cx.keyboard.ime_text_synced_area(), a, "the state belongs to the field that showed the IME");
        cx.sync_ime_state("hi".into(), at(2)..at(2), None);
        assert_eq!(cx.keyboard.ime_text_state().revision, 1, "a redraw's identical sync moves no revision");
        cx.sync_ime_state("hi".into(), at(0)..at(2), Some(at(0)..at(2)));
        assert_eq!(cx.keyboard.ime_text_state().revision, 2, "a new selection and composition do");
        cx.show_text_ime_with_config(b, caret, config);
        cx.sync_ime_state("hi".into(), at(0)..at(2), Some(at(0)..at(2)));
        assert_eq!((cx.keyboard.ime_text_state().revision, cx.keyboard.ime_text_synced_area()), (3, b), "the same text from another field does too");

        cx.hide_text_ime();
        assert!(!cx.keyboard.ime_visible(), "a hide with no finger down goes out at once");
        cx.show_text_ime_with_config(b, caret, config);
        assert!(cx.keyboard.ime_visible());
        cx.text_ime_was_dismissed();
        assert!(!cx.keyboard.ime_visible(), "the user dismissed it");
        cx.show_text_ime_with_config(b, caret, config);
        assert!(!cx.keyboard.ime_visible(), "the focused field's next draw does not raise it again");

        let words = ImeVocabulary { mentions: vec!["ada".into()], ..Default::default() };
        cx.set_ime_vocabulary(words.clone());
        cx.set_ime_vocabulary(words.clone());
        assert_eq!(cx.keyboard.ime_vocabulary(), (&words, 1), "setting the same words again moves no revision");
        let more = ImeVocabulary { channels: vec!["general".into()], ..words };
        cx.set_ime_vocabulary(more.clone());
        assert_eq!(cx.keyboard.ime_vocabulary(), (&more, 2));

        // A field's redraw moves its area; the mirror stays the field's.
        assert!(cx.is_ime_text_synced() && cx.ime_area() == b, "b showed the IME and synced its text");
        let Area::Rect(rect) = b else { unreachable!() };
        let b_redrawn = Area::Rect(RectArea { redraw_id: rect.redraw_id + 1, ..rect });
        cx.update_area_refs(b, b_redrawn);
        assert_eq!(cx.keyboard.ime_text_synced_area(), b_redrawn, "a redraw carries the synced area along with the IME area");
        assert!(cx.is_ime_text_synced(), "so the field still owns the mirror");
        cx.sync_ime_state("hi".into(), at(0)..at(2), Some(at(0)..at(2)));
        assert_eq!(cx.keyboard.ime_text_state().revision, 3, "and its next identical sync moves no revision");

        // A tap focuses a field and syncs it before its draw shows the IME.
        cx.keyboard.set_key_focus(a);
        cx.keyboard.cycle_key_focus_changed();
        cx.sync_ime_state(String::new(), at(0)..at(0), None);
        assert_eq!(
            (cx.keyboard.ime_text_synced_area(), cx.keyboard.ime_text_state().revision),
            (a, 4),
            "the focus hit's sync is the newly focused field's, also for empty text"
        );
        assert!(!cx.is_ime_text_synced(), "until that field's draw shows the IME, the mirror is not the IME area's");
        cx.show_text_ime_with_config(a, caret, config);
        assert!(cx.is_ime_text_synced(), "its first draw makes it synced, before any edit");
    }

    #[test]
    fn synthetic_event_queue_dispatches_and_updates_virtual_keyboard_height() {
        let seen = Rc::new(RefCell::new(Vec::<String>::new()));
        let log = seen.clone();
        let mut cx = Cx::new(Box::new(move |cx, event| {
            let mut log = log.borrow_mut();
            match event {
                Event::TextInput(e) if e.input == "go" => {
                    log.push("go".into());
                    cx.push_synthetic_event(Event::VirtualKeyboard(VirtualKeyboardEvent::DidShow { time: 0.0, height: 280.0 }));
                    cx.push_synthetic_event(Event::KeyDown(key(KeyCode::Backspace)));
                    cx.push_synthetic_event(Event::KeyUp(key(KeyCode::Backspace)));
                    cx.push_synthetic_event(text("a"));
                }
                Event::TextInput(e) if e.input == "a" => {
                    log.push("a".into());
                    // a synthetic event's handler can queue more: they go out in the same turn
                    cx.push_synthetic_event(text("b"));
                }
                Event::TextInput(e) if e.input == "flood" => {
                    for i in 0..40 {
                        cx.push_synthetic_event(text(&format!("f{i}")));
                    }
                }
                Event::TextInput(e) => log.push(e.input.clone()),
                Event::VirtualKeyboard(_) => log.push(format!("height {}", cx.keyboard.virtual_keyboard_height())),
                Event::KeyDown(e) => log.push(format!("down {:?} held {}", e.key_code, cx.keyboard.is_key_down(e.key_code))),
                Event::KeyUp(e) => log.push(format!("up {:?} held {}", e.key_code, cx.keyboard.is_key_down(e.key_code))),
                _ => {}
            }
        }));
        cx.call_event_handler(&text("go"));
        assert_eq!(
            *seen.borrow(),
            ["go", "height 280", "down Backspace held true", "up Backspace held false", "a", "b"],
            "queued events go out in order right after the one that queued them, each seen as the platform's"
        );
        assert_eq!(cx.keyboard.virtual_keyboard_height(), 280.0, "a VirtualKeyboard event sets the height KeyboardView follows");
        assert!(cx.pending_synthetic_events.is_empty());

        seen.borrow_mut().clear();
        cx.new_next_frames.clear();
        cx.call_event_handler(&text("flood"));
        assert_eq!(seen.borrow().len(), Cx::MAX_SYNTHETIC_EVENTS_PER_TURN, "one turn sends out its budget");
        assert_eq!(cx.pending_synthetic_events.len(), 40 - Cx::MAX_SYNTHETIC_EVENTS_PER_TURN, "the rest wait, none dropped");
        assert!(!cx.new_next_frames.is_empty(), "and a next frame is asked for to send them");
        cx.call_event_handler(&Event::Signal);
        assert_eq!(seen.borrow().len(), 40, "the next turn sends the rest");
        assert_eq!(seen.borrow().last().map(String::as_str), Some("f39"), "in order");
    }

    #[test]
    fn renderstack_keyboard_policy_respects_override_and_physical_keyboard() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let a = field(&mut cx, 0);
        let caret = Rect::default();
        cx.keyboard.set_physical_keyboard_state(true);
        cx.show_text_ime_with_config(a, caret, TextInputConfig::default());
        assert!(!cx.keyboard.uses_renderstack_keyboard() && !cx.keyboard.should_show_renderstack_keyboard(), "a desktop types on its OS path");
        cx.set_virtual_keyboard_override(Some(true));
        assert!(cx.keyboard.uses_renderstack_keyboard());
        assert!(!cx.keyboard.should_show_renderstack_keyboard(), "a hardware keyboard keeps the soft one down");

        // a touch browser: ToWasmInit says so and starts without a hardware keyboard
        cx.set_virtual_keyboard_override(None);
        cx.keyboard.use_renderstack_keyboard = true;
        cx.keyboard.set_physical_keyboard_state(false);
        assert!(cx.keyboard.should_show_renderstack_keyboard(), "a focused field raises it");
        cx.set_virtual_keyboard_override(Some(false));
        assert!(!cx.keyboard.should_show_renderstack_keyboard(), "the override beats the platform");
        cx.set_virtual_keyboard_override(None);
        cx.take_platform_ops();
        cx.show_text_ime_with_config(a, caret, TextInputConfig::default());
        let shows = cx.take_platform_ops().iter().filter(|op| matches!(op, crate::cx_api::CxOsOp::ShowTextIME(..))).count();
        assert_eq!(shows, if cfg!(target_arch = "wasm32") { 0 } else { 1 }, "only the web drops the OS show: the browser's keyboard never opens");

        cx.update_physical_keyboard_state(true);
        assert!(!cx.keyboard.should_show_renderstack_keyboard(), "the first hardware key takes the soft keyboard down");
        cx.set_key_focus_from_user(a);
        assert!(cx.keyboard.has_physical_keyboard(), "a focus by key or code keeps the hardware keyboard");
        assert!(cx.pending_synthetic_events.is_empty());

        let finger = TouchPoint {
            state: TouchState::Start, abs: dvec2(5.0, 5.0), time: 0.0, uid: 1, rotation_angle: 0.0, force: 0.0,
            radius: dvec2(0.0, 0.0), handled: Default::default(), sweep_lock: Default::default(),
        };
        cx.fingers.process_touch_update_start(0.0, std::slice::from_ref(&finger));
        cx.fingers.capture_digit(crate::makepad_live_id::live_id_num!(touch, 1).into(), a, Area::Empty, 0.0, finger.abs);
        cx.set_key_focus_from_user(a);
        assert!(!cx.keyboard.has_physical_keyboard(), "a finger's tap on a field brings the soft keyboard back");
        assert!(cx.keyboard.should_show_renderstack_keyboard());
        assert!(
            matches!(cx.pending_synthetic_events.front(), Some(Event::PhysicalKeyboard(PhysicalKeyboardEvent { connected: false }))),
            "and the app hears that the hardware keyboard is gone"
        );

        cx.text_ime_was_dismissed();
        assert!(!cx.keyboard.should_show_renderstack_keyboard(), "dismissed by the user");
        cx.set_key_focus_from_user(a);
        cx.show_text_ime_with_config(a, caret, TextInputConfig::default());
        assert!(cx.keyboard.should_show_renderstack_keyboard(), "a new user focus raises it again");
    }
}
