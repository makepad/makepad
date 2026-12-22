//! The control panel: a header (how the master is reached, the fleet in numbers, the window
//! and follow controls), the occupancy timeline, and at the right what needs a look, the
//! detail of what was picked, and the queue; the landing strip at the bottom. It judges each new
//! fleet's needs once and hands the fleet and its needs to its views; apps/devhub shows it as its
//! menu-bar item's dropdown (`card: true`: a flyout card, with Open in window in its header) and in
//! a window of its own.
//!
//! A pick (a need, or a lease clicked on the timeline) frames its lease on the timeline, opens
//! its detail, and asks the master for its job's output while the detail stays open.
//!
//! Its data source runs only while the panel shows ([`DevhubPanel::set_shown`]): a closed panel
//! asks the master nothing, and shown again it starts another and shows the fleet it last had
//! until the new one comes.

use crate::detail::{DetailPane, DetailPaneAction, Subject};
use crate::fmt::{clock, dur, local_offset_s};
use crate::model::{Fleet, Link};
use crate::needs::{needs, Need, Sev};
use crate::needs_list::{NeedsList, NeedsListAction};
use crate::queue::FleetQueue;
use crate::source::{Mode, Source};
use crate::strip::LandStrip;
use crate::timeline::{FleetTimeline, FleetTimelineAction};
use makepad_widgets::*;
use std::collections::HashMap;
use std::sync::Arc;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    let HeadButton = ButtonFlatter{
        height: 22 margin: 0 padding: Inset{left: 9 right: 9 top: 2 bottom: 2}
        draw_text +: {text_style: theme.font_regular{font_size: 8} color: theme.color_chart_ink}
    }
    let HeadText = Label{
        padding: Inset{left: 4 right: 4}
        draw_text +: {color: theme.color_chart_ink_dim text_style: theme.font_regular{font_size: 8}}
    }
    let Rule = View{width: Fill height: 1 show_bg: true draw_bg +: {color: mix(theme.color_chart_ground, theme.color_chart_ink, 0.12)}}

    mod.widgets.DevhubPanelBase = #(DevhubPanel::register_widget(vm))
    mod.widgets.DevhubPanel = set_type_default() do mod.widgets.DevhubPanelBase{
        width: Fill height: Fill flow: Down spacing: 0
        /** drawn as the tray dropdown's flyout card: a rounded surface in a 1px edge, its content
         * inset clear of the corners, and Open in window in its header */
        card: false
        /** the card's corner radius (the AI Hub dropdown's card on the Mac), in points 0..24 step 0.5 */
        card_radius: 12.0
        show_bg: true
        draw_bg +: {
            color: instance(theme.color_chart_ground)
            /** the card's edge */
            edge: instance(mix(theme.color_chart_ground, theme.color_chart_ink, 0.2))
            // (kept in step with the widget's `card` and `card_radius`)
            card: instance(0.0)
            radius: instance(0.0)
            pixel: fn() {
                if self.card < 0.5 {
                    return Pal.premul(self.color)
                }
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(0.5, 0.5, self.rect_size.x - 1.0, self.rect_size.y - 1.0, self.radius)
                sdf.fill_keep(self.color)
                sdf.stroke(self.edge, 1.0)
                return sdf.result
            }
        }
        View{
            width: Fill height: 32 flow: Right spacing: 2 align: Align{y: 0.5} padding: Inset{left: 10 right: 8}
            // what the master says takes the room the controls leave: cut short on a narrow card,
            // the controls stay whole
            View{
                width: Fill height: Fit flow: Right align: Align{y: 0.5}
                panel_title := Label{
                    padding: Inset{right: 8}
                    text: "Fleet"
                    draw_text +: {color: theme.color_chart_ink text_style: theme.font_bold{font_size: 10}}
                }
                panel_link := Label{
                    padding: Inset{right: 6}
                    text: "connecting to the master\u{2026}"
                    draw_text +: {color: theme.color_chart_ink text_style: theme.font_regular{font_size: 8.5}}
                }
                panel_counts := HeadText{width: Fill text: "" max_lines: 1 text_overflow: TextOverflow.Ellipsis}
            }
            win_15 := HeadButton{text: "15 min"}
            win_60 := HeadButton{text: "1 h"}
            win_180 := HeadButton{text: "3 h"}
            win_day := HeadButton{text: "1 d"}
            win_week := HeadButton{text: "1 w"}
            View{width: 6 height: 1}
            panel_follow := HeadButton{text: "Following now"}
            // the card's: the panel in its window, the dropdown closed
            panel_pop := HeadButton{text: "Open in window" visible: false margin: Inset{left: 6}}
        }
        Rule{}
        View{
            width: Fill height: Fill flow: Right spacing: 0
            panel_timeline := mod.widgets.FleetTimeline{}
            View{width: 1 height: Fill show_bg: true draw_bg +: {color: mix(theme.color_chart_ground, theme.color_chart_ink, 0.12)}}
            View{
                width: 340 height: Fill flow: Down spacing: 0
                panel_needs := mod.widgets.NeedsList{}
                panel_detail := mod.widgets.DetailPane{}
                panel_queue := mod.widgets.FleetQueue{width: Fill height: Fill}
            }
        }
        panel_strip := mod.widgets.LandStrip{}
    }
}

/// What the panel asks of the app that shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum DevhubPanelAction {
    /// the card's Open in window: the panel in its window, the dropdown closed
    OpenInWindow,
    #[default]
    None,
}

/// The content's inset in a card of corner `radius` with a 1px edge: its square corners stay
/// inside the rounded edge, a point clear of it.
fn card_inset(radius: f64) -> f64 {
    (1.0 + radius.max(0.0) * (1.0 - std::f64::consts::FRAC_1_SQRT_2)).ceil() + 1.0
}

#[derive(Script, ScriptHook, Widget)]
pub struct DevhubPanel {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    /// drawn as the tray dropdown's flyout card
    #[live]
    card: bool,
    #[live(12.0)]
    card_radius: f64,
    #[rust]
    data: Option<Source>,
    #[rust]
    fleet: Option<Arc<Fleet>>,
    #[rust]
    needs: Arc<Vec<Need>>,
    /// whether it shows (its source runs only then)
    #[rust]
    shown: bool,
}

impl DevhubPanel {
    fn start(&mut self, cx: &mut Cx) {
        match Source::start(&cx.thread_spawner(), Mode::from_env()) {
            Ok(s) => {
                let sink = s.view_sink();
                self.timeline(cx, |t, _| t.set_view_sink(sink));
                self.data = Some(s);
            }
            Err(e) => self.view.label(cx, ids!(panel_link)).set_text(cx, &format!("cannot start: {e}")),
        }
    }

    fn take(&mut self, cx: &mut Cx) {
        let Some(f) = self.data.as_ref().and_then(Source::take) else { return };
        // the needs, once per fleet: the list shows them, the timeline makes their leases glow
        self.needs = Arc::new(if f.now_ms > 0 { needs(&f) } else { Vec::new() });
        self.fleet = Some(f);
        self.show_fleet(cx);
    }

    /// Hands the newest fleet and its needs to the views.
    fn show_fleet(&mut self, cx: &mut Cx) {
        let Some(f) = self.fleet.clone() else { return };
        let live = f.now_ms > 0;
        let needs = self.needs.clone();
        let mut flags: HashMap<String, (Sev, &'static str)> = HashMap::new();
        for n in needs.iter() {
            if let Some(l) = &n.lease {
                // the worst first: a lease keeps its first flag
                flags.entry(l.clone()).or_insert((n.sev, n.what.tag()));
            }
        }
        if let Some(mut t) = self.view.widget(cx, ids!(panel_timeline)).borrow_mut::<FleetTimeline>() {
            t.set_fleet(cx, f.clone());
            t.set_flags(cx, flags);
        }
        if let Some(mut n) = self.view.widget(cx, ids!(panel_needs)).borrow_mut::<NeedsList>() {
            n.set_needs(cx, needs.clone(), live);
        }
        if let Some(mut d) = self.view.widget(cx, ids!(panel_detail)).borrow_mut::<DetailPane>() {
            d.set_fleet(cx, f.clone());
        }
        if let Some(mut q) = self.view.widget(cx, ids!(panel_queue)).borrow_mut::<FleetQueue>() {
            q.set_fleet(cx, f.clone());
        }
        if let Some(mut s) = self.view.widget(cx, ids!(panel_strip)).borrow_mut::<LandStrip>() {
            s.set_fleet(cx, f);
        }
        self.want_output(cx);
        self.header(cx);
    }

    /// Whether it shows a fleet (or word that the master is not there), not an empty page.
    pub fn has_fleet(&self) -> bool {
        self.shown && self.fleet.is_some()
    }

    /// The panel shows (its source starts and asks the master) or was closed (its source stops).
    pub fn set_shown(&mut self, cx: &mut Cx, shown: bool) {
        if self.shown == shown {
            return;
        }
        self.shown = shown;
        if shown {
            self.start(cx);
            self.show_fleet(cx);
        } else {
            // (its worker ends at its next round)
            self.data = None;
        }
    }

    /// Asks for the open detail's job output (its job can appear after the pick: jobs are
    /// asked for every 5 s), or for none.
    fn want_output(&mut self, cx: &mut Cx) {
        let subject = self.view.widget(cx, ids!(panel_detail)).borrow::<DetailPane>().and_then(|d| d.subject().cloned());
        let job = match (subject, self.fleet.as_ref()) {
            (Some(s), Some(f)) => s.lease.as_deref().and_then(|l| f.job_of(l)).map(|j| j.id.clone()).or_else(|| s.need.and_then(|n| n.job)),
            _ => None,
        };
        if let Some(d) = &self.data {
            d.want_job(job);
        }
    }

    fn header(&mut self, cx: &mut Cx) {
        let Some(f) = self.fleet.clone() else { return };
        let now = f.now_ms.max(1);
        let offset = local_offset_s(now);
        let link = match &f.link {
            Link::Connecting => "connecting to the master\u{2026}".to_string(),
            Link::Live => match f.reconnected_ms {
                Some(at) => format!("\u{25cf} live \u{b7} master back since {}", clock(at, offset, false)),
                None => "\u{25cf} live".to_string(),
            },
            Link::Lost { why, .. } if f.now_ms == 0 => format!("{why} \u{b7} retrying"),
            Link::Lost { since_ms, why } => format!("master not answering for {} ({why}): redialling, the view holds", dur(wall_ms().saturating_sub(*since_ms))),
            Link::Older => "this master has no panel service yet: it comes with its next restart".to_string(),
            Link::Demo => "\u{25cf} demo fleet (synthetic, DEVHUB_PANEL_DEMO=1)".to_string(),
        };
        self.view.label(cx, ids!(panel_link)).set_text(cx, &link);
        let up = f.nodes.iter().filter(|n| n.up).count();
        let counts = if f.now_ms == 0 {
            String::new()
        } else {
            format!("{} nodes ({up} up) \u{b7} {} running \u{b7} {} waiting \u{b7} {}", f.nodes.len(), f.running(), f.queued().len(), clock(f.now_ms, offset, true))
        };
        self.view.label(cx, ids!(panel_counts)).set_text(cx, &counts);
        let follow = self.view.widget(cx, ids!(panel_timeline)).borrow::<FleetTimeline>().is_some_and(|t| t.follow());
        self.view.button(cx, ids!(panel_follow)).set_text(cx, if follow { "Following now" } else { "Follow now" });
    }

    fn timeline(&self, cx: &mut Cx, f: impl FnOnce(&mut FleetTimeline, &mut Cx)) {
        if let Some(mut t) = self.view.widget(cx, ids!(panel_timeline)).borrow_mut::<FleetTimeline>() {
            f(&mut t, cx);
        }
    }

    /// Opens the detail of `s` (None: closes it) and marks its need in the list.
    fn open_detail(&mut self, cx: &mut Cx, s: Option<Subject>) {
        let key = s.as_ref().and_then(|s| s.need.as_ref().map(Need::key));
        if let Some(mut n) = self.view.widget(cx, ids!(panel_needs)).borrow_mut::<NeedsList>() {
            n.select_need(cx, key);
        }
        if let Some(mut d) = self.view.widget(cx, ids!(panel_detail)).borrow_mut::<DetailPane>() {
            d.show_subject(cx, s);
        }
        self.want_output(cx);
        // the right column's layout changes: the whole panel draws again
        self.view.redraw(cx);
    }
}

fn wall_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Widget for DevhubPanel {
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        if self.card {
            let inset = card_inset(self.card_radius);
            self.view.layout.padding = Inset { left: inset, top: inset, right: inset, bottom: inset };
        }
        self.view.draw_bg.draw_vars.set_dyn_instance(cx, id!(card), &[self.card as u8 as f32]);
        self.view.draw_bg.draw_vars.set_dyn_instance(cx, id!(radius), &[self.card_radius as f32]);
        let pop = self.view.widget(cx, ids!(panel_pop));
        if pop.visible() != self.card {
            pop.set_visible(cx, self.card);
        }
        self.view.draw_walk(cx, scope, walk)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if let Event::Signal = event {
            self.take(cx);
        }
        self.widget_match_event(cx, event, scope);
        self.view.handle_event(cx, event, scope);
    }
}

impl WidgetMatchEvent for DevhubPanel {
    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions, _scope: &mut Scope) {
        let tl = self.view.widget(cx, ids!(panel_timeline)).widget_uid();
        let nl = self.view.widget(cx, ids!(panel_needs)).widget_uid();
        let dp = self.view.widget(cx, ids!(panel_detail)).widget_uid();
        for a in actions.iter().filter_map(|a| a.as_widget_action()) {
            if a.widget_uid == tl {
                match a.cast() {
                    FleetTimelineAction::Unfollowed => self.header(cx),
                    FleetTimelineAction::Selected(Some(id)) => {
                        let need = self.needs.iter().find(|n| n.lease.as_deref() == Some(id.as_str())).cloned();
                        self.open_detail(cx, Some(Subject { lease: Some(id), need }));
                    }
                    FleetTimelineAction::Selected(None) => self.open_detail(cx, None),
                    FleetTimelineAction::None => {}
                }
            } else if a.widget_uid == nl {
                if let NeedsListAction::Picked(n) = a.cast() {
                    match (&n.lease, &n.node) {
                        (Some(l), _) => {
                            let l = l.clone();
                            self.timeline(cx, |t, cx| t.frame_lease(cx, &l));
                        }
                        (None, Some(node)) => {
                            let node = node.clone();
                            self.timeline(cx, |t, cx| {
                                t.clear_selection(cx);
                                t.reveal_node(cx, &node)
                            });
                        }
                        (None, None) => self.timeline(cx, |t, cx| t.clear_selection(cx)),
                    }
                    self.open_detail(cx, Some(Subject { lease: n.lease.clone(), need: Some(n) }));
                    self.header(cx);
                }
            } else if a.widget_uid == dp {
                if let DetailPaneAction::Closed = a.cast() {
                    self.timeline(cx, |t, cx| t.clear_selection(cx));
                    self.open_detail(cx, None);
                }
            }
        }
        for (id, ms) in [(ids!(win_15), 15.0), (ids!(win_60), 60.0), (ids!(win_180), 180.0), (ids!(win_day), 1440.0), (ids!(win_week), 10_080.0)] {
            if self.view.button(cx, id).clicked(actions) {
                self.timeline(cx, |t, cx| t.set_window(cx, ms * 60_000.0));
                self.header(cx);
            }
        }
        if self.view.button(cx, ids!(panel_follow)).clicked(actions) {
            self.timeline(cx, |t, cx| t.set_follow(cx, true));
            self.header(cx);
        }
        if self.view.button(cx, ids!(panel_pop)).clicked(actions) {
            cx.widget_action(self.widget_uid(), DevhubPanelAction::OpenInWindow);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The card's content keeps its square corners inside the rounded edge at any radius.
    #[test]
    fn a_cards_content_stays_inside_its_rounded_edge() {
        for radius in [0.0, 6.0, 8.0, 12.0, 20.0] {
            let inset = card_inset(radius);
            assert!(inset >= 2.0, "radius {radius}: the content is clear of the 1px edge");
            // the content's corner, from the centre of the edge's corner arc
            let from_centre = (radius - inset).max(0.0) * std::f64::consts::SQRT_2;
            assert!(inset >= radius || from_centre <= radius - 1.5, "radius {radius}: inset {inset} reaches the edge");
        }
        assert_eq!(card_inset(12.0), 6.0);
    }

    /// The dropdown's card insets its content and offers Open in window, which asks the app for
    /// the window; the window's panel offers neither.
    #[test]
    fn the_card_offers_open_in_window_and_the_window_does_not() {
        makepad_widgets::test_cx::on_test_cx(|| {
            let mut pool = makepad_widgets::test_cx::checkout_test_cx(|vm| {
                makepad_widgets::script_mod(vm);
                crate::script_mod(vm);
            });
            let cx = &mut *pool;
            let size = dvec2(1220.0, 720.0);
            let pass = DrawPass::new(cx);
            pass.set_size(cx, size);
            let mut draw_list = DrawList2d::new(cx);
            // the overlay a window keeps, which the panel's popups hang off
            let overlay = cx.with_vm(|vm| Overlay::script_new(vm));
            for card in [false, true] {
                let mut panel = cx.with_vm(DevhubPanel::script_new_with_default);
                panel.card = card;
                cx.new_draw_event = DrawEvent::default();
                {
                    let event = DrawEvent::default();
                    let mut draw = CxDraw::new(cx, &event);
                    let mut frame = Cx2d::new(&mut draw);
                    frame.begin_pass(&pass, None);
                    draw_list.begin_always(&mut frame);
                    overlay.begin(&mut frame);
                    frame.begin_root_turtle(size, Layout::flow_down());
                    let _ = panel.draw_walk(&mut frame, &mut Scope::empty(), Walk::fixed(size.x, size.y));
                    frame.end_pass_sized_turtle();
                    overlay.end(&mut frame);
                    draw_list.end(&mut frame);
                    frame.end_pass(&pass);
                }
                let pop = panel.view.button(cx, ids!(panel_pop));
                assert_eq!(pop.visible(), card, "Open in window shows on the card only");
                assert_eq!(panel.view.layout.padding.left, if card { 6.0 } else { 0.0 });
                assert!(!panel.has_fleet(), "a panel never shown asks nothing and shows no fleet");
                if card {
                    let clicked = cx.capture_actions(|cx| cx.widget_action(pop.widget_uid(), ButtonAction::Clicked(KeyModifiers::default())));
                    let asked = cx.capture_actions(|cx| panel.handle_actions(cx, &clicked, &mut Scope::empty()));
                    let uid = panel.widget_uid();
                    let open = asked.iter().filter_map(|a| a.as_widget_action()).filter(|a| a.widget_uid == uid).map(|a| a.cast::<DevhubPanelAction>()).collect::<Vec<_>>();
                    assert_eq!(open, vec![DevhubPanelAction::OpenInWindow]);
                }
            }
        });
    }
}
