#![forbid(unsafe_code)]

use crate::{tabs::TabId, WebView};
use makepad_web_renderer::wt::EdgeSizes;
use makepad_web_runtime::{DevToolsBoxModel, DevToolsMatchedStyles, DevToolsStyleEntry};
use makepad_widgets::*;
use std::collections::HashMap;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    let BoxModel = set_type_default() do #(BoxModelWidget::register_widget(vm)){
        width: Fill height: 150 draw_text +: {text_style: theme.font_code{font_size: 8} color: #202124}
    }
    let Rule = set_type_default() do #(RuleLine::register_widget(vm)){
        width: Fill height: 20 draw_text +: {text_style: theme.font_code{font_size: 9} color: mod.browser_theme.tab_text}
    }
    mod.widgets.DtStyles = set_type_default() do #(StylesPane::register_widget(vm)){
        width: Fill height: Fill flow: Down
        View{width: Fill height: 26 flow: Right
            styles_tab := DtButton{text: "Styles"}
            computed_tab := DtButton{text: "Computed"}
            computed_filter := DtField{visible: false empty_text: "Filter properties"}
        }
        style_editor := View{width: Fill height: 26 flow: Right
            property := DtField{empty_text: "Property"}
            value := DtField{empty_text: "Value"}
            apply := DtButton{text: "Set"}
        }
        declarations := PortalList{width: Fill height: Fill flow: Down
            Inline := View{width: Fill height: 22 flow: Right align: Align{y: 0.5}
                enabled := DtButton{width: 25}
                edit := DtButton{width: Fill align: Align{y: 0.5}}
            }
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
    Line(String, bool),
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
    pub fn refresh(&mut self, cx: &mut Cx, w: &WebView, key: Option<(TabId, u64, u32)>) {
        if self.key.map(|(t, d, _)| (t, d)) != key.map(|(t, d, _)| (t, d)) {
            self.editors.clear();
        }
        if self.key != key {
            self.edit = None;
            self.view.text_input(cx, ids!(property)).set_text(cx, "");
            self.view.text_input(cx, ids!(value)).set_text(cx, "");
            self.view.portal_list(cx, ids!(declarations)).set_first_id_and_scroll(0, 0.);
        }
        self.key = key;
        if let Some((_, _, n)) = key {
            (self.computed, self.model) = w.devtools_node_styles(n);
            self.matched = w.active_session().map(|p| p.devtools_matched_rules(n)).unwrap_or_default();
            if !self.editors.get(&n).is_some_and(|e| e.attr == self.matched.inline_attr) {
                let items = self
                    .matched
                    .inline_decls
                    .iter()
                    .map(|d| InlineItem {
                        name: d.name.clone(),
                        value: d.value.clone(),
                        important: d.important,
                        enabled: true,
                    })
                    .collect();
                self.editors.insert(n, Editor { attr: self.matched.inline_attr.clone(), items });
            }
        } else {
            self.model = None;
            self.computed.clear();
            self.matched = Default::default();
        }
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
                    .map(|d| StyleRow::Line(format!("{}: {}", d.name, d.value), false)),
            );
        } else if let Some((_, _, n)) = self.key {
            self.rows.push(StyleRow::Line("element.style".into(), false));
            self.rows.extend((0..self.editors[&n].items.len()).map(StyleRow::Inline));
            for rule in &self.matched.rules {
                self.rows.push(StyleRow::Line(format!("{}   {:?}", rule.selector, rule.origin), false));
                self.rows.extend(rule.declarations.iter().map(|d| {
                    StyleRow::Line(
                        format!("    {}: {}{};", d.name, d.value, if d.important { " !important" } else { "" }),
                        d.overridden,
                    )
                }));
            }
            self.rows.push(StyleRow::Box);
        }
        self.redraw(cx);
    }
    pub fn actions(&mut self, cx: &mut Cx, a: &Actions, w: &mut WebView) -> bool {
        let computed = self.view.button(cx, ids!(computed_tab)).clicked(a);
        if computed || self.view.button(cx, ids!(styles_tab)).clicked(a) {
            self.show_computed = computed;
            self.view.widget(cx, ids!(style_editor)).set_visible(cx, !computed);
            self.view.widget(cx, ids!(computed_filter)).set_visible(cx, computed);
            self.view.portal_list(cx, ids!(declarations)).set_first_id_and_scroll(0, 0.);
            self.rebuild(cx);
        }
        if let Some(q) = self.view.text_input(cx, ids!(computed_filter)).changed(a) {
            self.filter = q.to_lowercase();
            self.rebuild(cx);
        }
        let Some((_, _, n)) = self.key else { return false };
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
        changed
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
                        StyleRow::Line(text, strike) => {
                            let item = list.item(cx, i, id!(Line));
                            if let Some(mut line) = item.borrow_mut::<RuleLine>() {
                                line.text.clone_from(text);
                                line.strike = *strike;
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
    #[rust]
    text: String,
    #[rust]
    strike: bool,
}

impl Widget for RuleLine {
    fn handle_event(&mut self, _: &mut Cx, _: &Event, _: &mut Scope) {}
    fn draw_walk(&mut self, cx: &mut Cx2d, _: &mut Scope, walk: Walk) -> DrawStep {
        let r = cx.walk_turtle(walk);
        cx.begin_turtle(Walk::abs_rect(r), Layout { clip_x: true, clip_y: true, ..Default::default() });
        let t = self.draw_text.layout(cx, 0., 0., None, false, Align::default(), &self.text);
        let x = r.pos.x + 5.;
        self.draw_text.draw_abs(cx, dvec2(x, r.center().y - t.size_in_lpxs.height as f64 / 2.), &self.text);
        if self.strike {
            self.ink.color = self.draw_text.color;
            self.ink.draw_abs(cx, Rect { pos: dvec2(x, r.center().y), size: dvec2(t.size_in_lpxs.width.into(), 1.) });
        }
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
        let mut size = dvec2(r.size.x.min(230.), 140.);
        let mut label = |cx: &mut Cx2d, pos: Vec2d, text: &str| {
            let t = self.draw_text.layout(cx, 0., 0., None, false, Align::default(), text);
            self.draw_text.draw_abs(
                cx,
                pos - dvec2(t.size_in_lpxs.width.into(), t.size_in_lpxs.height.into()) * 0.5,
                text,
            );
        };
        for (name, e, color) in [
            ("margin", m.margin, vec4(246., 178., 107., 255.)),
            ("border", m.border, vec4(255., 229., 153., 255.)),
            ("padding", m.padding, vec4(147., 196., 125., 255.)),
            ("", EdgeSizes::default(), vec4(111., 168., 220., 255.)),
        ] {
            let pos = r.center() - size * 0.5;
            self.ink.color = vec4(0.3, 0.3, 0.3, 1.);
            self.ink.draw_abs(cx, Rect { pos, size });
            self.ink.color = color / 255.;
            self.ink.draw_abs(
                cx,
                Rect { pos: pos + dvec2(1., 1.), size: dvec2((size.x - 2.).max(0.), (size.y - 2.).max(0.)) },
            );
            if name.is_empty() {
                label(cx, r.center(), &dimensions(m));
                break;
            }
            label(cx, pos + dvec2(22., 8.), name);
            for (p, n) in [
                (dvec2(r.center().x, pos.y + 8.), e.top),
                (dvec2(pos.x + size.x - 10., r.center().y), e.right),
                (dvec2(r.center().x, pos.y + size.y - 8.), e.bottom),
                (dvec2(pos.x + 10., r.center().y), e.left),
            ] {
                label(cx, p, &edge(n));
            }
            size = dvec2((size.x - 40.).max(1.), size.y - 32.);
        }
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
