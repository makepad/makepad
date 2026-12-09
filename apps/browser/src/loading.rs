//! Chrome-authentic loading indicators: the 2.5px top progress bar beneath the
//! toolbar and the GPU-SDF circular spinner rendered in loading tabs.
//!
//! Both visuals are driven strictly by `NextFrame` only while an active load
//! (or completion fade) is in flight — neither shader reads `draw_pass.time`,
//! so idle pages and tabs cost zero frames and zero redraws.

use crate::tabs::TabId;
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    // GPU-SDF circular arc spinner drawn in place of a tab's favicon/globe
    // while that tab is loading. Driven by `phase` from `TabStrip`'s NextFrame
    // loop so idle tabs never repaint.
    set_type_default() do #(DrawTabSpinner::script_shader(vm)) {
        ..mod.draw.DrawQuad
        phase: 0.0
        active: 1.0
        color_active: uniform(mod.browser_theme.omnibox_ring)
        color_inactive: uniform(mod.browser_theme.tab_text_inactive)
        stroke_width: uniform(1.8)
        pixel: fn() {
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            let c = self.rect_size * 0.5
            let r = max(min(c.x, c.y) - self.stroke_width * 0.5 - 0.8, 1.5)
            let rot = self.phase * 1.35 * 2.0 * PI
            let breathe = 0.5 - 0.5 * cos(self.phase * 3.1)
            let arc_len = mix(0.28, 0.78, breathe) * 2.0 * PI
            sdf.arc_round_caps(c.x, c.y, r, rot, rot + arc_len, self.stroke_width)
            let col = mix(self.color_inactive, self.color_active, self.active)
            sdf.fill(col)
            return sdf.result
        }
    }

    // 2.5px Chrome-style accent progress bar with a subtle specular shimmer
    // gliding across the filled span while a navigation is in flight.
    set_type_default() do #(DrawLoadingBar::script_shader(vm)) {
        ..mod.draw.DrawQuad
        progress: 0.0
        opacity: 0.0
        sweep: -1.0
        color: uniform(mod.browser_theme.omnibox_ring)
        pixel: fn() {
            let w = max(self.rect_size.x, 1.0)
            let x = self.pos.x
            let bar_end = clamp(self.progress, 0.0, 1.0)
            let px = 1.0 / w
            var fill_mask = 0.0
            if bar_end > 0.0001 {
                let e0 = max(bar_end - px, 0.0)
                let e1 = max(bar_end + px, e0 + 0.0001)
                fill_mask = 1.0 - smoothstep(e0, e1, x)
            }
            var boost = 0.0
            if self.sweep >= 0.0 && bar_end > 0.02 {
                let head = mix(-0.22, bar_end + 0.22, self.sweep)
                let dist = abs(x - head)
                boost = (1.0 - smoothstep(0.0, 0.18, dist)) * 0.42
            }
            let tip = (1.0 - smoothstep(0.0, 0.03, abs(x - bar_end))) * fill_mask * 0.25
            let rgb = mix(self.color.rgb, vec3(1.0, 1.0, 1.0), min(boost + tip, 0.6))
            let fill_a = fill_mask * self.color.a * self.opacity
            let track_a = (1.0 - fill_mask) * self.color.a * 0.14 * self.opacity
            return Pal.premul(vec4(rgb, fill_a + track_a))
        }
    }

    mod.widgets.LoadingBarBase = #(LoadingBar::register_widget(vm))

    mod.widgets.LoadingBar = set_type_default() do mod.widgets.LoadingBarBase{
        width: Fill
        height: 2.5
        draw_bar +: {
            color: uniform(mod.browser_theme.omnibox_ring)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawTabSpinner {
    #[deref]
    pub draw_super: DrawQuad,
    #[live]
    pub phase: f32,
    #[live]
    pub active: f32,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLoadingBar {
    #[deref]
    pub draw_super: DrawQuad,
    #[live]
    pub progress: f32,
    #[live]
    pub opacity: f32,
    #[live]
    pub sweep: f32,
}

/// Lifecycle phase of [`LoadingBar`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoadingBarPhase {
    #[default]
    Idle,
    Loading,
    Completing,
    Fading,
}

#[derive(Script, ScriptHook, Widget)]
pub struct LoadingBar {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[rust]
    area: Area,
    #[live]
    draw_bar: DrawLoadingBar,
    #[rust]
    phase: LoadingBarPhase,
    #[rust]
    progress: f64,
    #[rust]
    opacity: f64,
    #[rust]
    sweep: f64,
    #[rust]
    phase_elapsed: f64,
    #[rust]
    last_tick: Option<f64>,
    #[rust]
    next_frame: NextFrame,
    #[rust]
    tracked_tab: Option<TabId>,
    #[rust]
    tracked_loading: bool,
    #[rust]
    tracked_nav_gen: u64,
}

impl LoadingBar {
    const INITIAL_PROGRESS: f64 = 0.08;
    const TRICKLE_CAP: f64 = 0.90;
    const TRICKLE_RATE: f64 = 0.85;
    const SWEEP_SPEED: f64 = 0.85;
    const COMPLETE_DURATION: f64 = 0.14;
    const FADE_DURATION: f64 = 0.18;

    #[cfg(test)]
    pub fn phase(&self) -> LoadingBarPhase {
        self.phase
    }

    #[cfg(test)]
    pub fn progress(&self) -> f64 {
        self.progress
    }

    #[cfg(test)]
    pub fn opacity(&self) -> f64 {
        self.opacity
    }

    #[cfg(test)]
    pub fn is_animating(&self) -> bool {
        self.phase != LoadingBarPhase::Idle
    }

    /// Immediately show the bar at its initial 8% kick and begin trickling.
    pub fn restart(&mut self, cx: &mut Cx) {
        self.phase = LoadingBarPhase::Loading;
        self.progress = Self::INITIAL_PROGRESS;
        self.opacity = 1.0;
        self.sweep = 0.0;
        self.phase_elapsed = 0.0;
        self.last_tick = None;
        self.ensure_next_frame(cx);
        self.redraw(cx);
    }

    /// Finish a load cleanly: glide to 100%, then fade out to [`LoadingBarPhase::Idle`].
    pub fn complete(&mut self, cx: &mut Cx) {
        if matches!(
            self.phase,
            LoadingBarPhase::Idle | LoadingBarPhase::Completing | LoadingBarPhase::Fading
        ) {
            return;
        }
        self.phase = LoadingBarPhase::Completing;
        self.phase_elapsed = 0.0;
        self.last_tick = None;
        self.ensure_next_frame(cx);
        self.redraw(cx);
    }

    /// Fade out from the current progress when the user stops a load.
    pub fn cancel(&mut self, cx: &mut Cx) {
        self.tracked_loading = false;
        if self.phase == LoadingBarPhase::Idle {
            return;
        }
        self.phase = LoadingBarPhase::Fading;
        self.phase_elapsed = 0.0;
        self.last_tick = None;
        self.ensure_next_frame(cx);
        self.redraw(cx);
    }

    /// Hide immediately without a completion sweep (used when switching to an idle tab).
    pub fn reset(&mut self, cx: &mut Cx) {
        let was_active = self.phase != LoadingBarPhase::Idle;
        self.phase = LoadingBarPhase::Idle;
        self.progress = 0.0;
        self.opacity = 0.0;
        self.sweep = -1.0;
        self.phase_elapsed = 0.0;
        self.last_tick = None;
        self.next_frame = NextFrame::default();
        if was_active {
            self.redraw(cx);
        }
    }

    /// Reconcile the bar with the active tab's loading state and navigation generation.
    pub fn sync_tab(
        &mut self,
        cx: &mut Cx,
        tab: Option<TabId>,
        loading: bool,
        nav_generation: u64,
    ) {
        let tab_changed = tab != self.tracked_tab;
        let was_loading = self.tracked_loading;
        let nav_restarted = !tab_changed && loading && nav_generation != self.tracked_nav_gen;
        self.tracked_tab = tab;
        self.tracked_loading = loading;
        self.tracked_nav_gen = nav_generation;

        if tab_changed {
            if loading {
                self.restart(cx);
            } else {
                self.reset(cx);
            }
            return;
        }
        if loading {
            if !was_loading || nav_restarted || self.phase != LoadingBarPhase::Loading {
                self.restart(cx);
            }
        } else if was_loading || self.phase == LoadingBarPhase::Loading {
            self.complete(cx);
        }
    }

    /// Advance one animation step by `dt` seconds. Returns `true` if another frame is needed.
    pub fn step(&mut self, dt: f64) -> bool {
        let dt = dt.clamp(0.0, 0.1);
        match self.phase {
            LoadingBarPhase::Idle => false,
            LoadingBarPhase::Loading => {
                let room = (Self::TRICKLE_CAP - self.progress).max(0.0);
                self.progress += room * (1.0 - (-Self::TRICKLE_RATE * dt).exp());
                self.sweep = (self.sweep + dt * Self::SWEEP_SPEED) % 1.0;
                self.opacity = 1.0;
                true
            }
            LoadingBarPhase::Completing => {
                self.phase_elapsed += dt;
                let chase = 1.0 - (-dt / 0.045).exp();
                self.progress += (1.0 - self.progress) * chase;
                self.sweep = -1.0;
                if self.phase_elapsed >= Self::COMPLETE_DURATION || self.progress >= 0.995 {
                    self.progress = 1.0;
                    self.phase = LoadingBarPhase::Fading;
                    self.phase_elapsed = 0.0;
                }
                true
            }
            LoadingBarPhase::Fading => {
                self.phase_elapsed += dt;
                let t = (self.phase_elapsed / Self::FADE_DURATION).clamp(0.0, 1.0);
                self.opacity = 1.0 - t;
                self.sweep = -1.0;
                if t >= 1.0 {
                    self.phase = LoadingBarPhase::Idle;
                    self.progress = 0.0;
                    self.opacity = 0.0;
                    self.phase_elapsed = 0.0;
                    self.last_tick = None;
                    return false;
                }
                true
            }
        }
    }

    fn ensure_next_frame(&mut self, cx: &mut Cx) {
        if !cx.next_frame_is_pending(self.next_frame) {
            self.next_frame = cx.new_next_frame();
        }
    }
}

impl Widget for LoadingBar {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if let Some(ne) = self.next_frame.is_event(event) {
            if self.phase == LoadingBarPhase::Idle {
                self.last_tick = None;
                self.next_frame = NextFrame::default();
                return;
            }
            let dt = self
                .last_tick
                .map(|prev| (ne.time - prev).clamp(0.0, 0.1))
                .unwrap_or(1.0 / 60.0);
            self.last_tick = Some(ne.time);
            if self.step(dt) {
                self.next_frame = cx.new_next_frame();
            } else {
                self.next_frame = NextFrame::default();
            }
            self.redraw(cx);
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle_with_area(&mut self.area, walk);
        if self.phase != LoadingBarPhase::Idle
            && self.opacity > 0.001
            && rect.size.x > 0.5
            && rect.size.y > 0.5
        {
            self.draw_bar.progress = self.progress as f32;
            self.draw_bar.opacity = self.opacity as f32;
            self.draw_bar.sweep = if self.phase == LoadingBarPhase::Loading {
                self.sweep as f32
            } else {
                -1.0
            };
            self.draw_bar.draw_abs(cx, rect);
        }
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cx_and_bar() -> (Cx, crate::App) {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        (cx, app)
    }

    #[test]
    fn loading_bar_starts_immediately_trickles_completes_and_idles() {
        let (mut cx, app) = test_cx_and_bar();
        let widget = app.ui.widget(&cx, ids!(loading_bar));
        let mut bar = widget.borrow_mut::<LoadingBar>().expect("LoadingBar mounted");

        assert_eq!(bar.phase(), LoadingBarPhase::Idle);
        assert!(!bar.is_animating());

        // Starting a load shows initial progress on frame 0.
        bar.sync_tab(&mut cx, Some(TabId(1)), true, 1);
        assert_eq!(bar.phase(), LoadingBarPhase::Loading);
        assert!(bar.progress() >= 0.08 && bar.progress() < 0.2);
        assert_eq!(bar.opacity(), 1.0);
        assert!(cx.next_frame_is_pending(bar.next_frame));

        // Trickling advances smoothly without crossing the cap.
        for _ in 0..40 {
            assert!(bar.step(0.05));
        }
        assert!(bar.progress() > 0.7 && bar.progress() <= 0.90);

        // Finishing sweeps to 1.0, then fades to Idle and stops requesting frames.
        bar.sync_tab(&mut cx, Some(TabId(1)), false, 1);
        assert_eq!(bar.phase(), LoadingBarPhase::Completing);
        let mut steps = 0;
        while bar.step(0.05) {
            steps += 1;
            assert!(steps < 50, "loading bar must reach Idle promptly");
        }
        assert_eq!(bar.phase(), LoadingBarPhase::Idle);
        assert_eq!(bar.opacity(), 0.0);
        assert!(!bar.is_animating());
    }

    #[test]
    fn loading_bar_tab_switch_and_cancel_behave_cleanly() {
        let (mut cx, app) = test_cx_and_bar();
        let widget = app.ui.widget(&cx, ids!(loading_bar));
        let mut bar = widget.borrow_mut::<LoadingBar>().expect("LoadingBar mounted");

        // Active tab 1 is loading; switching to idle tab 2 resets immediately without a completion flash.
        bar.sync_tab(&mut cx, Some(TabId(1)), true, 1);
        bar.step(0.1);
        bar.sync_tab(&mut cx, Some(TabId(2)), false, 1);
        assert_eq!(bar.phase(), LoadingBarPhase::Idle);
        assert_eq!(bar.opacity(), 0.0);

        // Switching back to loading tab 1 resumes loading immediately.
        bar.sync_tab(&mut cx, Some(TabId(1)), true, 1);
        assert_eq!(bar.phase(), LoadingBarPhase::Loading);

        // A new navigation on an already-loading tab restarts progress from the initial kick.
        for _ in 0..20 {
            bar.step(0.05);
        }
        let mid = bar.progress();
        assert!(mid > 0.4);
        bar.sync_tab(&mut cx, Some(TabId(1)), true, 2);
        assert_eq!(bar.phase(), LoadingBarPhase::Loading);
        assert!(bar.progress() < mid);

        // Cancelling fades out cleanly without shooting to 1.0.
        let before_cancel = bar.progress();
        bar.cancel(&mut cx);
        assert_eq!(bar.phase(), LoadingBarPhase::Fading);
        assert!(bar.step(0.05));
        assert!((bar.progress() - before_cancel).abs() < 1e-6);
        assert!(bar.opacity() < 1.0);
        while bar.step(0.05) {}
        assert_eq!(bar.phase(), LoadingBarPhase::Idle);
    }

    #[test]
    fn tab_strip_spinner_animates_only_while_loading() {
        use crate::chrome::TabStrip;
        use crate::tabs::TabSummary;

        let (mut cx, app) = test_cx_and_bar();
        let strip_ref = app.ui.widget(&cx, ids!(tab_strip));
        let mut strip = strip_ref.borrow_mut::<TabStrip>().expect("TabStrip mounted");

        // Idle tabs request zero frames.
        strip.set_tabs(
            &mut cx,
            vec![TabSummary {
                id: TabId(1),
                title: "Idle".into(),
                loading: false,
                active: true,
                favicon: None,
                capture: Default::default(), speaker: false, muted: false,
            }],
        );
        assert!(!strip.any_loading());
        let (phase0, frame0) = strip.spinner_state();
        assert!(!cx.next_frame_is_pending(frame0));

        // Marking a tab loading immediately schedules a NextFrame and advances spinner phase.
        strip.set_tabs(
            &mut cx,
            vec![TabSummary {
                id: TabId(1),
                title: "Loading".into(),
                loading: true,
                active: true,
                favicon: None,
                capture: Default::default(), speaker: false, muted: false,
            }],
        );
        assert!(strip.any_loading());
        let (_, frame1) = strip.spinner_state();
        assert!(cx.next_frame_is_pending(frame1));

        let ev = Event::NextFrame(NextFrameEvent {
            frame: 1,
            time: 0.1,
            set: [frame1].into_iter().collect(),
        });
        strip.handle_event(&mut cx, &ev, &mut Scope::empty());
        let (phase1, frame2) = strip.spinner_state();
        assert!(phase1 > phase0, "spinner phase should advance while loading");
        assert!(cx.next_frame_is_pending(frame2), "next frame should stay chained while loading");

        // Once loading ends, no further frames are scheduled even if an old NextFrame arrives.
        strip.set_tabs(
            &mut cx,
            vec![TabSummary {
                id: TabId(1),
                title: "Done".into(),
                loading: false,
                active: true,
                favicon: None,
                capture: Default::default(), speaker: false, muted: false,
            }],
        );
        assert!(!strip.any_loading());
        let (_, frame_idle) = strip.spinner_state();
        assert!(!cx.next_frame_is_pending(frame_idle));
    }
}
