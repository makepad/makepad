use {
    crate::{
        cx_draw::CxDraw,
        draw_list_2d::DrawList2d,
        glyph_capture::GlyphCapture,
        makepad_math::{Rect, Vec2d},
        makepad_platform::{DrawListId, DrawPassId, LiveId},
        makepad_script::ScriptNew,
        turtle::{AlignEntry, FinishedWalk, Turtle, Walk},
    },
    std::{ops::Deref, ops::DerefMut},
};

pub struct Cx2d<'a, 'b> {
    pub cx: &'b mut CxDraw<'a>,
    pub(crate) overlay_id: Option<DrawListId>,
    pub(crate) overlay_pass_id: Option<DrawPassId>,
    pub(crate) overlay_draw_depth: usize,
    /// How many popup-tier overlay lists are open in the chain (a dropdown in a modal is 2).
    pub(crate) overlay_popup_depth: usize,
    /// Increments once per overlay sub-list begun this frame; stamped onto the
    /// sub-list so the Overlay can composite in draw order.
    pub(crate) overlay_seq: u64,

    //pub (crate) overlay_sweep_lock: Option<Rc<RefCell<Area>>>,
    pub(crate) turtles: Vec<Turtle>,
    /// Emptied deferred-fill lists of finished turtles, for the next ones.
    pub(crate) fill_pool: Vec<Vec<crate::turtle::DeferredFill>>,
    pub(crate) finished_rows: Vec<usize>,
    pub(crate) finished_walks: Vec<FinishedWalk>,
    pub(crate) turtle_clips: Vec<(Vec2d, Vec2d)>,
    pub(crate) align_list: Vec<AlignEntry>,
    /// Draws in a row that used under a quarter of a grown align list ([`Cx2dScratch::trim`]).
    align_list_idle: u32,
    /// The open `push_clip_rect` clips, innermost last: each one's align-list index and the
    /// clip open inside it (see `Cx2d::open_clip`).
    pub(crate) clip_rects: Vec<(usize, (Vec2d, Vec2d))>,
    pub(crate) draw_call_parent_stack: Vec<u64>,
    pub(crate) draw_call_parent_next: u64,
    /// The wireframe used by the exploded z-layer view to give every turtle
    /// scope a visible frame. Built on first use so an app that never opens
    /// the mode never constructs it.
    pub(crate) sploded_hairline: Option<Box<crate::shader::draw_sploded_hairline::DrawSplodedHairline>>,
    /// Every frame emitted this draw, to suppress the concentric near-copies
    /// a widget's internal layout turtles produce.
    pub(crate) sploded_hairline_seen: Vec<Rect>,
    /// The exploded BODY pass, set by `SplodedStack::begin_scene`. Frames
    /// are emitted only into draw lists bound to THAT pass — the tweaker's
    /// panel and every popup are overlay lists bound to the flat window
    /// pass (even though they draw while the body is open) and must look
    /// exactly as they do with the mode off.
    pub sploded_scene: Option<DrawPassId>,
    /// Every text run drawn while a check is collecting them; `None` (and
    /// free) otherwise. See [`TextRunSink`].
    pub text_runs: Option<TextRunSink>,
    /// Text drawn as glyphs for a document writer; `None` when no capture is on.
    /// See [`GlyphCapture`].
    pub glyph_capture: Option<GlyphCapture>,
}

/// What a UI check reads back after a draw: where each text run was laid out
/// and how big it is. Switched on with `cx.text_runs = Some(Default::default())`
/// before the draw; a widget's draw wrapper sets `owner` to its uid around its
/// own draw, so a run is attributed to the innermost widget that was drawing.
#[derive(Default)]
pub struct TextRunSink {
    pub owner: u64,
    pub runs: Vec<TextRun>,
}

/// One drawn run of text, in the coordinates the draw used.
#[derive(Clone, Copy, Debug)]
pub struct TextRun {
    /// `WidgetUid` of the widget that was drawing, 0 for none.
    pub owner: u64,
    /// The laid-out text box as drawn (before any later alignment).
    pub rect: Rect,
    /// Em size of the first glyph in logical pixels, `font_scale` applied.
    pub font_size: f32,
    /// Capital height in logical pixels, 0 when the face has no capital.
    pub cap_height: f32,
    /// The layout cut the text short (ellipsis or line limit).
    pub truncated: bool,
    /// Ink colour as set on the draw.
    pub color: [f32; 4],
    /// The text draw's own area after the draw (`Area::Empty` for draws that
    /// do not report it). Its instances are the run's glyphs: a parent's
    /// alignment moves them after the draw, and each carries the clip it was
    /// drawn under, so the area is where the text ended up and what shows.
    pub area: crate::makepad_platform::Area,
    /// The box the walk allotted the text has no width or no height: the text
    /// is laid out and then given no room (a label hidden by a 0x0 walk).
    pub declared_empty: bool,
}

// Owned by the drawing context, so separate contexts and nested Cx2d draws
// cannot alias scratch storage. A finished draw returns its high-water capacity.
#[derive(Default)]
struct Cx2dScratch {
    turtles: Vec<Turtle>,
    fill_pool: Vec<Vec<crate::turtle::DeferredFill>>,
    finished_rows: Vec<usize>,
    finished_walks: Vec<FinishedWalk>,
    turtle_clips: Vec<(Vec2d, Vec2d)>,
    align_list: Vec<AlignEntry>,
    align_list_idle: u32,
    /// The [`Cx2dScratchPool::generation`] of the draw that last returned it.
    last_used: u64,
    clip_rects: Vec<(usize, (Vec2d, Vec2d))>,
    draw_call_parent_stack: Vec<u64>,
    sploded_hairline_seen: Vec<Rect>,
}

/// The align list a draw starts with (an entry is about 100 bytes): a few hundred entries make
/// most frames, and a bigger one grows the list, which the scratch then keeps.
const ALIGN_LIST_START: usize = 2048;
/// A grown align list over this many entries is cut back to what its draws use...
const ALIGN_LIST_KEPT: usize = 16384;
/// ...once this many draws in a row used under a quarter of it: content that shrank for good,
/// never a big and a small draw taking turns (which would grow it again every frame).
const ALIGN_LIST_IDLE_DRAWS: u32 = 240;

impl Cx2dScratch {
    /// After a draw that used `used` align entries: counts the draws a grown list sat mostly
    /// empty and cuts it back after [`ALIGN_LIST_IDLE_DRAWS`] of them. The list is empty.
    fn trim(&mut self, used: usize) {
        let capacity = self.align_list.capacity();
        if capacity <= ALIGN_LIST_KEPT || used >= capacity / 4 {
            self.align_list_idle = 0;
            return;
        }
        self.align_list_idle += 1;
        if self.align_list_idle >= ALIGN_LIST_IDLE_DRAWS {
            self.align_list.shrink_to(ALIGN_LIST_START.max(used.next_power_of_two()));
            self.align_list_idle = 0;
        }
    }
}

/// The scratch of finished draws, the last returned on top: a draw takes the top one, a draw
/// nested in it the next.
#[derive(Default)]
struct Cx2dScratchPool {
    scratch: Vec<Cx2dScratch>,
    /// Draws returned so far.
    generation: u64,
}

impl Cx2dScratchPool {
    fn take(&mut self) -> Cx2dScratch {
        self.scratch.pop().unwrap_or_default()
    }

    /// Returns a finished draw's scratch, `align_used` entries of its align list used
    /// ([`Cx2dScratch::trim`]). A scratch below the top sits out every draw that nests less
    /// deep, so its own count never moves: one no draw took for [`ALIGN_LIST_IDLE_DRAWS`] draws
    /// is cut back here, or a nesting depth reached once would keep its high water for good.
    fn put(&mut self, mut scratch: Cx2dScratch, align_used: usize) {
        scratch.trim(align_used);
        self.generation += 1;
        scratch.last_used = self.generation;
        for idle in &mut self.scratch {
            if idle.align_list.capacity() > ALIGN_LIST_KEPT
                && self.generation.saturating_sub(idle.last_used) >= ALIGN_LIST_IDLE_DRAWS as u64
            {
                idle.align_list.shrink_to(ALIGN_LIST_START);
                idle.align_list_idle = 0;
            }
        }
        self.scratch.push(scratch);
    }
}

impl Drop for Cx2d<'_, '_> {
    fn drop(&mut self) {
        let align_used = self.align_list.len();
        self.turtles.clear();
        self.finished_rows.clear();
        self.finished_walks.clear();
        self.turtle_clips.clear();
        self.align_list.clear();
        self.clip_rects.clear();
        self.draw_call_parent_stack.clear();
        self.sploded_hairline_seen.clear();
        let scratch = Cx2dScratch {
            turtles: std::mem::take(&mut self.turtles),
            fill_pool: std::mem::take(&mut self.fill_pool),
            finished_rows: std::mem::take(&mut self.finished_rows),
            finished_walks: std::mem::take(&mut self.finished_walks),
            turtle_clips: std::mem::take(&mut self.turtle_clips),
            align_list: std::mem::take(&mut self.align_list),
            align_list_idle: self.align_list_idle,
            last_used: 0,
            clip_rects: std::mem::take(&mut self.clip_rects),
            draw_call_parent_stack: std::mem::take(&mut self.draw_call_parent_stack),
            sploded_hairline_seen: std::mem::take(&mut self.sploded_hairline_seen),
        };
        self.cx.global::<Cx2dScratchPool>().put(scratch, align_used);
    }
}

/// Where the draw context's stacks stood when a host handed it to a guest
/// whose draw may not return — a module tile's root, drawn under
/// `catch_unwind`. [`Cx2d::unwind_to`] cuts them back to it: the turtles,
/// alignment, clips and parent chain the guest left open, the passes and
/// draw lists it began, the overlay scope it was inside — so the host's
/// own `end_*` calls pair again and the frame finishes. What the guest
/// already recorded into the current draw list stays for this frame; the
/// host redraws it.
#[derive(Clone, Copy, Debug)]
pub struct DrawUnwindMark {
    nav: Option<(DrawListId, usize)>,
    sploded_scene: Option<DrawPassId>,
    turtles: usize,
    finished_rows: usize,
    finished_walks: usize,
    turtle_clips: usize,
    align_list: usize,
    clip_rects: usize,
    draw_call_parent_stack: usize,
    pass_stack: usize,
    draw_list_stack: usize,
    overlay_id: Option<DrawListId>,
    overlay_pass_id: Option<DrawPassId>,
    overlay_draw_depth: usize,
    overlay_popup_depth: usize,
    overlay_seq: u64,
    nesting_depth: usize,
}

impl DrawUnwindMark {
    /// Every stack that has to pair — turtles, clips, the parent chain,
    /// passes, draw lists, the overlay scope, the nesting depth — stands
    /// where it did in `other`. What a frame accumulates until its root
    /// turtle ends (finished walks, alignment entries) is not a stack and
    /// is not compared.
    pub fn is_balanced_with(&self, other: &DrawUnwindMark) -> bool {
        self.turtles == other.turtles
            && self.sploded_scene == other.sploded_scene
            && self.turtle_clips == other.turtle_clips
            && self.clip_rects == other.clip_rects
            && self.draw_call_parent_stack == other.draw_call_parent_stack
            && self.pass_stack == other.pass_stack
            && self.draw_list_stack == other.draw_list_stack
            && self.overlay_id == other.overlay_id
            && self.overlay_pass_id == other.overlay_pass_id
            && self.overlay_draw_depth == other.overlay_draw_depth
            && self.overlay_popup_depth == other.overlay_popup_depth
            && self.nesting_depth == other.nesting_depth
    }
}

impl<'a, 'b> Cx2d<'a, 'b> {
    pub fn unwind_mark(&self) -> DrawUnwindMark {
        DrawUnwindMark {
            nav: self.nav_mark(),
            sploded_scene: self.sploded_scene,
            turtles: self.turtles.len(),
            finished_rows: self.finished_rows.len(),
            finished_walks: self.finished_walks.len(),
            turtle_clips: self.turtle_clips.len(),
            align_list: self.align_list.len(),
            clip_rects: self.clip_rects.len(),
            draw_call_parent_stack: self.draw_call_parent_stack.len(),
            pass_stack: self.cx.pass_stack.len(),
            draw_list_stack: self.cx.draw_list_stack.len(),
            overlay_id: self.overlay_id,
            overlay_pass_id: self.overlay_pass_id,
            overlay_draw_depth: self.overlay_draw_depth,
            overlay_popup_depth: self.overlay_popup_depth,
            overlay_seq: self.overlay_seq,
            nesting_depth: self.cx.cx.nesting_depth,
        }
    }

    /// Back to `mark`, dropping everything begun after it. Only ever deeper
    /// stacks are cut: a mark taken before a guest's draw is always at or
    /// below where the guest left them.
    pub fn unwind_to(&mut self, mark: DrawUnwindMark) {
        self.unwind_nav_to(mark.nav);
        self.sploded_scene = mark.sploded_scene;
        self.turtles.truncate(mark.turtles);
        self.finished_rows.truncate(mark.finished_rows);
        self.finished_walks.truncate(mark.finished_walks);
        self.turtle_clips.truncate(mark.turtle_clips);
        self.align_list.truncate(mark.align_list);
        self.clip_rects.truncate(mark.clip_rects);
        self.draw_call_parent_stack.truncate(mark.draw_call_parent_stack);
        self.cx.pass_stack.truncate(mark.pass_stack);
        self.cx.draw_list_stack.truncate(mark.draw_list_stack);
        self.overlay_id = mark.overlay_id;
        self.overlay_pass_id = mark.overlay_pass_id;
        self.overlay_draw_depth = mark.overlay_draw_depth;
        self.overlay_popup_depth = mark.overlay_popup_depth;
        self.overlay_seq = mark.overlay_seq;
        self.cx.cx.nesting_depth = mark.nesting_depth;
    }
}

impl<'a, 'b> Deref for Cx2d<'a, 'b> {
    type Target = CxDraw<'a>;
    fn deref(&self) -> &Self::Target {
        self.cx
    }
}
impl<'a, 'b> DerefMut for Cx2d<'a, 'b> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.cx
    }
}

impl<'a, 'b> Cx2d<'a, 'b> {
    pub fn new(cx: &'b mut CxDraw<'a>) -> Self {
        let mut scratch = cx.global::<Cx2dScratchPool>().take();
        scratch.turtle_clips.reserve(256usize.saturating_sub(scratch.turtle_clips.len()));
        scratch.finished_rows.reserve(256usize.saturating_sub(scratch.finished_rows.len()));
        scratch.finished_walks.reserve(256usize.saturating_sub(scratch.finished_walks.len()));
        scratch.turtles.reserve(64usize.saturating_sub(scratch.turtles.len()));
        scratch.align_list.reserve(ALIGN_LIST_START.saturating_sub(scratch.align_list.len()));
        scratch.draw_call_parent_stack.reserve(256);
        let mut draw_call_parent_stack = scratch.draw_call_parent_stack;
        // Root scope id.
        draw_call_parent_stack.push(1);
        Self {
            overlay_id: None,
            overlay_pass_id: None,
            overlay_draw_depth: 0,
            overlay_popup_depth: 0,
            overlay_seq: 0,
            cx,
            turtle_clips: scratch.turtle_clips,
            finished_rows: scratch.finished_rows,
            finished_walks: scratch.finished_walks,
            turtles: scratch.turtles,
            fill_pool: scratch.fill_pool,
            align_list: scratch.align_list,
            align_list_idle: scratch.align_list_idle,
            clip_rects: scratch.clip_rects,
            draw_call_parent_stack,
            draw_call_parent_next: 2,
            sploded_hairline: None,
            sploded_hairline_seen: scratch.sploded_hairline_seen,
            sploded_scene: None,
            text_runs: None,
            glyph_capture: None,
        }
    }

    /// Make `owner` the widget text runs are attributed to; returns the
    /// previous owner for [`Self::exit_text_owner`]. Free when no check is
    /// collecting.
    #[inline]
    pub fn enter_text_owner(&mut self, owner: u64) -> u64 {
        match self.text_runs.as_mut() {
            Some(sink) => std::mem::replace(&mut sink.owner, owner),
            None => 0,
        }
    }

    #[inline]
    pub fn exit_text_owner(&mut self, previous: u64) {
        if let Some(sink) = self.text_runs.as_mut() {
            sink.owner = previous;
        }
    }

    /// Make `uid` the widget the draws' instances are attributed to while a frame capture
    /// records owners (`Cx::draw_owners`); returns the previous one for
    /// [`Self::exit_draw_owner`]. Not called when nothing records.
    #[inline]
    pub fn enter_draw_owner(&mut self, uid: u64) -> u64 {
        match self.draw_owners.as_mut() {
            Some(o) => std::mem::replace(&mut o.current, uid),
            None => 0,
        }
    }

    #[inline]
    pub fn exit_draw_owner(&mut self, previous: u64) {
        if let Some(o) = self.draw_owners.as_mut() {
            o.current = previous;
        }
    }

    pub fn is_drawing_overlay(&self) -> bool {
        self.overlay_draw_depth > 0
    }

    /// Whether this draw has an overlay to hang popups on: a window's draw does, a bare pass
    /// (a test's, or an offscreen one) may not.
    pub fn has_overlay(&self) -> bool {
        self.overlay_id.is_some()
    }

    /// Draw one turtle scope's wireframe frame, while — and only while — the
    /// exploded z-layer view is up.
    ///
    /// A parent whose children fill it completely has no pixels of its own in
    /// flat 2D; in the exploded view its plane would be an invisible gap. This
    /// gives every nesting level a frame to see, and to click.
    ///
    /// Costs nothing when the mode is off: one bool test, and the wireframe is
    /// never even constructed.
    pub(crate) fn draw_sploded_hairline(&mut self, rect: Rect) {
        let Some(scene_pass) = self.sploded_scene else {
            return;
        };
        if !self.cx.sploded_hairlines_active() {
            return;
        }
        if rect.size.x < 1.0 || rect.size.y < 1.0 {
            return;
        }
        let Some(list_id) = self.draw_list_stack.last() else {
            return;
        };
        // Only the body explodes: a turtle closing inside an overlay list
        // (panel, popup) draws on the window pass and gets no frame.
        if self.cx.draw_lists[*list_id].draw_pass_id != Some(scene_pass) {
            return;
        }
        // A widget nests several layout turtles that resolve to nearly the
        // same rect, so drawing one frame per turtle stacks concentric copies
        // a couple of pixels apart. At any readable stroke weight those
        // compound into a solid slab — which breaks the mode's whole point,
        // because a solid plane has to mean the APP painted there. One frame
        // per distinct rect keeps every container visible and every plane
        // honest.
        let level = self.cx.nesting_depth as f32;
        const NEAR: f64 = 3.0;
        if self.sploded_hairline_seen.iter().any(|s| {
            (s.pos.x - rect.pos.x).abs() < NEAR
                && (s.pos.y - rect.pos.y).abs() < NEAR
                && (s.size.x - rect.size.x).abs() < NEAR
                && (s.size.y - rect.size.y).abs() < NEAR
        }) {
            return;
        }
        self.sploded_hairline_seen.push(rect);
        if self.sploded_hairline.is_none() {
            // `script_new_with_default` — not `script_new` — because the
            // registered type default is where the shader binding lives.
            let hairline = self.cx.with_vm(|vm| {
                crate::shader::draw_sploded_hairline::DrawSplodedHairline::script_new_with_default(
                    vm,
                )
            });
            if hairline.draw_vars.draw_shader_id.is_none() {
                crate::makepad_platform::error!(
                    "sploded hairline: shader did not bind; scope frames disabled"
                );
            }
            self.sploded_hairline = Some(Box::new(hairline));
        }
        let mut hairline = self.sploded_hairline.take().unwrap();
        hairline.draw_scope(self, rect, level);
        self.sploded_hairline = Some(hairline);
    }

    #[inline]
    pub fn push_draw_call_parent(&mut self) {
        let id = self.draw_call_parent_next;
        self.draw_call_parent_next = self.draw_call_parent_next.wrapping_add(1).max(2);
        self.draw_call_parent_stack.push(id);
    }

    #[inline]
    pub fn pop_draw_call_parent(&mut self) {
        if self.draw_call_parent_stack.len() > 1 {
            self.draw_call_parent_stack.pop();
        }
    }

    #[inline]
    fn pack_draw_call_group(base: u64, lane: u8) -> LiveId {
        LiveId((base << 8) | lane as u64)
    }

    #[inline]
    pub fn draw_call_group_parent(&self) -> LiveId {
        let len = self.draw_call_parent_stack.len();
        let id = if len >= 2 {
            self.draw_call_parent_stack[len - 2]
        } else {
            self.draw_call_parent_stack[0]
        };
        LiveId(id)
    }

    #[inline]
    pub fn draw_call_group_current(&self) -> LiveId {
        LiveId(*self.draw_call_parent_stack.last().unwrap_or(&1))
    }

    #[inline]
    pub fn draw_call_group_background(&self) -> LiveId {
        let len = self.draw_call_parent_stack.len();
        let base = if len >= 2 {
            self.draw_call_parent_stack[len - 2]
        } else {
            self.draw_call_parent_stack[0]
        };
        Self::pack_draw_call_group(base, 0)
    }

    #[inline]
    pub fn draw_call_group_content(&self) -> LiveId {
        let len = self.draw_call_parent_stack.len();
        if len >= 2 {
            // Content of child scopes share a common lane under their parent.
            let base = self.draw_call_parent_stack[len - 2];
            return Self::pack_draw_call_group(base, 1);
        }
        // Top-level content stays in lane 0 so it does not merge with child-content lane 1.
        Self::pack_draw_call_group(self.draw_call_parent_stack[0], 0)
    }

    pub fn will_redraw(&self, draw_list_2d: &mut DrawList2d, walk: Walk) -> bool {
        // ok so we need to check if our turtle position has changed since last time.
        // if it did, we redraw
        let rect = self.peek_walk_turtle(walk);
        // Every instance bakes in its clip, so a list that didn't move still has to redraw
        // when a parent's clip did (like a scroll view that shrinks as a bar slides in under it).
        let clip = self.turtle_clip();
        if draw_list_2d.dirty_check_rect != rect || draw_list_2d.dirty_check_clip != clip {
            draw_list_2d.dirty_check_rect = rect;
            draw_list_2d.dirty_check_clip = clip;
            return true;
        }
        self.draw_event
            .draw_list_will_redraw(self, draw_list_2d.draw_list.id())
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    /// A draw scratch's align list starts small; once grown it stays while big draws come back,
    /// and is cut back to what its draws use only after a long run of small ones.
    #[test]
    fn a_grown_align_list_is_cut_back_only_after_a_long_idle_run() {
        let mut scratch = Cx2dScratch::default();
        scratch.align_list.reserve(ALIGN_LIST_START);
        for _ in 0..ALIGN_LIST_IDLE_DRAWS * 2 { scratch.trim(10); }
        assert!(scratch.align_list.capacity() >= ALIGN_LIST_START, "the start size is never cut");
        scratch.align_list.reserve(65536);
        let grown = scratch.align_list.capacity();
        for draw in 0..ALIGN_LIST_IDLE_DRAWS * 3 {
            scratch.trim(if draw % 2 == 1 { 40000 } else { 100 });
        }
        assert_eq!(scratch.align_list.capacity(), grown, "big and small draws taking turns keep it");
        for _ in 0..ALIGN_LIST_IDLE_DRAWS - 1 { scratch.trim(3000); }
        assert_eq!(scratch.align_list.capacity(), grown, "not cut before the idle run is over");
        scratch.trim(3000);
        let cut = scratch.align_list.capacity();
        assert!((4096..grown / 4).contains(&cut), "cut back to what the draws use: {cut} of {grown}");
    }

    /// A nested draw's scratch returns first and lies below the outer one's: while every frame
    /// nests it keeps its grown align list; once frames stop nesting, it is cut back after
    /// [`ALIGN_LIST_IDLE_DRAWS`] draws returned without it, and not before.
    #[test]
    fn a_buried_nested_scratch_is_cut_back_once_frames_stop_nesting() {
        let mut pool = Cx2dScratchPool::default();
        let nested_frame = |pool: &mut Cx2dScratchPool| {
            let outer = pool.take();
            let mut inner = pool.take();
            inner.align_list.reserve(65536);
            pool.put(inner, 40000);
            pool.put(outer, 100);
        };
        let outer_frame = |pool: &mut Cx2dScratchPool| {
            let outer = pool.take();
            pool.put(outer, 100);
        };
        let buried = |pool: &Cx2dScratchPool| pool.scratch[0].align_list.capacity();
        nested_frame(&mut pool);
        let grown = buried(&pool);
        assert!(grown > ALIGN_LIST_KEPT && pool.scratch.len() == 2);
        for _ in 0..ALIGN_LIST_IDLE_DRAWS * 2 { nested_frame(&mut pool); }
        assert_eq!(buried(&pool), grown, "a depth every frame nests to keeps its list");
        // the last nested frame's outer draw was the first returned without the inner scratch
        for _ in 0..ALIGN_LIST_IDLE_DRAWS - 2 { outer_frame(&mut pool); }
        assert_eq!(buried(&pool), grown, "kept until ALIGN_LIST_IDLE_DRAWS draws went by without it");
        outer_frame(&mut pool);
        assert!(buried(&pool) <= ALIGN_LIST_START, "cut back once they had: {} of {grown}", buried(&pool));
        assert_eq!(pool.scratch.len(), 2, "the scratch itself stays for the next nested draw");
    }
}
