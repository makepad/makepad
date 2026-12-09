//! Table, select, template, frameset, trailing and foreign-content insertion modes.

use crate::node::{AttrNamespace, Namespace, NodeId};
use crate::tokenizer::{Tag, Token};
use crate::tree::Dom;

use super::tables::*;
use super::{FormatEntry, HtmlParser, Mode, Scope, Step};
use Namespace::{Html, Svg};

impl HtmlParser {
    pub(super) fn in_table(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(_) | Token::Text(_) | Token::Null
                if self.current_is_any(d, &["table", "tbody", "template", "tfoot", "thead", "tr"]) =>
            {
                self.pending_table_text.clear();
                self.orig_mode = self.mode;
                self.mode = Mode::InTableText;
                return Step::Reprocess(token);
            }
            Token::Comment(c) => {
                self.insert_comment(d, c);
                return Step::Done;
            }
            Token::Doctype(_) => return Step::Done,
            Token::StartTag(t) => match t.name.as_str() {
                "caption" => {
                    self.clear_stack_back_to(d, &["table", "template", "html"]);
                    self.afe.push(FormatEntry::Marker);
                    self.insert_html(d, t);
                    self.mode = Mode::InCaption;
                    return Step::Done;
                }
                "colgroup" => {
                    self.clear_stack_back_to(d, &["table", "template", "html"]);
                    self.insert_html(d, t);
                    self.mode = Mode::InColumnGroup;
                    return Step::Done;
                }
                "col" => {
                    self.clear_stack_back_to(d, &["table", "template", "html"]);
                    self.insert_html(d, &Tag::named("colgroup"));
                    self.mode = Mode::InColumnGroup;
                    return Step::Reprocess(token);
                }
                "tbody" | "tfoot" | "thead" => {
                    self.clear_stack_back_to(d, &["table", "template", "html"]);
                    self.insert_html(d, t);
                    self.mode = Mode::InTableBody;
                    return Step::Done;
                }
                "td" | "th" | "tr" => {
                    self.clear_stack_back_to(d, &["table", "template", "html"]);
                    self.insert_html(d, &Tag::named("tbody"));
                    self.mode = Mode::InTableBody;
                    return Step::Reprocess(token);
                }
                "table" => {
                    if !self.in_scope(d, &["table"], Scope::Table) {
                        return Step::Done;
                    }
                    self.pop_until(d, &["table"]);
                    self.reset_insertion_mode(d);
                    return Step::Reprocess(token);
                }
                "style" | "script" | "template" => return self.in_head(d, token),
                "input" if t.attr("type").is_some_and(|v| v.eq_ignore_ascii_case("hidden")) => {
                    self.insert_html(d, t);
                    self.pop(d);
                    return Step::Done;
                }
                "form" => {
                    if self.form.is_none() && !self.has_open(d, "template") {
                        self.form = Some(self.insert_html(d, t));
                        self.pop(d);
                    }
                    return Step::Done;
                }
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "table" => {
                    if self.in_scope(d, &["table"], Scope::Table) {
                        self.pop_until(d, &["table"]);
                        self.reset_insertion_mode(d);
                    }
                    return Step::Done;
                }
                "body" | "caption" | "col" | "colgroup" | "html" | "tbody" | "td" | "tfoot" | "th" | "thead"
                | "tr" => return Step::Done,
                "template" => return self.in_head(d, token),
                _ => {}
            },
            Token::Eof => return self.in_body(d, token),
            _ => {}
        }
        self.in_body_fostered(d, token)
    }

    /// The "anything else" of the table modes: the rules for "in body" with
    /// foster parenting on.
    fn in_body_fostered(&mut self, d: &mut Dom, token: Token) -> Step {
        self.foster_parenting = true;
        let step = self.in_body(d, token);
        self.foster_parenting = false;
        step
    }

    pub(super) fn in_table_text(&mut self, d: &mut Dom, token: Token) -> Step {
        match token {
            Token::Null => Step::Done,
            Token::Whitespace(s) => {
                self.pending_table_text.push((s, false));
                Step::Done
            }
            Token::Text(s) => {
                self.pending_table_text.push((s, true));
                Step::Done
            }
            token => {
                let pending = std::mem::take(&mut self.pending_table_text);
                let foster = pending.iter().any(|(_, non_ws)| *non_ws);
                for (text, non_ws) in pending {
                    if self.over_node_limit(d) {
                        self.node_limit_exceeded = true;
                        break;
                    }
                    if foster {
                        let token = if non_ws { Token::Text(text) } else { Token::Whitespace(text) };
                        self.in_body_fostered(d, token);
                    } else {
                        self.insert_text(d, &text);
                    }
                }
                self.mode = self.orig_mode;
                Step::Reprocess(token)
            }
        }
    }

    fn close_caption(&mut self, d: &mut Dom) -> bool {
        if !self.in_scope(d, &["caption"], Scope::Table) {
            return false;
        }
        self.generate_implied_end_tags(d, None);
        self.pop_until(d, &["caption"]);
        self.clear_afe_to_marker();
        self.mode = Mode::InTable;
        true
    }

    pub(super) fn in_caption(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::EndTag(t) if t.name == "caption" => {
                self.close_caption(d);
                Step::Done
            }
            Token::StartTag(t)
                if matches!(
                    t.name.as_str(),
                    "caption" | "col" | "colgroup" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
                ) =>
            {
                if self.close_caption(d) {
                    Step::Reprocess(token)
                } else {
                    Step::Done
                }
            }
            Token::EndTag(t) if t.name == "table" => {
                if self.close_caption(d) {
                    Step::Reprocess(token)
                } else {
                    Step::Done
                }
            }
            Token::EndTag(t)
                if matches!(
                    t.name.as_str(),
                    "body" | "col" | "colgroup" | "html" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
                ) =>
            {
                Step::Done
            }
            _ => self.in_body(d, token),
        }
    }

    pub(super) fn in_column_group(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(s) => {
                self.insert_text(d, s);
                return Step::Done;
            }
            Token::Comment(c) => {
                self.insert_comment(d, c);
                return Step::Done;
            }
            Token::Doctype(_) => return Step::Done,
            Token::StartTag(t) => match t.name.as_str() {
                "html" => return self.in_body(d, token),
                "col" => {
                    self.insert_html(d, t);
                    self.pop(d);
                    return Step::Done;
                }
                "template" => return self.in_head(d, token),
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "colgroup" => {
                    if self.current_is(d, "colgroup") {
                        self.pop(d);
                        self.mode = Mode::InTable;
                    }
                    return Step::Done;
                }
                "col" => return Step::Done,
                "template" => return self.in_head(d, token),
                _ => {}
            },
            Token::Eof => return self.in_body(d, token),
            _ => {}
        }
        if !self.current_is(d, "colgroup") {
            return Step::Done;
        }
        self.pop(d);
        self.mode = Mode::InTable;
        Step::Reprocess(token)
    }

    pub(super) fn in_table_body(&mut self, d: &mut Dom, token: Token) -> Step {
        const CONTEXT: [&str; 5] = ["tbody", "tfoot", "thead", "template", "html"];
        match &token {
            Token::StartTag(t) => match t.name.as_str() {
                "tr" => {
                    self.clear_stack_back_to(d, &CONTEXT);
                    self.insert_html(d, t);
                    self.mode = Mode::InRow;
                    return Step::Done;
                }
                "th" | "td" => {
                    self.clear_stack_back_to(d, &CONTEXT);
                    self.insert_html(d, &Tag::named("tr"));
                    self.mode = Mode::InRow;
                    return Step::Reprocess(token);
                }
                "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" => {
                    if !self.in_scope(d, &TABLE_SECTIONS, Scope::Table) {
                        return Step::Done;
                    }
                    self.clear_stack_back_to(d, &CONTEXT);
                    self.pop(d);
                    self.mode = Mode::InTable;
                    return Step::Reprocess(token);
                }
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "tbody" | "tfoot" | "thead" => {
                    if self.in_scope(d, &[t.name.as_str()], Scope::Table) {
                        self.clear_stack_back_to(d, &CONTEXT);
                        self.pop(d);
                        self.mode = Mode::InTable;
                    }
                    return Step::Done;
                }
                "table" => {
                    if !self.in_scope(d, &TABLE_SECTIONS, Scope::Table) {
                        return Step::Done;
                    }
                    self.clear_stack_back_to(d, &CONTEXT);
                    self.pop(d);
                    self.mode = Mode::InTable;
                    return Step::Reprocess(token);
                }
                "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th" | "tr" => return Step::Done,
                _ => {}
            },
            _ => {}
        }
        self.in_table(d, token)
    }

    fn close_row(&mut self, d: &mut Dom) -> bool {
        if !self.in_scope(d, &["tr"], Scope::Table) {
            return false;
        }
        self.clear_stack_back_to(d, &["tr", "template", "html"]);
        self.pop(d);
        self.mode = Mode::InTableBody;
        true
    }

    pub(super) fn in_row(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::StartTag(t) => match t.name.as_str() {
                "th" | "td" => {
                    self.clear_stack_back_to(d, &["tr", "template", "html"]);
                    self.insert_html(d, t);
                    self.mode = Mode::InCell;
                    self.afe.push(FormatEntry::Marker);
                    return Step::Done;
                }
                "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" | "tr" => {
                    return if self.close_row(d) { Step::Reprocess(token) } else { Step::Done };
                }
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "tr" => {
                    self.close_row(d);
                    return Step::Done;
                }
                "table" => {
                    return if self.close_row(d) { Step::Reprocess(token) } else { Step::Done };
                }
                "tbody" | "tfoot" | "thead" => {
                    if !self.in_scope(d, &[t.name.as_str()], Scope::Table) {
                        return Step::Done;
                    }
                    return if self.close_row(d) { Step::Reprocess(token) } else { Step::Done };
                }
                "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th" => return Step::Done,
                _ => {}
            },
            _ => {}
        }
        self.in_table(d, token)
    }

    fn close_cell(&mut self, d: &mut Dom) {
        self.generate_implied_end_tags(d, None);
        self.pop_until(d, &["td", "th"]);
        self.clear_afe_to_marker();
        self.mode = Mode::InRow;
    }

    pub(super) fn in_cell(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::EndTag(t) => match t.name.as_str() {
                "td" | "th" => {
                    if self.in_scope(d, &[t.name.as_str()], Scope::Table) {
                        self.generate_implied_end_tags(d, None);
                        self.pop_until(d, &[t.name.as_str()]);
                        self.clear_afe_to_marker();
                        self.mode = Mode::InRow;
                    }
                    return Step::Done;
                }
                "body" | "caption" | "col" | "colgroup" | "html" => return Step::Done,
                "table" | "tbody" | "tfoot" | "thead" | "tr" => {
                    if !self.in_scope(d, &[t.name.as_str()], Scope::Table) {
                        return Step::Done;
                    }
                    self.close_cell(d);
                    return Step::Reprocess(token);
                }
                _ => {}
            },
            Token::StartTag(t)
                if matches!(
                    t.name.as_str(),
                    "caption" | "col" | "colgroup" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
                ) =>
            {
                if !self.in_scope(d, &["td", "th"], Scope::Table) {
                    return Step::Done;
                }
                self.close_cell(d);
                return Step::Reprocess(token);
            }
            _ => {}
        }
        self.in_body(d, token)
    }

    fn close_select(&mut self, d: &mut Dom) -> bool {
        if !self.in_scope(d, &["select"], Scope::Select) {
            return false;
        }
        self.pop_until(d, &["select"]);
        self.reset_insertion_mode(d);
        true
    }

    pub(super) fn in_select(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(s) | Token::Text(s) => self.insert_text(d, s),
            Token::Comment(c) => self.insert_comment(d, c),
            Token::StartTag(t) => match t.name.as_str() {
                "html" => return self.in_body(d, token),
                "option" => {
                    if self.current_is(d, "option") {
                        self.pop(d);
                    }
                    self.insert_html(d, t);
                }
                "optgroup" | "hr" => {
                    if self.current_is(d, "option") {
                        self.pop(d);
                    }
                    if self.current_is(d, "optgroup") {
                        self.pop(d);
                    }
                    self.insert_html(d, t);
                    if t.name == "hr" {
                        self.pop(d);
                    }
                }
                "select" => {
                    self.close_select(d);
                }
                "input" | "keygen" | "textarea" => {
                    if self.close_select(d) {
                        return Step::Reprocess(token);
                    }
                }
                "script" | "template" => return self.in_head(d, token),
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "optgroup" => {
                    let len = self.open.len();
                    if len >= 2 && self.current_is(d, "option") && is_html(d, self.open[len - 2], "optgroup") {
                        self.pop(d);
                    }
                    if self.current_is(d, "optgroup") {
                        self.pop(d);
                    }
                }
                "option" => {
                    if self.current_is(d, "option") {
                        self.pop(d);
                    }
                }
                "select" => {
                    self.close_select(d);
                }
                "template" => return self.in_head(d, token),
                _ => {}
            },
            Token::Eof => return self.in_body(d, token),
            Token::Null | Token::Doctype(_) => {}
        }
        Step::Done
    }

    pub(super) fn in_select_in_table(&mut self, d: &mut Dom, token: Token) -> Step {
        const TABLE_PARTS: [&str; 8] = ["caption", "table", "tbody", "tfoot", "thead", "tr", "td", "th"];
        match &token {
            Token::StartTag(t) if TABLE_PARTS.contains(&t.name.as_str()) => {
                self.pop_until(d, &["select"]);
                self.reset_insertion_mode(d);
                Step::Reprocess(token)
            }
            Token::EndTag(t) if TABLE_PARTS.contains(&t.name.as_str()) => {
                if !self.in_scope(d, &[t.name.as_str()], Scope::Table) {
                    return Step::Done;
                }
                self.pop_until(d, &["select"]);
                self.reset_insertion_mode(d);
                Step::Reprocess(token)
            }
            _ => self.in_select(d, token),
        }
    }

    pub(super) fn in_template(&mut self, d: &mut Dom, token: Token) -> Step {
        let mode = match &token {
            Token::Whitespace(_) | Token::Text(_) | Token::Null | Token::Comment(_) | Token::Doctype(_) => {
                return self.in_body(d, token);
            }
            Token::StartTag(t) => match t.name.as_str() {
                "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style" | "template"
                | "title" => return self.in_head(d, token),
                "caption" | "colgroup" | "tbody" | "tfoot" | "thead" => Mode::InTable,
                "col" => Mode::InColumnGroup,
                "tr" => Mode::InTableBody,
                "td" | "th" => Mode::InRow,
                _ => Mode::InBody,
            },
            Token::EndTag(t) => {
                if t.name == "template" {
                    return self.in_head(d, token);
                }
                return Step::Done;
            }
            Token::Eof => {
                if !self.has_open(d, "template") {
                    self.stop(d);
                    return Step::Done;
                }
                let template = self.open.iter().rev().copied().find(|&n| is_html(d, n, "template"));
                self.pop_until(d, &["template"]);
                self.clear_afe_to_marker();
                self.template_modes.pop();
                self.reset_insertion_mode(d);
                if let Some(template) = template {
                    self.finish_dsd_template(d, template);
                }
                return Step::Reprocess(token);
            }
        };
        self.template_modes.pop();
        self.template_modes.push(mode);
        self.mode = mode;
        Step::Reprocess(token)
    }

    pub(super) fn after_body(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(_) => return self.in_body(d, token),
            Token::Comment(c) => {
                if let Some(&root) = self.open.first() {
                    self.append_comment(d, root, c);
                }
                return Step::Done;
            }
            Token::Doctype(_) => return Step::Done,
            Token::StartTag(t) if t.name == "html" => return self.in_body(d, token),
            Token::EndTag(t) if t.name == "html" => {
                if self.context.is_none() {
                    self.mode = Mode::AfterAfterBody;
                }
                return Step::Done;
            }
            Token::Eof => {
                self.stop(d);
                return Step::Done;
            }
            _ => {}
        }
        self.mode = Mode::InBody;
        Step::Reprocess(token)
    }

    pub(super) fn in_frameset(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(s) => self.insert_text(d, s),
            Token::Comment(c) => self.insert_comment(d, c),
            Token::StartTag(t) => match t.name.as_str() {
                "html" => return self.in_body(d, token),
                "frameset" => {
                    self.insert_html(d, t);
                }
                "frame" => {
                    self.insert_html(d, t);
                    self.pop(d);
                }
                "noframes" => return self.in_head(d, token),
                _ => {}
            },
            Token::EndTag(t) if t.name == "frameset" => {
                if self.open.len() > 1 {
                    self.pop(d);
                    if self.context.is_none() && !self.current_is(d, "frameset") {
                        self.mode = Mode::AfterFrameset;
                    }
                }
            }
            Token::Eof => self.stop(d),
            _ => {}
        }
        Step::Done
    }

    pub(super) fn after_frameset(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(s) => self.insert_text(d, s),
            Token::Comment(c) => self.insert_comment(d, c),
            Token::StartTag(t) if t.name == "html" => return self.in_body(d, token),
            Token::StartTag(t) if t.name == "noframes" => return self.in_head(d, token),
            Token::EndTag(t) if t.name == "html" => self.mode = Mode::AfterAfterFrameset,
            Token::Eof => self.stop(d),
            _ => {}
        }
        Step::Done
    }

    pub(super) fn after_after_body(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Comment(c) => {
                self.append_comment(d, self.doc, c);
                Step::Done
            }
            Token::Doctype(_) | Token::Whitespace(_) => self.in_body(d, token),
            Token::StartTag(t) if t.name == "html" => self.in_body(d, token),
            Token::Eof => {
                self.stop(d);
                Step::Done
            }
            _ => {
                self.mode = Mode::InBody;
                Step::Reprocess(token)
            }
        }
    }

    pub(super) fn after_after_frameset(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Comment(c) => {
                self.append_comment(d, self.doc, c);
                Step::Done
            }
            Token::Doctype(_) | Token::Whitespace(_) => self.in_body(d, token),
            Token::StartTag(t) if t.name == "html" => self.in_body(d, token),
            Token::StartTag(t) if t.name == "noframes" => self.in_head(d, token),
            Token::Eof => {
                self.stop(d);
                Step::Done
            }
            _ => Step::Done,
        }
    }

    // ----- foreign content -----

    /// Pops foreign elements until HTML rules apply again.
    fn leave_foreign_content(&mut self, d: &Dom) {
        while let Some(e) = self.current().and_then(|n| d.element_data(n)) {
            if e.ns == Html || is_mathml_text_integration_point(e) || is_html_integration_point(e) {
                break;
            }
            self.pop(d);
        }
    }

    /// Per SVG 2 §15.2 + HTML §4.12.1.1 step 26, an SVG `<script>` with an
    /// empty `href` (or empty `xlink:href` when `href` is absent) must not run.
    fn svg_script_has_empty_href(d: &Dom, script: NodeId) -> bool {
        let Some(el) = d.element_data(script) else {
            return false;
        };
        if let Some(href) = el
            .attrs
            .iter()
            .find(|a| a.ns == AttrNamespace::None && a.name == "href")
        {
            return href.value.is_empty();
        }
        el.attrs
            .iter()
            .find(|a| a.ns == AttrNamespace::XLink && a.name == "xlink:href")
            .is_some_and(|a| a.value.is_empty())
    }

    /// True if popping foreign elements reaches an HTML element or integration
    /// point other than the synthetic `<html>` root of a foreign-context
    /// fragment parse (WHATWG HTML §13.2.6.5).
    fn can_break_out_of_foreign(&self, d: &Dom) -> bool {
        let foreign_context = self.context.and_then(|c| d.element_data(c)).is_some_and(|e| e.ns != Html);
        for (idx, &n) in self.open.iter().enumerate().rev() {
            let Some(e) = d.element_data(n) else {
                continue;
            };
            if is_mathml_text_integration_point(e) || is_html_integration_point(e) {
                return true;
            }
            if e.ns == Html {
                return !(foreign_context && idx == 0);
            }
        }
        false
    }

    pub(super) fn foreign_content(&mut self, d: &mut Dom, token: Token) -> Step {
        match token {
            Token::Null => self.insert_text(d, "\u{FFFD}"),
            Token::Whitespace(s) => self.insert_text(d, &s),
            Token::Text(s) => {
                self.insert_text(d, &s);
                self.frameset_ok = false;
            }
            Token::Comment(c) => self.insert_comment(d, &c),
            Token::Doctype(_) | Token::Eof => {}
            Token::StartTag(tag) => {
                if is_foreign_breakout(&tag) && self.can_break_out_of_foreign(d) {
                    self.leave_foreign_content(d);
                    return self.html_step(d, self.mode, Token::StartTag(tag));
                }
                let ns = self
                    .adjusted_current()
                    .and_then(|n| d.element_data(n))
                    .map_or(Html, |e| e.ns);
                let el = self.insert_element(d, &tag, ns);
                let is_svg_script = ns == Svg && tag.name == "script";
                if is_svg_script {
                    d.set_script_flags(el, true, self.context.is_some());
                }
                if tag.self_closing {
                    self.pop(d);
                    if is_svg_script && self.context.is_none() {
                        if self.has_inert_template(d) {
                            d.set_script_flags(el, false, false);
                        } else if Self::svg_script_has_empty_href(d, el) {
                            d.set_script_flags(el, true, true);
                        } else {
                            return Step::Script(el);
                        }
                    }
                }
            }
            Token::EndTag(tag) => {
                if tag.name == "script"
                    && self.current().is_some_and(|n| d.is_element(n, Svg, "script"))
                {
                    let script = self.pop(d).expect("current is SVG script");
                    if self.context.is_none() {
                        if self.has_inert_template(d) {
                            d.set_script_flags(script, false, false);
                        } else if Self::svg_script_has_empty_href(d, script) {
                            d.set_script_flags(script, true, true);
                        } else {
                            return Step::Script(script);
                        }
                    }
                    return Step::Done;
                }
                if (tag.name == "br" || tag.name == "p") && self.can_break_out_of_foreign(d) {
                    self.leave_foreign_content(d);
                    return self.html_step(d, self.mode, Token::EndTag(tag));
                }
                let mut i = self.open.len().saturating_sub(1);
                loop {
                    if i == 0 {
                        break;
                    }
                    let matches = d
                        .element_data(self.open[i])
                        .is_some_and(|e| e.tag.eq_ignore_ascii_case(&tag.name));
                    if matches {
                        self.pop_to_len(d, i);
                        break;
                    }
                    i -= 1;
                    if d.element_data(self.open[i]).is_some_and(|e| e.ns == Html) {
                        return self.html_step(d, self.mode, Token::EndTag(tag));
                    }
                }
            }
        }
        Step::Done
    }
}
