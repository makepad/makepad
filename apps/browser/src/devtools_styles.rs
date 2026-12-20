#![forbid(unsafe_code)]

use crate::{tabs::TabId, WebView};
use makepad_web_renderer::wt::EdgeSizes;
use makepad_web_runtime::{DevToolsBoxModel, DevToolsMatchedStyles, DevToolsStyleEntry};
use makepad_widgets::*;
use std::collections::HashMap;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    // Nested rounded layers (margin, border, padding, content), each with a
    // crisp 1px edge, and labels that stay legible in both themes.
    let BoxModel = set_type_default() do #(BoxModelWidget::register_widget(vm)){
        width: Fill height: 156
        draw_text +: {text_style: theme.font_code{font_size: 8} color: mod.browser_theme.dt_box_text}
        margin_color: mod.browser_theme.dt_box_margin border_color: mod.browser_theme.dt_box_border
        padding_color: mod.browser_theme.dt_box_padding content_color: mod.browser_theme.dt_box_content
        ink +: {
            line: uniform(mod.browser_theme.dt_box_line)
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(0.5, 0.5, self.rect_size.x - 1.0, self.rect_size.y - 1.0, 1.5)
                sdf.fill_keep(self.color)
                sdf.stroke(self.line, 0.5)
                return sdf.result
            }
        }
    }
    let Rule = set_type_default() do #(RuleLine::register_widget(vm)){
        width: Fill height: 20
        draw_text +: {text_style: theme.font_code{font_size: 9} color: mod.browser_theme.tab_text}
        prop_color: mod.browser_theme.dt_prop punct_color: mod.browser_theme.dt_punct
        muted_color: mod.browser_theme.tab_text_inactive line_color: mod.browser_theme.dt_hairline
        badge_color: mod.browser_theme.dt_badge_bg
        badge +: {
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, self.rect_size.y * 0.25)
                return sdf.fill(self.color)
            }
        }
    }
    mod.widgets.DtStyles = set_type_default() do #(StylesPane::register_widget(vm)){
        width: Fill height: Fill flow: Down
        DtBar{
            DtSegment{
                styles_tab := DtPillOn{text: "Styles"}
                computed_tab := DtPill{text: "Computed"}
            }
            computed_filter := DtField{visible: false margin: Inset{left: 4} empty_text: "Filter properties"}
        }
        style_editor := DtBar{
            draw_bg +: {color: mod.browser_theme.console_bg}
            property := DtField{empty_text: "Property"}
            DtMuted{width: Fit text: ":"}
            value := DtField{empty_text: "Value"}
            apply := DtPillOn{text: "Set" height: 22 margin: Inset{left: 2}}
        }
        declarations := PortalList{width: Fill height: Fill flow: Down
            Inline := View{width: Fill height: 22 flow: Right align: Align{y: 0.5} padding: Inset{left: 8 right: 4}
                enabled := DtButton{width: 22 padding: 0
                    draw_text +: {
                        color: mod.browser_theme.dt_accent_text color_hover: mod.browser_theme.dt_accent_text
                        color_down: mod.browser_theme.dt_accent_text color_focus: mod.browser_theme.dt_accent_text
                    }
                }
                edit := DtButton{width: Fill align: Align{x: 0.0 y: 0.5} draw_text +: {text_style: theme.font_code{font_size: 9}}}
            }
            Head := Rule{height: 26}
            Line := Rule{}
            Box := BoxModel{}
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct InlineItem {
    name: String,
    value: String,
    important: bool,
    enabled: bool,
}

impl InlineItem {
    fn css(&self) -> String {
        format!("{}: {}{};", self.name, self.value, if self.important { " !important" } else { "" })
    }
}
fn serialize(items: &[InlineItem]) -> String {
    items.iter().filter(|d| d.enabled).map(InlineItem::css).collect::<Vec<_>>().join(" ")
}

fn put(items: &mut Vec<InlineItem>, edit: Option<usize>, name: &str, value: &str) {
    let v = value.trim();
    let important = v.to_ascii_lowercase().ends_with("!important");
    let item = InlineItem {
        name: name.trim().into(),
        value: if important { v[..v.len() - 10].trim_end() } else { v }.into(),
        important,
        enabled: true,
    };
    if let Some(i) = edit.and_then(|i| items.get_mut(i)) {
        *i = item;
    } else {
        items.push(item);
    }
}

#[derive(Default)]
struct Editor {
    attr: String,
    items: Vec<InlineItem>,
}

#[derive(Clone)]
enum StyleRow {
    Inline(usize),
    /// A rule header: its selector and the origin badge.
    Head(String, String),
    /// A declaration: name, value, whether it ends in `;`, and overridden.
    Line(String, String, bool, bool),
    Box,
}

#[derive(Script, ScriptHook, Widget)]
pub struct StylesPane {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    #[rust]
    key: Option<(TabId, u64, u32)>,
    #[rust]
    editors: HashMap<u32, Editor>,
    #[rust]
    edit: Option<usize>,
    #[rust]
    matched: DevToolsMatchedStyles,
    #[rust]
    computed: Vec<DevToolsStyleEntry>,
    #[rust]
    model: Option<DevToolsBoxModel>,
    #[rust]
    show_computed: bool,
    #[rust]
    filter: String,
    #[rust]
    rows: Vec<StyleRow>,
}

impl StylesPane {
    /// Shows the node once the page described it: until then, and after an edit, the pane stays
    /// on what it shows.
    pub fn refresh(&mut self, cx: &mut Cx, w: &mut WebView, key: Option<(TabId, u64, u32)>) {
        if self.key.map(|(t, d, _)| (t, d)) != key.map(|(t, d, _)| (t, d)) && self.key.is_some() {
            (self.key, self.model, self.matched) = (None, None, Default::default());
            self.computed.clear();
            self.editors.clear();
            self.rebuild(cx);
        }
        let Some((_, _, n)) = key else { return };
        let (styles, matched) = (w.devtools_node_styles(cx, n), w.devtools_matched_rules(cx, n));
        let (Some((computed, model)), Some(matched)) = (styles, matched) else { return };
        if self.key != key {
            self.edit = None;
            self.view.text_input(cx, ids!(property)).set_text(cx, "");
            self.view.text_input(cx, ids!(value)).set_text(cx, "");
            self.view.portal_list(cx, ids!(declarations)).set_first_id_and_scroll(0, 0.);
        } else if self.computed == computed && self.model == model && self.matched == matched {
            return;
        }
        if !self.editors.get(&n).is_some_and(|e| e.attr == matched.inline_attr) {
            let items = matched
                .inline_decls
                .iter()
                .map(|d| InlineItem {
                    name: d.name.clone(),
                    value: d.value.clone(),
                    important: d.important,
                    enabled: true,
                })
                .collect();
            self.editors.insert(n, Editor { attr: matched.inline_attr.clone(), items });
        }
        (self.key, self.computed, self.model, self.matched) = (key, computed, model, matched);
        self.rebuild(cx);
    }
    fn rebuild(&mut self, cx: &mut Cx) {
        self.rows.clear();
        if self.show_computed {
            self.rows.push(StyleRow::Box);
            self.rows.extend(
                self.computed
                    .iter()
                    .filter(|d| d.name.contains(&self.filter) || d.value.to_lowercase().contains(&self.filter))
                    .map(|d| StyleRow::Line(d.name.to_string(), d.value.to_string(), false, false)),
            );
        } else if let Some((_, _, n)) = self.key {
            self.rows.push(StyleRow::Head("element.style".into(), String::new()));
            self.rows.extend((0..self.editors[&n].items.len()).map(StyleRow::Inline));
            for rule in &self.matched.rules {
                self.rows.push(StyleRow::Head(rule.selector.clone(), format!("{:?}", rule.origin)));
                self.rows.extend(rule.declarations.iter().map(|d| {
                    let value = format!("{}{}", d.value, if d.important { " !important" } else { "" });
                    StyleRow::Line(d.name.to_string(), value, true, d.overridden)
                }));
            }
            self.rows.push(StyleRow::Box);
        }
        self.redraw(cx);
    }
    pub fn actions(&mut self, cx: &mut Cx, a: &Actions, w: &mut WebView) {
        let computed = self.view.button(cx, ids!(computed_tab)).clicked(a);
        if computed || self.view.button(cx, ids!(styles_tab)).clicked(a) {
            self.show_computed = computed;
            crate::devtools::mark_button(cx, self.view.button(cx, ids!(styles_tab)), !computed);
            crate::devtools::mark_button(cx, self.view.button(cx, ids!(computed_tab)), computed);
            self.view.widget(cx, ids!(style_editor)).set_visible(cx, !computed);
            self.view.widget(cx, ids!(computed_filter)).set_visible(cx, computed);
            self.view.portal_list(cx, ids!(declarations)).set_first_id_and_scroll(0, 0.);
            self.rebuild(cx);
        }
        if let Some(q) = self.view.text_input(cx, ids!(computed_filter)).changed(a) {
            self.filter = q.to_lowercase();
            self.rebuild(cx);
        }
        let Some((_, _, n)) = self.key else { return };
        let editor = self.editors.get_mut(&n).unwrap();
        let name = self.view.text_input(cx, ids!(property));
        let value = self.view.text_input(cx, ids!(value));
        let mut changed = false;
        for (i, item) in self.view.portal_list(cx, ids!(declarations)).items_with_actions(a) {
            let Some(StyleRow::Inline(index)) = self.rows.get(i) else { continue };
            let d = &mut editor.items[*index];
            if item.button(cx, ids!(enabled)).clicked(a) {
                d.enabled = !d.enabled;
                changed = true;
            }
            if item.button(cx, ids!(edit)).clicked(a) {
                self.edit = Some(*index);
                name.set_text(cx, &d.name);
                value.set_text(cx, &format!("{}{}", d.value, if d.important { " !important" } else { "" }));
                value.set_key_focus(cx);
            }
        }
        if self.view.button(cx, ids!(apply)).clicked(a) || value.returned(a).is_some() {
            if !name.text().trim().is_empty() && !value.text().trim().is_empty() {
                put(&mut editor.items, self.edit.take(), &name.text(), &value.text());
                name.set_text(cx, "");
                value.set_text(cx, "");
                changed = true;
            }
        }
        if changed {
            editor.attr = serialize(&editor.items);
            w.set_inline_style(cx, n, &editor.attr);
            self.rebuild(cx);
        }
    }
}

impl Widget for StylesPane {
    fn handle_event(&mut self, cx: &mut Cx, e: &Event, s: &mut Scope) {
        self.view.handle_event(cx, e, s);
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, s: &mut Scope, walk: Walk) -> DrawStep {
        while let Some(step) = self.view.draw_walk(cx, s, walk).step() {
            if let Some(mut list) = step.as_portal_list().borrow_mut() {
                list.set_item_range(cx, 0, self.rows.len());
                while let Some(i) = list.next_visible_item(cx) {
                    let Some(row) = self.rows.get(i) else { continue };
                    let item = match row {
                        StyleRow::Inline(index) => {
                            let item = list.item(cx, i, id!(Inline));
                            let d = &self.editors[&self.key.unwrap().2].items[*index];
                            item.button(cx, ids!(enabled)).set_text(cx, if d.enabled { "☑" } else { "☐" });
                            item.button(cx, ids!(edit)).set_text(cx, &d.css());
                            item
                        }
                        StyleRow::Head(selector, origin) => {
                            let item = list.item(cx, i, id!(Head));
                            if let Some(mut line) = item.borrow_mut::<RuleLine>() {
                                line.set(true, selector, origin, false, false);
                            }
                            item
                        }
                        StyleRow::Line(name, value, semi, strike) => {
                            let item = list.item(cx, i, id!(Line));
                            if let Some(mut line) = item.borrow_mut::<RuleLine>() {
                                line.set(false, name, value, *semi, *strike);
                            }
                            item
                        }
                        StyleRow::Box => {
                            let item = list.item(cx, i, id!(Box));
                            if let Some(mut b) = item.borrow_mut::<BoxModelWidget>() {
                                b.model.clone_from(&self.model);
                            }
                            item
                        }
                    };
                    item.draw_all(cx, s);
                }
            }
        }
        DrawStep::done()
    }
}

#[derive(Script, ScriptHook, Widget)]
struct RuleLine {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_text: DrawText,
    #[live]
    ink: DrawColor,
    #[live]
    badge: DrawColor,
    #[live]
    prop_color: Vec4f,
    #[live]
    punct_color: Vec4f,
    #[live]
    muted_color: Vec4f,
    #[live]
    line_color: Vec4f,
    #[live]
    badge_color: Vec4f,
    #[rust]
    head: bool,
    #[rust]
    name: String,
    #[rust]
    value: String,
    #[rust]
    semi: bool,
    #[rust]
    strike: bool,
}

impl RuleLine {
    fn set(&mut self, head: bool, name: &str, value: &str, semi: bool, strike: bool) {
        self.name.clear();
        self.name.push_str(name);
        self.value.clear();
        self.value.push_str(value);
        (self.head, self.semi, self.strike) = (head, semi, strike);
    }
}

/// Draws `text` at `x`, centred on `cy`, and returns the x after it.
fn span_at(cx: &mut Cx2d, ink: &mut DrawText, color: Vec4f, x: f64, cy: f64, text: &str) -> f64 {
    ink.color = color;
    let size = ink.layout(cx, 0., 0., None, false, Align::default(), text).size_in_lpxs;
    ink.draw_abs(cx, dvec2(x, cy - f64::from(size.height) / 2.), text);
    x + f64::from(size.width)
}

impl Widget for RuleLine {
    fn handle_event(&mut self, _: &mut Cx, _: &Event, _: &mut Scope) {}
    fn draw_walk(&mut self, cx: &mut Cx2d, _: &mut Scope, walk: Walk) -> DrawStep {
        let r = cx.walk_turtle(walk);
        cx.begin_turtle(Walk::abs_rect(r), Layout { clip_x: true, clip_y: true, ..Default::default() });
        let plain = self.draw_text.color;
        let dt = &mut self.draw_text;
        if self.head {
            // A section hairline above each rule, a muted origin pill at the right.
            self.ink.color = self.line_color;
            self.ink.draw_abs(cx, Rect { pos: r.pos, size: dvec2(r.size.x, 1.) });
            let cy = r.center().y + 2.;
            if !self.value.is_empty() {
                let size = dt.layout(cx, 0., 0., None, false, Align::default(), &self.value).size_in_lpxs;
                let w = f64::from(size.width) + 12.;
                let h = f64::from(size.height) + 3.;
                let pos = dvec2(r.pos.x + r.size.x - w - 8., cy - h / 2.);
                self.badge.color = self.badge_color;
                self.badge.draw_abs(cx, Rect { pos, size: dvec2(w, h) });
                span_at(cx, dt, self.muted_color, pos.x + 6., cy, &self.value);
            }
            span_at(cx, dt, plain, r.pos.x + 8., cy, &self.name);
        } else {
            let cy = r.center().y;
            let start = r.pos.x + 26.;
            let (name, value) =
                if self.strike { (self.muted_color, self.muted_color) } else { (self.prop_color, plain) };
            let mut x = span_at(cx, dt, name, start, cy, &self.name);
            x = span_at(cx, dt, self.punct_color, x, cy, ": ");
            x = span_at(cx, dt, value, x, cy, &self.value);
            if self.semi {
                x = span_at(cx, dt, self.punct_color, x, cy, ";");
            }
            if self.strike {
                self.ink.color = self.muted_color;
                self.ink.draw_abs(cx, Rect { pos: dvec2(start, cy.round()), size: dvec2(x - start, 1.) });
            }
        }
        dt.color = plain;
        cx.end_turtle();
        DrawStep::done()
    }
}

pub(crate) fn box_model_summary(model: &DevToolsBoxModel) -> String {
    let edges = |e: EdgeSizes| format!("{}  {}  {}  {}", e.top, e.right, e.bottom, e.left);
    format!(
        "Edges (top, right, bottom, left) in px\nMargin   {}\nBorder   {}\nPadding  {}\nContent  {} × {} px",
        edges(model.margin),
        edges(model.border),
        edges(model.padding),
        model.content_box.width,
        model.content_box.height
    )
}

fn edge(n: f32) -> String {
    if n == 0. {
        "–".into()
    } else {
        format!("{n:.0}")
    }
}
fn dimensions(m: &DevToolsBoxModel) -> String {
    format!("{:.0} × {:.0}", m.content_box.width, m.content_box.height)
}

#[derive(Script, ScriptHook, Widget)]
struct BoxModelWidget {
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
    margin_color: Vec4f,
    #[live]
    border_color: Vec4f,
    #[live]
    padding_color: Vec4f,
    #[live]
    content_color: Vec4f,
    #[rust]
    model: Option<DevToolsBoxModel>,
}

impl Widget for BoxModelWidget {
    fn semantics(&self, _: &Cx, node: &mut a11y_tree::Node) {
        if let Some(m) = &self.model {
            node.role = a11y_tree::Role::Image;
            makepad_platform::a11y::set_string(&mut node.name, &box_model_summary(m));
        }
    }
    fn handle_event(&mut self, _: &mut Cx, _: &Event, _: &mut Scope) {}
    fn draw_walk(&mut self, cx: &mut Cx2d, _: &mut Scope, walk: Walk) -> DrawStep {
        let r = cx.walk_turtle(walk);
        let Some(m) = &self.model else { return DrawStep::done() };
        let mut size = dvec2((r.size.x - 16.).clamp(1., 240.), 140.);
        let ink = self.draw_text.color;
        let mut label = |cx: &mut Cx2d, pos: Vec2d, text: &str, alpha: f32| {
            self.draw_text.color = vec4(ink.x, ink.y, ink.z, ink.w * alpha);
            let t = self.draw_text.layout(cx, 0., 0., None, false, Align::default(), text);
            self.draw_text.draw_abs(
                cx,
                pos - dvec2(t.size_in_lpxs.width.into(), t.size_in_lpxs.height.into()) * 0.5,
                text,
            );
        };
        for (name, e, color) in [
            ("margin", m.margin, self.margin_color),
            ("border", m.border, self.border_color),
            ("padding", m.padding, self.padding_color),
            ("", EdgeSizes::default(), self.content_color),
        ] {
            let pos = r.center() - size * 0.5;
            self.ink.color = color;
            self.ink.draw_abs(cx, Rect { pos, size });
            if name.is_empty() {
                label(cx, r.center(), &dimensions(m), 1.);
                break;
            }
            label(cx, pos + dvec2(22., 8.), name, 0.7);
            for (p, n) in [
                (dvec2(r.center().x, pos.y + 8.), e.top),
                (dvec2(pos.x + size.x - 10., r.center().y), e.right),
                (dvec2(r.center().x, pos.y + size.y - 8.), e.bottom),
                (dvec2(pos.x + 10., r.center().y), e.left),
            ] {
                label(cx, p, &edge(n), 1.);
            }
            size = dvec2((size.x - 40.).max(1.), size.y - 32.);
        }
        self.draw_text.color = ink;
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inline_style_toggle_and_serialization() {
        let mut decls = vec![];
        put(&mut decls, None, "color", "red !important");
        put(&mut decls, None, "margin", "0");
        decls[0].enabled = false;
        assert_eq!(serialize(&decls), "margin: 0;");
        decls[0].enabled = true;
        put(&mut decls, Some(1), "margin", "4px");
        assert_eq!(serialize(&decls), "color: red !important; margin: 4px;");
    }
    #[test]
    fn box_model_diagram_formats_zero_as_dash_and_content_dims() {
        assert_eq!(edge(0.), "–");
        assert_eq!(edge(-3.), "-3");
        let m = DevToolsBoxModel {
            content_box: makepad_web_renderer::wt::Rect::new(0., 0., 41.6, 18.3),
            ..Default::default()
        };
        assert_eq!(dimensions(&m), "42 × 18");
    }
}
