//! Chrome-authentic loading indicators: the 2.5px top progress bar beneath the
//! toolbar and the GPU-SDF circular spinner rendered in loading tabs.
//!
//! A load is animated by [`LoadTicker`]s on one clock: not at all while it is short, and then at a
//! pace that leaves the machine to the page. Only the completion fade runs at the display's rate. Neither
//! shader reads `draw_pass.time`, so idle pages and tabs cost zero frames and zero redraws.

use crate::tabs::TabId;
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    // GPU-SDF circular arc spinner drawn in place of a tab's favicon/globe
    // while that tab is loading. Driven by `phase` from `TabStrip`'s ticker, so
    // idle tabs never repaint.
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

/// How long a load stays still, as most are over by then, and the time between two beats after.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Pace {
    pub delay: f64,
    pub period: f64,
}

impl Pace {
    pub const FULL: Self = Self { delay: 0.15, period: 0.04 };
    /// For a small tile GPU, where every beat costs a whole pass of the window.
    pub const SMALL: Self = Self { delay: 0.28, period: 0.1 };

    fn of(cx: &Cx) -> Self { Self::for_gpu(cx.prefers_sdf_text()) }

    #[cfg(not(test))]
    fn for_gpu(small: bool) -> Self { if small { Self::SMALL } else { Self::FULL } }
    #[cfg(test)]
    fn for_gpu(small: bool) -> Self { if small || tests::SMALL_GPU.get() { Self::SMALL } else { Self::FULL } }
}

/// The one timer behind every [`LoadTicker`], so that all of them move in the same frame. The
/// first ticker a beat reaches sets the next; a beat that finds none running is the last.
#[derive(Default)]
struct LoadClock {
    timer: Timer,
    /// When the timer fires, in seconds since the app started.
    due: f64,
    /// The timer of the beat being handed round.
    beat: u64,
}

impl LoadClock {
    fn set(cx: &mut Cx, wait: f64) {
        let (timer, due) = (cx.start_timeout(wait), cx.seconds_since_app_start() + wait);
        let clock = cx.global::<Self>();
        (clock.timer, clock.due) = (timer, due);
    }

    /// Whether the timer `id` that fired is this beat's.
    fn beats(cx: &mut Cx, id: u64) -> bool {
        let clock = cx.global::<Self>();
        if clock.timer.0 == id {
            clock.beat = id;
            let period = Pace::of(cx).period;
            Self::set(cx, period);
        }
        cx.global::<Self>().beat == id
    }
}

/// Paces one animation of a load that lasts, on the beats of the [`LoadClock`].
#[derive(Default)]
pub(crate) struct LoadTicker {
    running: bool,
    /// Beats that come too early for this load.
    skip: u32,
    /// The time to the next tick, as planned.
    wait: f64,
    last: Option<f64>,
}

impl LoadTicker {
    /// Ticks for a load that began `elapsed` seconds ago.
    pub fn start(&mut self, cx: &mut Cx, elapsed: f64) {
        let pace = Pace::of(cx);
        let delay = (pace.delay - elapsed).max(pace.period);
        let now = cx.seconds_since_app_start();
        let next = cx.global::<LoadClock>().due - now;
        *self = if next > 0.0 {
            let skip = ((delay - next) / pace.period).round().max(0.0);
            Self { running: true, skip: skip as u32, wait: next + skip * pace.period, last: None }
        } else {
            LoadClock::set(cx, delay);
            Self { running: true, skip: 0, wait: delay, last: None }
        };
    }

    pub fn stop(&mut self) { *self = Self::default(); }

    pub fn running(&self) -> bool { self.running }

    /// The seconds since the last tick when `event` is the next one.
    pub fn tick(&mut self, cx: &mut Cx, event: &Event) -> Option<f64> {
        let Event::Timer(timer) = event else { return None };
        if !self.running || !LoadClock::beats(cx, timer.timer_id) { return None; }
        if self.skip > 0 {
            self.skip -= 1;
            return None;
        }
        let dt = self.last.zip(timer.time).map_or(self.wait, |(last, now)| now - last);
        (self.last, self.wait) = (timer.time, Pace::of(cx).period);
        Some(dt)
    }

    /// The clock's next beat.
    #[cfg(test)]
    pub fn event(cx: &mut Cx, time: f64) -> Event {
        Event::Timer(TimerEvent { time: Some(time), timer_id: cx.global::<LoadClock>().timer.0 })
    }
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
    /// How long the load shown stays still.
    #[rust]
    still: f64,
    #[rust]
    phase_elapsed: f64,
    #[rust]
    last_tick: Option<f64>,
    #[rust]
    next_frame: NextFrame,
    #[rust]
    ticker: LoadTicker,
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

    /// How far a load is shown `elapsed` seconds after it began: an 8% kick, then ever slower
    /// towards the cap. Only time counts, so any moment of any tab's load can be shown at once.
    fn progress_at(elapsed: f64) -> f64 {
        Self::INITIAL_PROGRESS + (Self::TRICKLE_CAP - Self::INITIAL_PROGRESS) * (1.0 - (-Self::TRICKLE_RATE * elapsed).exp())
    }

    /// Shows a load that began `elapsed` seconds ago.
    fn show_load(&mut self, cx: &mut Cx, elapsed: f64) {
        self.phase = LoadingBarPhase::Loading;
        self.opacity = 1.0;
        self.still = Pace::of(cx).delay;
        self.load_to(elapsed.max(0.0));
        self.next_frame = NextFrame::default();
        self.ticker.start(cx, elapsed);
        self.redraw(cx);
    }

    fn load_to(&mut self, elapsed: f64) {
        self.phase_elapsed = elapsed;
        self.progress = Self::progress_at(elapsed);
        let swept = elapsed - self.still;
        self.sweep = if swept < 0.0 { -1.0 } else { (swept * Self::SWEEP_SPEED).fract() };
    }

    /// Finish a load cleanly: glide to 100%, then fade out to [`LoadingBarPhase::Idle`].
    pub fn complete(&mut self, cx: &mut Cx) {
        if matches!(
            self.phase,
            LoadingBarPhase::Idle | LoadingBarPhase::Completing | LoadingBarPhase::Fading
        ) {
            return;
        }
        // A small GPU spares a load that never moved its ending too.
        if self.sweep < 0.0 && Pace::of(cx) == Pace::SMALL { return self.reset(cx); }
        self.phase = LoadingBarPhase::Completing;
        self.animate_ending(cx);
        self.redraw(cx);
    }

    /// Fade out from the current progress when the user stops a load.
    pub fn cancel(&mut self, cx: &mut Cx) {
        self.tracked_loading = false;
        if self.phase == LoadingBarPhase::Idle {
            return;
        }
        self.phase = LoadingBarPhase::Fading;
        self.animate_ending(cx);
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
        self.ticker.stop();
        if was_active {
            self.redraw(cx);
        }
    }

    /// Shows the active tab's load, which began `elapsed` seconds ago. Another tab's load shows
    /// where it is, and one that ended unseen shows nothing.
    pub fn sync_tab(
        &mut self,
        cx: &mut Cx,
        tab: Option<TabId>,
        loading: bool,
        nav_generation: u64,
        elapsed: f64,
    ) {
        let tab_changed = tab != self.tracked_tab;
        let was_loading = self.tracked_loading;
        let nav_restarted = !tab_changed && loading && nav_generation != self.tracked_nav_gen;
        self.tracked_tab = tab;
        self.tracked_loading = loading;
        self.tracked_nav_gen = nav_generation;

        if tab_changed {
            if loading {
                self.show_load(cx, elapsed);
            } else {
                self.reset(cx);
            }
            return;
        }
        if loading {
            if nav_restarted || self.phase != LoadingBarPhase::Loading {
                self.show_load(cx, elapsed);
            }
        } else if was_loading || self.phase == LoadingBarPhase::Loading {
            self.complete(cx);
        }
    }

    /// Advance one animation step by `dt` seconds. Returns `true` if another frame is needed.
    pub fn step(&mut self, dt: f64) -> bool {
        // A late frame never skips an ending; a load is always where its time puts it.
        let ending = dt.clamp(0.0, 0.1);
        match self.phase {
            LoadingBarPhase::Idle => false,
            LoadingBarPhase::Loading => {
                self.load_to(self.phase_elapsed + dt.max(0.0));
                true
            }
            LoadingBarPhase::Completing => {
                self.phase_elapsed += ending;
                let chase = 1.0 - (-ending / 0.045).exp();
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
                self.phase_elapsed += ending;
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

    fn animate_ending(&mut self, cx: &mut Cx) {
        self.phase_elapsed = 0.0;
        self.last_tick = None;
        self.ticker.stop();
        if !cx.next_frame_is_pending(self.next_frame) {
            self.next_frame = cx.new_next_frame();
        }
    }
}

impl Widget for LoadingBar {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if let Some(dt) = self.ticker.tick(cx, event) {
            self.step(dt);
            self.redraw(cx);
        }
        if let Some(ne) = self.next_frame.is_event(event) {
            if self.phase == LoadingBarPhase::Idle {
                self.last_tick = None;
                self.next_frame = NextFrame::default();
                return;
            }
            let dt = self
                .last_tick
                .map(|prev| ne.time - prev)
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
        bar.sync_tab(&mut cx, Some(TabId(1)), true, 1, 0.0);
        assert_eq!(bar.phase(), LoadingBarPhase::Loading);
        assert!(bar.progress() >= 0.08 && bar.progress() < 0.2);
        assert_eq!(bar.opacity(), 1.0);
        assert!(bar.ticker.running() && !cx.next_frame_is_pending(bar.next_frame));

        // It stays still at first, then shimmers and grows at the ticker's pace.
        assert_eq!((bar.sweep, bar.ticker.wait), (-1.0, Pace::FULL.delay));
        let tick = LoadTicker::event(&mut cx, 10.0);
        bar.handle_event(&mut cx, &tick, &mut Scope::empty());
        assert!(bar.sweep >= 0.0 && (1.0 / 30.0..=1.0 / 20.0).contains(&bar.ticker.wait));
        let (sweep, progress) = (bar.sweep, bar.progress());
        let tick = LoadTicker::event(&mut cx, 10.04);
        bar.handle_event(&mut cx, &tick, &mut Scope::empty());
        assert!(bar.sweep > sweep && bar.progress() > progress);

        // Trickling advances smoothly without crossing the cap.
        for _ in 0..40 {
            assert!(bar.step(0.05));
        }
        assert!(bar.progress() > 0.7 && bar.progress() <= 0.90);

        // Finishing sweeps to 1.0, then fades to Idle and stops requesting frames.
        bar.sync_tab(&mut cx, Some(TabId(1)), false, 1, 0.0);
        assert_eq!(bar.phase(), LoadingBarPhase::Completing);
        assert!(!bar.ticker.running() && cx.next_frame_is_pending(bar.next_frame));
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
        bar.sync_tab(&mut cx, Some(TabId(1)), true, 1, 0.0);
        bar.step(0.1);
        bar.sync_tab(&mut cx, Some(TabId(2)), false, 1, 0.0);
        assert_eq!(bar.phase(), LoadingBarPhase::Idle);
        assert_eq!(bar.opacity(), 0.0);

        // Switching back to loading tab 1 shows its load where it has got to since.
        bar.sync_tab(&mut cx, Some(TabId(1)), true, 1, 1.5);
        assert_eq!(bar.phase(), LoadingBarPhase::Loading);
        let back = bar.progress();
        assert!(back > 0.6, "the load began 1.5 s ago: {back}");
        // Tab 3 has a load of its own; neither tab's progress depends on the other or on how often
        // they are switched.
        bar.sync_tab(&mut cx, Some(TabId(3)), true, 7, 0.5);
        assert!(bar.progress() > 0.3 && bar.progress() < back);
        bar.sync_tab(&mut cx, Some(TabId(1)), true, 1, 1.6);
        assert!(bar.progress() > back, "never back to the start");
        // Tab 3's load ended unseen: nothing shows, not even a completion.
        bar.sync_tab(&mut cx, Some(TabId(3)), false, 7, 0.0);
        assert_eq!((bar.phase(), bar.opacity()), (LoadingBarPhase::Idle, 0.0));
        assert!(!bar.ticker.running() && !cx.next_frame_is_pending(bar.next_frame));
        bar.sync_tab(&mut cx, Some(TabId(1)), true, 1, 1.7);

        // A new navigation on an already-loading tab restarts progress from the initial kick.
        for _ in 0..20 {
            bar.step(0.05);
        }
        let mid = bar.progress();
        assert!(mid > 0.4);
        bar.sync_tab(&mut cx, Some(TabId(1)), true, 2, 0.0);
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
        assert!(!strip.spinner.running());
        let phase0 = strip.spinner_phase;

        // Marking a tab loading sets the ticker, which advances the spinner phase.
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
        assert!(strip.spinner.running());

        let ev = LoadTicker::event(&mut cx, 0.1);
        strip.handle_event(&mut cx, &ev, &mut Scope::empty());
        assert!(strip.spinner_phase > phase0, "spinner phase should advance while loading");
        assert!(strip.spinner.running(), "the ticker should go on while loading");
        let late = LoadTicker::event(&mut cx, 0.2);

        // Once loading ends, nothing moves, not even for a tick already on its way.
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
        let phase = strip.spinner_phase;
        strip.handle_event(&mut cx, &late, &mut Scope::empty());
        assert!(!strip.spinner.running() && strip.spinner_phase == phase);
    }

    fn loading_tab(loading: bool) -> Vec<crate::tabs::TabSummary> {
        vec![crate::tabs::TabSummary { id: TabId(1), title: "Page".into(), loading, active: true, favicon: None,
            capture: Default::default(), speaker: false, muted: false }]
    }

    thread_local!(pub(super) static SMALL_GPU: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

    /// The clock's timer, due `wait` from now however long the test took to get here.
    fn due_in(cx: &mut Cx, wait: f64) -> u64 {
        let now = cx.seconds_since_app_start();
        let clock = cx.global::<LoadClock>();
        clock.due = now + wait;
        clock.timer.0
    }

    #[test]
    fn the_bar_and_the_spinner_move_on_the_same_beat_at_the_pace_of_the_gpu() {
        use crate::chrome::TabStrip;
        for pace in [Pace::FULL, Pace::SMALL] {
            let (mut cx, app) = test_cx_and_bar();
            SMALL_GPU.set(pace == Pace::SMALL);
            let (bar, strip) = (app.ui.widget(&cx, ids!(loading_bar)), app.ui.widget(&cx, ids!(tab_strip)));
            let mut bar = bar.borrow_mut::<LoadingBar>().unwrap();
            let mut strip = strip.borrow_mut::<TabStrip>().unwrap();
            strip.set_tabs(&mut cx, loading_tab(true));
            let timer = due_in(&mut cx, pace.delay);
            bar.sync_tab(&mut cx, Some(TabId(1)), true, 1, 0.0);
            assert_eq!(cx.global::<LoadClock>().timer.0, timer, "one timer for both");
            for beat in 0..3 {
                let event = LoadTicker::event(&mut cx, 10.0 + beat as f64 * pace.period);
                let (phase, progress) = (strip.spinner_phase, bar.progress());
                strip.handle_event(&mut cx, &event, &mut Scope::empty());
                let next = cx.global::<LoadClock>().timer.0;
                bar.handle_event(&mut cx, &event, &mut Scope::empty());
                assert!(strip.spinner_phase > phase && bar.progress() > progress, "beat {beat}");
                assert_eq!(cx.global::<LoadClock>().timer.0, next, "the beat sets one timer");
                assert_eq!((bar.ticker.wait, strip.spinner.running()), (pace.period, true));
            }
            // A load that begins between two beats joins them once it has lasted.
            due_in(&mut cx, pace.period);
            bar.sync_tab(&mut cx, Some(TabId(1)), true, 2, 0.0);
            assert!(bar.ticker.skip > 0 && (bar.ticker.wait - pace.delay).abs() <= pace.period, "{}", bar.ticker.wait);
            let event = LoadTicker::event(&mut cx, 11.0);
            bar.handle_event(&mut cx, &event, &mut Scope::empty());
            assert_eq!(bar.sweep, -1.0);
            // Over before it moved: a small GPU draws no ending either.
            bar.sync_tab(&mut cx, Some(TabId(1)), false, 2, 0.0);
            let ending = if pace == Pace::SMALL { LoadingBarPhase::Idle } else { LoadingBarPhase::Completing };
            assert_eq!((bar.phase(), bar.ticker.running()), (ending, false));
        }
        SMALL_GPU.set(false);
    }
}
