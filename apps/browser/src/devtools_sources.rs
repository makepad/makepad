#![forbid(unsafe_code)]

use crate::{tabs::TabId, WebView};
use makepad_web_runtime::{DevToolsSourceEntry, DevToolsSourceKind};
use makepad_widgets::*;
use std::ops::Range;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    mod.widgets.DtSources = set_type_default() do #(SourcesPane::register_widget(vm)){
        width: Fill height: Fill flow: Down
        View{width: Fill height: 26 flow: Right
            find_source := DtField{empty_text: "Find in source"}
            next_hit := DtButton{text: "Next"} search_count := DtCode{width: 55}
        }
        View{width: Fill height: Fill flow: Right
            resources := PortalList{width: 136 height: Fill flow: Down
                Entry := DtButton{width: Fill height: 21 align: Align{y: 0.5}}
            }
            View{width: Fill height: Fill flow: Down
                no_source := DtCode{text: "No source selected" padding: Inset{left: 5 top: 4}}
                lines := PortalList{width: Fill height: Fill flow: Down
                    Line := View{width: Fill height: 18 flow: Right align: Align{y: 0.5}
                        number := DtCode{width: 40 align: Align{x: 1.0 y: 0.5} draw_text +: {color: mod.browser_theme.tab_text_inactive}}
                        code := DtCode{margin: Inset{left: 5} max_lines: 1}
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct SourceText {
    text: String,
    lines: Vec<Range<usize>>,
    rows: Vec<(usize, Range<usize>)>,
    columns: usize,
    hits: Vec<(usize, usize)>,
    current: usize,
}

impl SourceText {
    fn load(&mut self, text: String, query: &str) {
        self.text = text;
        self.lines.clear();
        let mut start = 0;
        for line in self.text.split('\n') {
            self.lines.push(start..start + line.trim_end_matches('\r').len());
            start += line.len() + 1;
        }
        self.reflow(self.columns.max(1));
        self.search(query);
    }
    fn reflow(&mut self, columns: usize) {
        self.columns = columns.max(1);
        self.rows.clear();
        for (i, line) in self.lines.iter().enumerate() {
            let mut start = line.start;
            for (n, (pos, _)) in self.text[line.clone()].char_indices().enumerate() {
                if n > 0 && n % self.columns == 0 {
                    self.rows.push((i, start..line.start + pos));
                    start = line.start + pos;
                }
            }
            self.rows.push((i, start..line.end));
        }
    }
    fn search(&mut self, query: &str) {
        self.current = 0;
        self.hits.clear();
        if query.is_empty() {
            return;
        }
        for (i, line) in self.lines.iter().enumerate() {
            self.hits.extend(self.text[line.clone()].match_indices(query).map(|(off, _)| (i, line.start + off)));
        }
    }
    fn hit_row(&self) -> Option<usize> {
        let &(line, pos) = self.hits.get(self.current)?;
        Some(self.rows.partition_point(|(i, r)| *i < line || *i == line && r.end <= pos))
    }
}

const GROUPS: [&str; 3] = ["Document", "CSS", "JavaScript"];
fn group(kind: DevToolsSourceKind) -> usize {
    match kind {
        DevToolsSourceKind::Document => 0,
        DevToolsSourceKind::Stylesheet | DevToolsSourceKind::InlineStyle => 1,
        _ => 2,
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct SourcesPane {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    #[rust]
    revision: Option<(TabId, u64, u64, u64)>,
    #[rust]
    entries: Vec<DevToolsSourceEntry>,
    #[rust]
    closed: [bool; 3],
    #[rust]
    tree: Vec<Result<usize, usize>>,
    #[rust]
    selected: Option<u64>,
    #[rust]
    document: SourceText,
    #[rust]
    query: String,
}

impl SourcesPane {
    fn tree(&mut self) {
        self.tree.clear();
        for g in 0..GROUPS.len() {
            self.tree.push(Err(g));
            if !self.closed[g] {
                self.tree
                    .extend(self.entries.iter().enumerate().filter(|(_, e)| group(e.kind) == g).map(|(i, _)| Ok(i)));
            }
        }
    }
    fn load(&mut self, cx: &mut Cx, w: &WebView) {
        let text = self.selected.and_then(|id| w.active_session()?.devtools_source_content(id)).unwrap_or_default();
        if self.document.columns == 0 {
            self.document.columns = 100;
        }
        self.document.load(text, &self.query);
        self.view.label(cx, ids!(no_source)).set_visible(cx, self.selected.is_none());
        self.view.widget(cx, ids!(lines)).set_visible(cx, self.selected.is_some());
        self.view.portal_list(cx, ids!(lines)).set_first_id_and_scroll(0, 0.);
        self.show_hit(cx);
        self.redraw(cx);
    }
    pub fn refresh(&mut self, cx: &mut Cx, w: &WebView) -> Option<()> {
        let p = w.active_session()?;
        let version = p.devtools_dom_snapshot(0);
        let rev = (w.active_id()?, version.doc_id, version.dom_generation, p.devtools_network_revision());
        if self.revision == Some(rev) {
            return None;
        }
        let doc_changed = self.revision.is_none_or(|old| (old.0, old.1) != (rev.0, rev.1));
        self.revision = Some(rev);
        let entries = p.devtools_sources();
        if doc_changed || self.entries != entries {
            self.entries = entries;
            if doc_changed || !self.entries.iter().any(|e| Some(e.id) == self.selected) {
                self.selected = self.entries.first().map(|e| e.id);
            }
            self.tree();
            self.load(cx, w);
        }
        Some(())
    }
    fn show_hit(&mut self, cx: &mut Cx) {
        if let Some(row) = self.document.hit_row() {
            self.view.portal_list(cx, ids!(lines)).set_first_id_and_scroll(row, 0.);
        }
        let total = self.document.hits.len();
        self.view.label(cx, ids!(search_count)).set_text(
            cx,
            &if self.query.is_empty() {
                String::new()
            } else {
                format!("{}/{}", if total == 0 { 0 } else { self.document.current + 1 }, total)
            },
        );
        self.redraw(cx);
    }
    pub fn actions(&mut self, cx: &mut Cx, a: &Actions, w: &WebView) {
        for (i, item) in self.view.portal_list(cx, ids!(resources)).items_with_actions(a) {
            if item.as_button().clicked(a) {
                match self.tree.get(i).copied() {
                    Some(Ok(index)) => {
                        self.selected = Some(self.entries[index].id);
                        self.load(cx, w);
                    }
                    Some(Err(g)) => {
                        self.closed[g] = !self.closed[g];
                        self.tree();
                        self.redraw(cx);
                    }
                    None => {}
                }
            }
        }
        let input = self.view.text_input(cx, ids!(find_source));
        if let Some(q) = input.changed(a) {
            self.query = q;
            self.document.search(&self.query);
            self.show_hit(cx);
        }
        if (input.returned(a).is_some() || self.view.button(cx, ids!(next_hit)).clicked(a))
            && !self.document.hits.is_empty()
        {
            self.document.current = (self.document.current + 1) % self.document.hits.len();
            self.show_hit(cx);
        }
    }
}

impl Widget for SourcesPane {
    fn handle_event(&mut self, cx: &mut Cx, e: &Event, s: &mut Scope) {
        self.view.handle_event(cx, e, s);
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, s: &mut Scope, w: Walk) -> DrawStep {
        let columns = ((cx.peek_walk_turtle(w).size.x - 188.) / 7.5).floor().max(1.) as usize;
        if self.document.columns != columns {
            self.document.reflow(columns);
        }
        let resources = self.view.portal_list(cx, ids!(resources)).widget_uid();
        while let Some(step) = self.view.draw_walk(cx, s, w).step() {
            if let Some(mut list) = step.as_portal_list().borrow_mut() {
                if list.widget_uid() == resources {
                    list.set_item_range(cx, 0, self.tree.len());
                    while let Some(i) = list.next_visible_item(cx) {
                        let Some(row) = self.tree.get(i) else { continue };
                        let item = list.item(cx, i, id!(Entry));
                        let title = match *row {
                            Ok(j) => format!(
                                "  {}{}",
                                if Some(self.entries[j].id) == self.selected { "▸ " } else { "" },
                                self.entries[j].name
                            ),
                            Err(g) => format!("{} {}", if self.closed[g] { "▸" } else { "▾" }, GROUPS[g]),
                        };
                        item.set_text(cx, &title);
                        item.draw_all(cx, s);
                    }
                } else {
                    list.set_item_range(cx, 0, self.document.rows.len());
                    let hit = self.document.hit_row();
                    while let Some(i) = list.next_visible_item(cx) {
                        let Some((line, range)) = self.document.rows.get(i) else { continue };
                        let item = list.item(cx, i, id!(Line));
                        let n = if self.document.lines[*line].start == range.start {
                            format!("{}", line + 1)
                        } else {
                            "↪".into()
                        };
                        item.label(cx, ids!(number)).set_text(cx, &n);
                        let code = item.label(cx, ids!(code));
                        let dark = crate::palette_appearance().0;
                        code.set_text_color(
                            cx,
                            Vec4f::from_u32(match (hit == Some(i), dark) {
                                (true, true) => 0xffdd85ff,
                                (true, false) => 0xa04800ff,
                                (false, true) => 0xe8eaedff,
                                (false, false) => 0x202124ff,
                            }),
                        );
                        code.set_text(cx, &self.document.text[range.clone()]);
                        item.draw_all(cx, s);
                    }
                }
            }
        }
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sources_viewer_line_slicing_and_search() {
        let mut d = SourceText { columns: 4, ..Default::default() };
        d.load("let αβγδ=42;\r\nαβ;\n".into(), "αβ");
        assert_eq!(d.hits.iter().map(|(i, _)| i + 1).collect::<Vec<_>>(), [1, 2]);
        assert!(d.rows.iter().all(|(_, r)| d.text[r.clone()].chars().count() <= 4));
        assert_eq!(d.hit_row(), Some(1));
        d.current = 1;
        assert_eq!(d.hit_row(), Some(3));
        d.search("t α");
        assert_eq!(d.hits.len(), 1, "a match may cross two visual rows");
        assert_eq!(d.rows.last().unwrap().1.len(), 0);
    }
}
