#![forbid(unsafe_code)]

use crate::{tabs::TabId, WebView};
use makepad_web_runtime::{DevToolsNetEntry, DevToolsNetState, DevToolsResourceCategory as Category, SiteQuery};
use makepad_widgets::*;
use std::collections::HashSet;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    // A faint full-width track with rounded, gap-separated phase segments.
    let Waterfall = set_type_default() do #(WaterfallBar::register_widget(vm)){
        width: Fill height: 18
        draw_text +: {ink_centered: true text_style: theme.font_code{font_size: 8.5} color: mod.browser_theme.tab_text_inactive}
        track_color: mod.browser_theme.dt_badge_bg
        ink +: {
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                let r = min(1.5, min(self.rect_size.x, self.rect_size.y) * 0.25)
                sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, r)
                return sdf.fill(self.color)
            }
        }
    }
    let Pill = RoundedView{
        height: 18 align: Align{x: 0.5 y: 0.5}
        draw_bg +: {color: mod.browser_theme.dt_badge_bg border_radius: 4.5}
    }
    // The header and every row lay out these same columns, so they line up at any width.
    // `NetworkPane` sizes the waterfall column to the list.
    let StatusCol = View{width: 52 height: Fill align: Align{y: 0.5}}
    let UrlCol = View{width: Fill height: Fill align: Align{y: 0.5}}
    let ProtoCol = View{width: 60 height: Fill align: Align{y: 0.5} margin: Inset{left: 8}}
    let SizeCol = View{width: 60 height: Fill align: Align{x: 1.0 y: 0.5}}
    let TimeCol = View{width: 240 height: Fill align: Align{y: 0.5} margin: Inset{left: 12}}
    // One line of text, as tall as its ink: a cell or a pill centres it.
    let Cell = DtMuted{width: Fit padding: 0 max_lines: 1}
    let HeadBar = SolidView{
        width: Fill height: 22 flow: Right align: Align{y: 0.5} padding: Inset{left: 8 right: 8 bottom: 1}
        draw_bg +: {
            color: mod.browser_theme.console_bg
            line: uniform(mod.browser_theme.dt_hairline)
            pixel: fn() {
                if self.pos.y * self.rect_size.y >= self.rect_size.y - 1.0 {return Pal.premul(self.line)}
                return Pal.premul(self.color)
            }
        }
    }
    mod.widgets.NetworkPane = set_type_default() do #(NetworkPane::register_widget(vm)){
        width: Fill height: Fill flow: Down
        DtBar{
            filter := DtField{empty_text: "Filter URL, method or status"}
            preserve := CheckBox{text: "Preserve log" height: 22 margin: Inset{left: 6} padding: Inset{left: 5 right: 5} align: Align{y: 0.5}
                // The words' ink sits low in their line: lift it to the middle of the box.
                label_walk +: {margin: Inset{left: 13 right: 4 bottom: 2}}
                draw_bg +: {
                    color: mod.browser_theme.dt_input_bg color_hover: mod.browser_theme.dt_input_bg
                    color_focus: mod.browser_theme.dt_input_bg color_active: mod.browser_theme.dt_input_bg
                    border_color: mod.browser_theme.toolbar_icon_muted border_color_hover: mod.browser_theme.tab_text
                    border_color_focus: mod.browser_theme.omnibox_ring border_color_active: mod.browser_theme.omnibox_ring
                    mark_color_active: mod.browser_theme.omnibox_ring mark_color_active_hover: mod.browser_theme.omnibox_ring
                }
                draw_text +: {
                    color: mod.browser_theme.tab_text color_hover: mod.browser_theme.tab_text
                    color_down: mod.browser_theme.tab_text color_focus: mod.browser_theme.tab_text
                    color_active: mod.browser_theme.tab_text text_style: theme.font_regular{font_size: 9}
                }
            }
        }
        DtBar{
            padding: Inset{left: 4 right: 4 bottom: 1}
            ScrollXView{width: Fill height: Fill flow: Right align: Align{y: 0.5} spacing: 2
                all := DtPillOn{text: "All"} doc := DtPill{text: "Doc"}
                css := DtPill{text: "CSS"} js := DtPill{text: "JS"}
                xhr := DtPill{text: "Fetch/XHR"} img := DtPill{text: "Img"} font := DtPill{text: "Font"}
            }
        }
        net_empty := DtMuted{visible: false padding: Inset{left: 12 top: 10} text: "No requests recorded"}
        net_body := View{width: Fill height: Fill flow: Right
            View{width: Fill height: Fill flow: Down
                HeadBar{
                    StatusCol{Cell{text: "Status"}}
                    UrlCol{Cell{text: "Method / URL"}}
                    ProtoCol{Cell{text: "Proto"}}
                    SizeCol{Cell{text: "Size"}}
                    time_head := TimeCol{Cell{text: "Waterfall"}}
                }
                requests := PortalList{width: Fill height: Fill flow: Down
                    // Rows tint softly under the pointer; the selected row gets
                    // an accent fill and a 2px accent edge.
                    Row := View{width: Fill height: 28 flow: Right align: Align{y: 0.5} cursor: MouseCursor.Hand
                        padding: Inset{left: 8 right: 8 bottom: 1}
                        show_bg: true
                        draw_bg +: {
                            hover: instance(0.0)
                            down: instance(0.0)
                            sel: instance(0.0)
                            hover_color: uniform(mod.browser_theme.dt_row_hover)
                            sel_color: uniform(mod.browser_theme.dt_row_selected)
                            accent: uniform(mod.browser_theme.dt_accent)
                            line: uniform(mod.browser_theme.dt_row_line)
                            pixel: fn() {
                                let p = self.pos * self.rect_size
                                if p.y >= self.rect_size.y - 1.0 {return Pal.premul(self.line)}
                                if self.sel > 0.5 && p.x < 2.0 {return Pal.premul(self.accent)}
                                let lit = Pal.premul(self.hover_color) * min(self.hover + self.down, 1.5)
                                return lit + Pal.premul(self.sel_color) * self.sel * (1.0 - min(lit.w, 1.0))
                            }
                        }
                        animator: Animator{
                            hover: {
                                default: @off
                                off: AnimatorState{from: {all: Forward{duration: 0.12}} apply: {draw_bg: {hover: 0.0}}}
                                on: AnimatorState{from: {all: Forward{duration: 0.05}} apply: {draw_bg: {hover: 1.0}}}
                            }
                            down: {
                                default: @off
                                off: AnimatorState{from: {all: Forward{duration: 0.1}} apply: {draw_bg: {down: 0.0}}}
                                on: AnimatorState{from: {all: Forward{duration: 0.0}} apply: {draw_bg: {down: 0.5}}}
                            }
                        }
                        StatusCol{
                            status_pill := Pill{width: 44
                                code := Cell{draw_text +: {text_style: theme.font_code{font_size: 8.5}}}
                            }
                        }
                        UrlCol{
                            request := DtButton{width: Fill align: Align{x: 0.0 y: 0.5} padding: 0
                                draw_text +: {text_style: theme.font_code{font_size: 9}}
                                draw_bg +: {color_hover: #0000 color_down: #0000}
                            }
                        }
                        ProtoCol{
                            proto_pill := Pill{width: Fit padding: Inset{left: 7 right: 7}
                                protocol := Cell{draw_text +: {text_style: theme.font_code{font_size: 8.5}}}
                            }
                        }
                        SizeCol{bytes := Cell{}}
                        time_cell := TimeCol{phases := Waterfall{}}
                    }
                }
            }
            detail := View{visible: false width: Fill height: Fill flow: Right
                detail_split := SolidView{width: 1 height: Fill draw_bg +: {color: mod.browser_theme.dt_hairline}}
                View{width: Fill height: Fill flow: Down
                    DtBar{
                        headers := DtPillOn{text: "Headers"} timing := DtPill{text: "Timing"}
                        response := DtPill{text: "Response"} View{width: Fill height: 1}
                        dismiss := DtButton{text: "×" width: 24 a11y_name: "Close request details"
                            draw_text +: {color: mod.browser_theme.tab_text_inactive text_style: theme.font_regular{font_size: 12}}}
                    }
                    ScrollYView{width: Fill height: Fill flow: Down padding: Inset{left: 10 right: 8 top: 6 bottom: 6} info := DtCode{}}
                }
            }
        }
    }
}

const PILLS: [(LiveId, Option<Category>); 7] = [
    (id!(all), None),
    (id!(doc), Some(Category::Doc)),
    (id!(css), Some(Category::Css)),
    (id!(js), Some(Category::Js)),
    (id!(xhr), Some(Category::FetchXhr)),
    (id!(img), Some(Category::Img)),
    (id!(font), Some(Category::Font)),
];

const DETAILS: [(LiveId, Detail); 3] =
    [(id!(headers), Detail::Headers), (id!(timing), Detail::Timing), (id!(response), Detail::Response)];

fn matches(
    category: Category,
    wanted: Option<Category>,
    url: &str,
    method: &str,
    status: Option<u16>,
    query: &str,
) -> bool {
    wanted.is_none_or(|c| c == category)
        && (query.is_empty()
            || url.to_lowercase().contains(query)
            || method.to_lowercase().contains(query)
            || status.is_some_and(|s| s.to_string().contains(query)))
}

fn size_label(bytes: usize) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / 1048576.)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.)
    } else {
        format!("{bytes} B")
    }
}

/// The room a duration takes at the end of the waterfall column.
const DURATION_WIDTH: f64 = 66.;

/// The waterfall column's share of a list `width` wide: a narrow list keeps only the duration
/// and leaves the rest to the address.
fn waterfall_width(width: f64) -> f64 {
    if width < 560. { DURATION_WIDTH } else { (width * 0.3).min(320.) }
}

fn duration_label(ms: f64) -> String {
    if ms >= 1000. { format!("{:.2} s", ms / 1000.) } else { format!("{ms:.1} ms") }
}

fn status_label(status: Option<u16>, failed: bool) -> String {
    status.map(|s| s.to_string()).unwrap_or_else(|| if failed { "Error" } else { "…" }.into())
}

fn status_color(code: Option<u16>, failed: bool, dark: bool) -> Vec4f {
    match (failed, code.unwrap_or(0) / 100, dark) {
        (true, _, true) | (_, 4 | 5, true) => vec4(1., 0.60, 0.55, 1.),
        (true, _, false) | (_, 4 | 5, false) => vec4(0.70, 0.12, 0.12, 1.),
        (_, 2, true) => vec4(0.50, 0.82, 0.57, 1.),
        (_, 2, false) => vec4(0.08, 0.43, 0.19, 1.),
        (_, 3, true) => vec4(0.54, 0.71, 0.98, 1.),
        (_, 3, false) => vec4(0.12, 0.34, 0.70, 1.),
        (_, _, true) => vec4(0.78, 0.78, 0.78, 1.),
        _ => vec4(0.30, 0.30, 0.30, 1.),
    }
}

#[derive(Clone, Copy, Default)]
struct Waterfall {
    start: f64,
    duration: f64,
    phases: [u32; 5],
}

impl Waterfall {
    fn from(entry: &DevToolsNetEntry) -> Self {
        let t = entry.timing;
        Self {
            start: entry.start_offset_ms,
            duration: entry.duration_ms,
            phases: [t.dns_us, t.tcp_us, t.tls_us, t.ttfb_us, t.download_us],
        }
    }
    fn segments(self, max: f64, width: f64) -> [(f64, f64); 5] {
        let scale = width.max(0.) / max.max(1.);
        let mut x = (self.start * scale).clamp(0., width.max(0.));
        let total: f64 = self.phases.iter().map(|&n| f64::from(n)).sum();
        let count = self.phases.iter().filter(|&&n| n != 0).count() as f64;
        let space = (self.duration.max(0.) * scale).max(2. * count).min((width - x).max(0.));
        let min = 2f64.min(space / count.max(1.));
        self.phases.map(|n| {
            let w = if n == 0 { 0. } else { min + (space - min * count) * f64::from(n) / total };
            let segment = (x, w);
            x += w;
            segment
        })
    }
}

#[derive(Script, ScriptHook, Widget)]
struct WaterfallBar {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    ink: DrawColor,
    #[live]
    draw_text: DrawText,
    #[live]
    track_color: Vec4f,
    #[rust]
    timing: Waterfall,
    #[rust]
    scale: f64,
}

impl Widget for WaterfallBar {
    fn handle_event(&mut self, _: &mut Cx, _: &Event, _: &mut Scope) {}
    fn draw_walk(&mut self, cx: &mut Cx2d, _: &mut Scope, walk: Walk) -> DrawStep {
        let r = cx.walk_turtle(walk);
        let width = (r.size.x - DURATION_WIDTH).max(0.);
        let y = (r.size.y - 6.) * 0.5;
        if width > 0. {
            self.ink.color = self.track_color;
            self.ink.draw_abs(cx, Rect { pos: r.pos + dvec2(0., y), size: dvec2(width, 6.) });
        }
        // DNS, TCP, TLS, TTFB, download: mid-tones that read on dark and light.
        let colors = [0x26a69aff, 0xffa726ff, 0xab47bcff, 0x66bb6aff, 0x42a5f5ff];
        for ((x, w), color) in self.timing.segments(self.scale, width).into_iter().zip(colors) {
            if w > 0. {
                self.ink.color = Vec4f::from_u32(color);
                let w = if w > 3. { w - 1. } else { w };
                self.ink.draw_abs(cx, Rect { pos: r.pos + dvec2(x, y), size: dvec2(w, 6.) });
            }
        }
        let label = duration_label(self.timing.duration);
        let end = Rect { pos: r.pos + dvec2(width, 0.), size: dvec2(r.size.x - width, r.size.y) };
        cx.begin_turtle(Walk::abs_rect(end), Layout::flow_right().with_align_x(1.).with_align_y(0.5));
        self.draw_text.draw_walk(cx, Walk::fit(), Align::default(), &label);
        cx.end_turtle();
        DrawStep::done()
    }
}

struct Row {
    key: (u64, u64),
    title: String,
    code: Option<u16>,
    failed: bool,
    bytes: usize,
    protocol: &'static str,
    timing: Waterfall,
}

#[derive(Default, Copy, Clone, PartialEq, Eq)]
enum Detail {
    #[default]
    Headers,
    Timing,
    Response,
}

impl Detail {
    fn describe(self, e: &DevToolsNetEntry) -> String {
        match self {
            Self::Response => format!(
                "{}{}",
                e.response_preview.as_deref().unwrap_or("No response preview"),
                if e.preview_truncated { "\n… preview truncated" } else { "" }
            ),
            Self::Headers => {
                let mut out = format!(
                    "{} {}\n{}  {}  {}\n",
                    e.method,
                    e.url,
                    status_label(e.status, e.error.is_some()),
                    e.protocol.as_str(),
                    e.mime
                );
                if let Some(error) = &e.error {
                    out.push_str(error);
                    out.push('\n');
                }
                for (title, pairs) in
                    [("Request headers", &e.request_headers), ("Response headers", &e.response_headers)]
                {
                    out.push_str(&format!("\n{title}\n"));
                    for (k, v) in pairs {
                        out.push_str(&format!("{k}: {v}\n"));
                    }
                }
                out
            }
            Self::Timing => {
                let mut out = format!("Started {:.2} ms   Total {:.2} ms\n", e.start_offset_ms, e.duration_ms);
                for (name, t) in ["DNS", "TCP", "TLS", "TTFB", "Download"].into_iter().zip(Waterfall::from(e).phases) {
                    out.push_str(&format!("{name:10} {:.3} ms\n", f64::from(t) / 1000.));
                }
                out.push_str(&format!(
                    "{} transferred · {} decoded\nRedirects {} · connection {}",
                    size_label(e.transfer_bytes),
                    size_label(e.decoded_bytes),
                    e.redirect_count,
                    if e.timing.connection_reused { "reused" } else { "fresh" }
                ));
                out
            }
        }
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct NetworkPane {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    #[rust]
    revision: Option<(TabId, u64)>,
    #[rust]
    selected: Option<(u64, u64)>,
    #[rust]
    detail: Detail,
    #[rust]
    category: Option<Category>,
    #[rust]
    query: String,
    #[rust]
    preserved: HashSet<TabId>,
    #[rust]
    rows: Vec<Row>,
    #[rust]
    scale: f64,
}

impl NetworkPane {
    pub fn refresh(&mut self, cx: &mut Cx, page: &mut WebView) -> Option<(usize, u32)> {
        let id = page.active_id()?;
        let (net_revision, entries) = page.devtools_network(cx)?;
        let revision = (id, net_revision);
        if self.revision == Some(revision) {
            self.details(cx, page);
            return None;
        }
        if self.revision.is_some_and(|r| r.0 != id) {
            self.selected = None;
        }
        self.revision = Some(revision);
        self.view.check_box(cx, ids!(preserve)).set_active(cx, self.preserved.contains(&id), Animate::No);
        self.rows.clear();
        for e in entries {
            if matches(e.category, self.category, &e.url, &e.method, e.status, &self.query) {
                self.rows.push(Row {
                    key: (e.nav_id, e.id),
                    title: format!("{}  {}", e.method, e.url),
                    code: e.status,
                    failed: e.state == DevToolsNetState::Failed || e.error.is_some(),
                    bytes: e.transfer_bytes,
                    protocol: e.protocol.as_str(),
                    timing: Waterfall::from(e),
                });
            }
        }
        let empty = if entries.is_empty() { "No requests recorded" } else { "No matching requests" };
        self.view.ui(cx).text_or_hide(id!(net_empty), self.rows.is_empty().then_some(empty));
        self.scale = self.rows.iter().map(|r| r.timing.start + r.timing.duration).fold(1., f64::max);
        self.details(cx, page);
        self.redraw(cx);
        Some((self.rows.len(), DevToolsNetEntry::evicted_in_revision(net_revision)))
    }
    /// Closes the request detail and lets go of the text it showed: the panel is no longer
    /// shown, and the page's previews go with it.
    pub fn clear_detail(&mut self, cx: &mut Cx) {
        (self.selected, self.revision) = (None, None);
        self.view.ui(cx).show(id!(detail), false).text(id!(info), "");
    }
    /// The selected request's detail; it stays as it is until the page answers.
    fn details(&mut self, cx: &mut Cx, page: &mut WebView) {
        let entry = match self.selected {
            Some((nav, id)) => {
                let Some(entry) = page.devtools_network_entry(cx, id) else { return };
                entry.filter(|e| e.nav_id == nav)
            }
            None => None,
        };
        self.view.ui(cx).show(id!(detail), entry.is_some());
        if let Some(e) = entry {
            self.view.ui(cx).text(id!(info), self.detail.describe(&e));
        } else {
            self.selected = None;
        }
    }
    pub fn actions(&mut self, cx: &mut Cx, a: &Actions, page: &mut WebView, clear: bool) {
        let Some(id) = page.active_id() else { return };
        if let Some(p) = self.view.check_box(cx, ids!(preserve)).changed(a) {
            if p {
                self.preserved.insert(id);
            } else {
                self.preserved.remove(&id);
            }
            page.devtools_edit(cx, SiteQuery::SetPreserveNetworkLog { preserve: p }, |_, _, _, _| {});
        }
        if clear {
            page.devtools_edit(cx, SiteQuery::ClearNetworkLog, |_, _, _, _| {});
            self.selected = None;
            self.revision = None;
        }
        let mut filter = false;
        let mut changed = false;
        for id in self.view.clicks(cx, a) {
            if let Some(cat) = choice_of(&PILLS, id) {
                self.category = cat;
                filter = true;
            } else if let Some(kind) = choice_of(&DETAILS, id) {
                self.detail = kind;
                changed = true;
                for (p, k) in DETAILS {
                    crate::devtools::mark_button(cx, self.view.button(cx, &[p]), k == kind);
                }
            } else if id == id!(dismiss) {
                self.selected = None;
                changed = true;
            }
        }
        if let Some(q) = self.view.text_input(cx, ids!(filter)).changed(a) {
            self.query = q.to_lowercase();
            filter = true;
        }
        if filter {
            self.revision = None;
            self.selected = None;
            self.view.portal_list(cx, ids!(requests)).set_first_id_and_scroll(0, 0.);
            for (path, cat) in PILLS {
                crate::devtools::mark_button(cx, self.view.button(cx, &[path]), self.category == cat);
            }
        }
        for (i, item) in self.view.portal_list(cx, ids!(requests)).items_with_actions(a) {
            if item.button(cx, ids!(request)).clicked(a)
                || item.as_view().finger_up(a).is_some_and(|e| e.is_over && e.was_tap())
            {
                self.selected = self.rows.get(i).map(|r| r.key);
                changed = true;
            }
        }
        if changed {
            self.details(cx, page);
            self.redraw(cx);
        }
    }
}

impl Widget for NetworkPane {
    fn handle_event(&mut self, cx: &mut Cx, e: &Event, s: &mut Scope) {
        self.view.handle_event(cx, e, s);
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, s: &mut Scope, walk: Walk) -> DrawStep {
        let width = cx.peek_walk_turtle(walk).size.x;
        let stacked = width < 680.;
        let beside = !stacked && self.view.view(cx, ids!(detail)).visible();
        let time_width = Size::Fixed(waterfall_width(if beside { width * 0.5 } else { width }));
        if let Some(mut head) = self.view.view(cx, ids!(time_head)).borrow_mut() {
            head.walk.width = time_width;
        }
        if let Some(mut body) = self.view.view(cx, ids!(net_body)).borrow_mut() {
            body.layout.flow = if stacked { Flow::Down } else { Flow::right() };
        }
        if let Some(mut detail) = self.view.view(cx, ids!(detail)).borrow_mut() {
            detail.layout.flow = if stacked { Flow::Down } else { Flow::right() };
        }
        if let Some(mut split) = self.view.view(cx, ids!(detail_split)).borrow_mut() {
            (split.walk.width, split.walk.height) =
                if stacked { (Size::fill(), Size::Fixed(1.)) } else { (Size::Fixed(1.), Size::fill()) };
        }
        let dark = crate::palette_appearance().0;
        while let Some(step) = self.view.draw_walk(cx, s, walk).step() {
            if let Some(mut list) = step.as_portal_list().borrow_mut() {
                list.draw_rows(cx, s, self.rows.len(), id!(Row), |ui, i| {
                    let r = &self.rows[i];
                    let tint = status_color(r.code, r.failed, dark);
                    ui.text(id!(request), &r.title).text(id!(code), status_label(r.code, r.failed));
                    ui.text(id!(protocol), r.protocol).text(id!(bytes), size_label(r.bytes));
                    // A request that never connected has no protocol to name.
                    ui.show(id!(proto_pill), !r.protocol.is_empty());
                    ui.at(id!(code)).as_label().set_text_color(ui.cx, tint);
                    if let Some(mut pill) = ui.at(id!(status_pill)).as_view().borrow_mut() {
                        pill.draw_bg.draw_vars.set_dyn_instance(ui.cx, id!(color), &[tint.x, tint.y, tint.z, 0.16]);
                    }
                    if let Some(mut row) = ui.root().as_view().borrow_mut() {
                        let sel = if self.selected == Some(r.key) { 1.0 } else { 0.0 };
                        row.draw_bg.draw_vars.set_dyn_instance(ui.cx, id!(sel), &[sel]);
                    }
                    if let Some(mut time) = ui.at(id!(time_cell)).as_view().borrow_mut() {
                        time.walk.width = time_width;
                    }
                    if let Some(mut bar) = ui.at(id!(phases)).borrow_mut::<WaterfallBar>() {
                        bar.scale = self.scale;
                        bar.timing = r.timing;
                    }
                });
            }
        }
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn network_filter_by_category_and_text_query() {
        for (_, cat) in PILLS {
            let category = cat.unwrap_or(Category::Media);
            for query in ["site.test", "post", "304"] {
                assert!(matches(category, cat, "https://Site.Test/", "POST", Some(304), query));
            }
        }
        assert!(!matches(Category::Js, Some(Category::Css), "file.css", "GET", None, "css"));
        assert!(!matches(Category::Js, None, "file.js", "GET", None, "absent"));
    }
    #[test]
    fn waterfall_segment_layout_scales_and_preserves_order() {
        let phases = Waterfall { start: 10., duration: 50., phases: [1, 20, 10, 9, 10] };
        let segments = phases.segments(100., 100.);
        assert_eq!(segments[0].0, 10.);
        let mut end = 10.;
        for (x, w) in segments {
            assert!((x - end).abs() < 1e-8 && w >= 2.);
            end = x + w;
        }
        assert!((end - 60.).abs() < 1e-8);
        assert!(Waterfall::default().segments(0., 0.).iter().all(|&(x, w)| x == 0. && w == 0.));
    }
    #[test]
    fn waterfall_column_leaves_the_address_room_at_every_width() {
        // The other columns take 52 + 68 + 60, the waterfall's margin 12 and the row's padding 16.
        for width in [320., 440., 559., 560., 900., 2400.] {
            let time = waterfall_width(width);
            assert!(time >= DURATION_WIDTH, "the duration fits at {width}");
            assert!(width - 208. - time >= 44., "the address keeps room at {width}");
        }
    }
    #[test]
    fn devtools_network_row_formats_status_size_and_duration() {
        assert_eq!(status_label(Some(200), false), "200");
        assert_eq!(status_label(Some(404), true), "404");
        assert_eq!(status_label(None, true), "Error");
        assert_eq!(size_label(42), "42 B");
        assert_eq!(size_label(1536), "1.5 KB");
        assert_eq!(size_label(2 << 20), "2.0 MB");
        assert_eq!([0.31, 866.1, 12_345.].map(duration_label), ["0.3 ms", "866.1 ms", "12.35 s"]);
        let ok = status_color(Some(200), false, false);
        let redirect = status_color(Some(302), false, false);
        let fail = status_color(Some(404), false, false);
        assert!(ok.y > ok.x && redirect.z > redirect.x && fail.x > fail.y);
        assert_eq!(status_color(None, true, false), fail);
        let bar = Waterfall { duration: 17., ..Default::default() };
        assert!(bar.segments(50., 150.).iter().all(|&(_, w)| w == 0.));
    }
}
