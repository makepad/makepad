//! Tree construction of the WHATWG HTML standard (section 13.2.6) and the
//! incremental [`HtmlParser`] that drives it.
//!
//! The parser takes input in chunks, builds the tree as far as the input
//! reaches and pauses after each `</script>` so the caller can run the script,
//! which may insert more input at the cursor (`document.write`).

mod modes_body;
mod modes_table;
mod tables;

use crate::node::{is_form_associated, AttrNamespace, Namespace, NodeId};
use crate::tokenizer::{State, Tag, Token, Tokenizer};
use crate::tree::Dom;

use tables::*;
use Namespace::{Html, MathMl, Svg};

/// Open elements beyond this depth attach to their parent's parent, so the
/// tree stays this shallow however deep the markup nests, as browsers bound
/// their trees. No element is dropped; code that recurses over the tree can
/// rely on the bound.
pub const MAX_TREE_DEPTH: usize = 512;

/// What [`HtmlParser::step`] stopped for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseStep {
    /// All input so far is parsed; feed more or declare the end.
    NeedInput,
    /// A `script` element was closed. Run it, then step again.
    ExecuteScript(NodeId),
    /// The end of the input is parsed; the tree is complete.
    Done,
}

/// The insertion modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Initial,
    BeforeHtml,
    BeforeHead,
    InHead,
    InHeadNoscript,
    AfterHead,
    InBody,
    Text,
    InTable,
    InTableText,
    InCaption,
    InColumnGroup,
    InTableBody,
    InRow,
    InCell,
    InSelect,
    InSelectInTable,
    InTemplate,
    AfterBody,
    InFrameset,
    AfterFrameset,
    AfterAfterBody,
    AfterAfterFrameset,
}

/// The result of handling one token in one mode.
enum Step {
    Done,
    /// Handle the token again in the mode that is now current.
    Reprocess(Token),
    /// A script element is ready to run.
    Script(NodeId),
}

/// An entry of the list of active formatting elements.
#[derive(Debug)]
enum FormatEntry {
    Marker,
    Element(NodeId, Tag),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Default,
    ListItem,
    Button,
    Table,
    Select,
}


/// An incremental HTML parser: the tokenizer and the tree construction state.
#[derive(Debug)]
pub struct HtmlParser {
    tkz: Tokenizer,
    doc: NodeId,
    mode: Mode,
    orig_mode: Mode,
    template_modes: Vec<Mode>,
    /// The stack of open elements, the root first.
    open: Vec<NodeId>,
    /// How many HTML `p` elements `open` holds: with none, the "p in button
    /// scope" test every block start tag makes is answered without a walk.
    open_p: usize,
    /// The list of active formatting elements.
    afe: Vec<FormatEntry>,
    head: Option<NodeId>,
    form: Option<NodeId>,
    scripting: bool,
    frameset_ok: bool,
    foster_parenting: bool,
    /// The context element when parsing a fragment.
    context: Option<NodeId>,
    /// Drop a line feed that directly follows `<pre>`, `<listing>`, `<textarea>`.
    ignore_lf: bool,
    /// Character tokens held back in the "in table text" mode, with whether
    /// each holds non-whitespace.
    pending_table_text: Vec<(String, bool)>,
    stopped: bool,
    max_nodes: Option<usize>,
    node_limit_exceeded: bool,
    detached_body: Option<NodeId>,
    /// True once the first non-empty input chunk has been fed (for single BOM strip).
    seen_input: bool,
    /// Whether `<template shadowrootmode>` attaches declarative shadow roots.
    allow_declarative_shadow_roots: bool,
    /// Open declarative-shadow `<template>` placeholder nodes mapped to their
    /// attached `ShadowRoot` nodes.
    dsd_templates: Vec<(NodeId, NodeId)>,
}

impl HtmlParser {
    /// A parser that builds into the (empty) document `doc`.
    pub fn new(doc: NodeId) -> Self {
        HtmlParser {
            tkz: Tokenizer::new(),
            doc,
            mode: Mode::Initial,
            orig_mode: Mode::Initial,
            template_modes: Vec::new(),
            open: Vec::new(),
            open_p: 0,
            afe: Vec::new(),
            head: None,
            form: None,
            scripting: true,
            frameset_ok: true,
            foster_parenting: false,
            context: None,
            ignore_lf: false,
            pending_table_text: Vec::new(),
            stopped: false,
            max_nodes: None,
            node_limit_exceeded: false,
            detached_body: None,
            seen_input: false,
            allow_declarative_shadow_roots: true,
            dsd_templates: Vec::new(),
        }
    }

    /// Visits every DOM node retained by the parser between steps.
    pub fn visit_retained_nodes(&self, mut f: impl FnMut(NodeId)) {
        f(self.doc);
        for &id in &self.open { f(id); }
        for &(tmpl, shadow) in &self.dsd_templates {
            f(tmpl);
            f(shadow);
        }
        for entry in &self.afe {
            if let FormatEntry::Element(id, _) = entry { f(*id); }
        }
        if let Some(id) = self.head { f(id); }
        if let Some(id) = self.form { f(id); }
        if let Some(id) = self.context { f(id); }
    }

    /// Stops parsing when the number of live arena nodes exceeds the limit.
    pub fn set_max_nodes(&mut self, max_nodes: Option<usize>) {
        self.max_nodes = max_nodes;
    }

    pub fn node_limit_exceeded(&self) -> bool { self.node_limit_exceeded }

    fn over_node_limit(&self, d: &Dom) -> bool {
        self.max_nodes.is_some_and(|limit| d.node_count() > limit)
    }

    /// Sets the scripting flag, which decides whether `noscript` holds raw
    /// text (on, the default) or markup (off). Call before the first `step`.
    pub fn set_scripting(&mut self, enabled: bool) {
        self.scripting = enabled;
    }

    /// Appends a chunk of input. For document parsing, strips one leading
    /// UTF-8 BOM (U+FEFF) on the first non-empty chunk per WHATWG Encoding
    /// §10.1 / HTML §13.2.3.5.
    pub fn feed(&mut self, input: &str) {
        let input = if !self.seen_input && !input.is_empty() {
            self.seen_input = true;
            if self.context.is_none() {
                input.strip_prefix('\u{feff}').unwrap_or(input)
            } else {
                input
            }
        } else {
            input
        };
        self.tkz.feed(input);
    }

    /// Inserts input at the cursor of the script that is running, as
    /// `document.write` does: the text is parsed right after the script's
    /// end tag, before the rest of the fed input.
    pub fn insert_at_cursor(&mut self, input: &str) {
        self.tkz.insert_at_cursor(input);
    }

    /// Declares the end of the input.
    pub fn set_eof(&mut self) {
        self.tkz.set_eof();
    }

    /// Parses as far as the input reaches. Calling it again after
    /// [`ParseStep::ExecuteScript`] means that script has finished.
    pub fn step(&mut self, dom: &mut Dom) -> ParseStep {
        self.tkz.clear_insertion_points();
        self.run(dom)
    }

    /// Parses only the text inserted at the cursor so far, for a
    /// `document.write` call made while a script runs. A nested
    /// [`ParseStep::ExecuteScript`] is answered with [`Self::script_done`]
    /// once that script has run.
    pub fn step_inserted(&mut self, dom: &mut Dom) -> ParseStep {
        self.tkz.set_limited(true);
        let step = self.run(dom);
        self.tkz.set_limited(false);
        step
    }

    /// Tells the parser that the script of the last
    /// [`ParseStep::ExecuteScript`] has finished, which restores the cursor
    /// of the script around it. [`Self::step`] implies it.
    pub fn script_done(&mut self) {
        self.tkz.pop_insertion_point();
    }

    /// Parses a whole document. No script runs.
    /// Strips one leading UTF-8 BOM (U+FEFF) per WHATWG Encoding §10.1 / HTML §13.2.3.5.
    pub fn parse_document(html: &str) -> (Dom, NodeId) {
        let (mut dom, doc) = Dom::new_document();
        let mut parser = HtmlParser::new(doc);
        parser.feed(html);
        parser.set_eof();
        while parser.step(&mut dom) != ParseStep::Done {}
        // A new document has no styles to invalidate (merged `<html>`/`<body>` attributes).
        dom.clear_element_snapshots_unobserved();
        (dom, doc)
    }

    /// Parses `html` as the content of an element with the given name and
    /// namespace (the fragment parsing algorithm behind `innerHTML`) and
    /// returns a new document fragment holding the nodes.
    pub fn parse_fragment(dom: &mut Dom, context_tag: &str, context_ns: Namespace, html: &str) -> NodeId {
        Self::parse_fragment_inner(dom, context_tag, context_ns, html, None, false)
            .expect("unbounded fragment")
    }

    /// Parses a fragment within the arena budget, excluding temporary parser scaffolding.
    /// On exhaustion, discards the partial fragment and preserves the caller's tree.
    pub fn parse_fragment_bounded(
        dom: &mut Dom, context_tag: &str, context_ns: Namespace, html: &str, max_nodes: usize,
    ) -> Option<NodeId> {
        Self::parse_fragment_inner(dom, context_tag, context_ns, html, Some(max_nodes), false)
    }

    /// Like [`Self::parse_fragment_bounded`], enabling declarative shadow DOM
    /// (`<template shadowrootmode=...>`) for `setHTMLUnsafe` / `parseHTMLUnsafe`.
    pub fn parse_fragment_with_declarative_shadow_roots(
        dom: &mut Dom, context_tag: &str, context_ns: Namespace, html: &str, max_nodes: Option<usize>,
    ) -> Option<NodeId> {
        Self::parse_fragment_inner(dom, context_tag, context_ns, html, max_nodes, true)
    }

    fn parse_fragment_inner(
        dom: &mut Dom,
        context_tag: &str,
        context_ns: Namespace,
        html: &str,
        max_nodes: Option<usize>,
        allow_dsd: bool,
    ) -> Option<NodeId> {
        if html.is_empty() { return Some(dom.create_fragment()); }
        let dirty_snap = dom.snapshot_dirty();
        let start = dom.node_count();
        let holder = dom.create_document();
        let context = dom.create_element(context_ns, context_tag);
        let root = dom.create_element(Html, "html");
        let _ = dom.append_child(holder, root);
        let mut parser = HtmlParser::new(holder);
        parser.allow_declarative_shadow_roots = allow_dsd;
        let scaffold = dom.node_count() - start;
        parser.set_max_nodes(max_nodes.map(|max| max.saturating_add(scaffold)));
        parser.context = Some(context);
        if context_ns == Html {
            let state = match context_tag {
                "title" | "textarea" => State::Rcdata,
                "style" | "xmp" | "iframe" | "noembed" | "noframes" => State::Rawtext,
                "script" => State::ScriptData,
                "noscript" if parser.scripting => State::Rawtext,
                "plaintext" => State::Plaintext,
                _ => State::Data,
            };
            parser.tkz.set_state(state);
            if context_tag == "template" {
                parser.template_modes.push(Mode::InTemplate);
            } else if context_tag == "form" {
                parser.form = Some(context);
            }
        }
        parser.open.push(root);
        parser.reset_insertion_mode(dom);
        let mut rest = html;
        while !rest.is_empty() {
            let mut end = rest.len().min(16 * 1024);
            while !rest.is_char_boundary(end) { end -= 1; }
            parser.feed(&rest[..end]);
            rest = &rest[end..];
            let mut step = parser.step(dom);
            while matches!(step, ParseStep::ExecuteScript(_)) { step = parser.step(dom); }
            if parser.node_limit_exceeded() || step == ParseStep::Done { break; }
        }
        if !parser.node_limit_exceeded() {
            parser.set_eof();
            while parser.step(dom) != ParseStep::Done {}
        }
        let fragment = if parser.node_limit_exceeded() {
            None
        } else {
            let fragment = dom.create_fragment();
            let children: Vec<NodeId> = dom.children(root).collect();
            for child in children {
                let _ = dom.append_child(fragment, child);
            }
            Some(fragment)
        };
        dom.free_subtree(holder);
        dom.free_subtree(context);
        if let Some(body) = parser.detached_body { dom.free_subtree(body); }
        dom.restore_dirty(dirty_snap);
        fragment
    }

    fn run(&mut self, d: &mut Dom) -> ParseStep {
        loop {
            if self.stopped {
                return ParseStep::Done;
            }
            if self.node_limit_exceeded || self.over_node_limit(d) {
                self.node_limit_exceeded = true;
                self.stop(d);
                return ParseStep::Done;
            }
            let foreign = self
                .adjusted_current()
                .and_then(|n| d.element_data(n))
                .is_some_and(|e| e.ns != Html);
            self.tkz.set_cdata_allowed(foreign);
            let Some(token) = self.tkz.next_token() else {
                return ParseStep::NeedInput;
            };
            let script = self.process(d, token);
            if self.node_limit_exceeded || self.over_node_limit(d) {
                self.node_limit_exceeded = true;
                self.stop(d);
                return ParseStep::Done;
            }
            if let Some(script) = script {
                self.tkz.push_insertion_point();
                return ParseStep::ExecuteScript(script);
            }
        }
    }

    // ----- the dispatcher -----

    fn process(&mut self, d: &mut Dom, mut token: Token) -> Option<NodeId> {
        if self.ignore_lf {
            self.ignore_lf = false;
            if let Token::Whitespace(s) | Token::Text(s) = &mut token {
                if s.starts_with('\n') {
                    s.remove(0);
                    if s.is_empty() {
                        return None;
                    }
                }
            }
        }
        loop {
            let step = if self.html_rules_apply(d, &token) {
                self.html_step(d, self.mode, token)
            } else {
                self.foreign_content(d, token)
            };
            match step {
                Step::Done => return None,
                Step::Script(node) => return Some(node),
                Step::Reprocess(t) => {
                    if self.node_limit_exceeded || self.over_node_limit(d) {
                        self.node_limit_exceeded = true;
                        return None;
                    }
                    token = t;
                }
            }
        }
    }

    fn html_rules_apply(&self, d: &Dom, token: &Token) -> bool {
        let Some(e) = self.adjusted_current().and_then(|n| d.element_data(n)) else {
            return true;
        };
        if e.ns == Html || matches!(token, Token::Eof) {
            return true;
        }
        let is_char = matches!(token, Token::Whitespace(_) | Token::Text(_) | Token::Null);
        if is_mathml_text_integration_point(e) {
            match token {
                Token::StartTag(t) if t.name != "mglyph" && t.name != "malignmark" => return true,
                _ if is_char => return true,
                _ => {}
            }
        }
        if e.ns == MathMl && e.tag == "annotation-xml" {
            if let Token::StartTag(t) = token {
                if t.name == "svg" {
                    return true;
                }
            }
        }
        is_html_integration_point(e) && (is_char || matches!(token, Token::StartTag(_)))
    }

    fn html_step(&mut self, d: &mut Dom, mode: Mode, token: Token) -> Step {
        match mode {
            Mode::Initial => self.initial(d, token),
            Mode::BeforeHtml => self.before_html(d, token),
            Mode::BeforeHead => self.before_head(d, token),
            Mode::InHead => self.in_head(d, token),
            Mode::InHeadNoscript => self.in_head_noscript(d, token),
            Mode::AfterHead => self.after_head(d, token),
            Mode::InBody => self.in_body(d, token),
            Mode::Text => self.text(d, token),
            Mode::InTable => self.in_table(d, token),
            Mode::InTableText => self.in_table_text(d, token),
            Mode::InCaption => self.in_caption(d, token),
            Mode::InColumnGroup => self.in_column_group(d, token),
            Mode::InTableBody => self.in_table_body(d, token),
            Mode::InRow => self.in_row(d, token),
            Mode::InCell => self.in_cell(d, token),
            Mode::InSelect => self.in_select(d, token),
            Mode::InSelectInTable => self.in_select_in_table(d, token),
            Mode::InTemplate => self.in_template(d, token),
            Mode::AfterBody => self.after_body(d, token),
            Mode::InFrameset => self.in_frameset(d, token),
            Mode::AfterFrameset => self.after_frameset(d, token),
            Mode::AfterAfterBody => self.after_after_body(d, token),
            Mode::AfterAfterFrameset => self.after_after_frameset(d, token),
        }
    }

    // ----- the stack of open elements -----

    fn current(&self) -> Option<NodeId> {
        self.open.last().copied()
    }

    fn adjusted_current(&self) -> Option<NodeId> {
        match self.context {
            Some(context) if self.open.len() == 1 => Some(context),
            _ => self.current(),
        }
    }

    fn current_is(&self, d: &Dom, tag: &str) -> bool {
        self.current().is_some_and(|n| is_html(d, n, tag))
    }

    fn current_is_any(&self, d: &Dom, tags: &[&str]) -> bool {
        self.current().is_some_and(|n| is_html_any(d, n, tags))
    }

    fn push(&mut self, d: &Dom, node: NodeId) {
        if is_html(d, node, "p") {
            self.open_p += 1;
        }
        self.open.push(node);
    }

    fn pop(&mut self, d: &Dom) -> Option<NodeId> {
        let node = self.open.pop()?;
        if is_html(d, node, "p") {
            self.open_p -= 1;
        }
        Some(node)
    }

    fn remove_open_at(&mut self, d: &Dom, index: usize) {
        let node = self.open.remove(index);
        if is_html(d, node, "p") {
            self.open_p -= 1;
        }
    }

    fn open_index(&self, node: NodeId) -> Option<usize> {
        self.open.iter().rposition(|&n| n == node)
    }

    /// Pops down to and including the first HTML element with one of `tags`.
    fn pop_until(&mut self, d: &Dom, tags: &[&str]) {
        while let Some(node) = self.pop(d) {
            if is_html_any(d, node, tags) {
                break;
            }
        }
    }

    /// Pops until the stack is `len` elements long.
    fn pop_to_len(&mut self, d: &Dom, len: usize) {
        while self.open.len() > len {
            self.pop(d);
        }
    }

    fn has_open(&self, d: &Dom, tag: &str) -> bool {
        self.open.iter().any(|&n| is_html(d, n, tag))
    }

    pub(super) fn dsd_shadow(&self, template: NodeId) -> Option<NodeId> {
        self.dsd_templates.iter().rev().find(|&&(t, _)| t == template).map(|&(_, s)| s)
    }

    /// True when an inert (non-declarative-shadow-DOM) `<template>` is open.
    pub(super) fn has_inert_template(&self, d: &Dom) -> bool {
        self.open.iter().any(|&n| is_html(d, n, "template") && self.dsd_shadow(n).is_none())
    }

    pub(super) fn finish_dsd_template(&mut self, d: &mut Dom, template: NodeId) {
        if let Some(pos) = self.dsd_templates.iter().rposition(|&(t, _)| t == template) {
            self.dsd_templates.remove(pos);
            d.free_subtree(template);
        }
    }

    fn in_scope(&self, d: &Dom, tags: &[&str], scope: Scope) -> bool {
        for &node in self.open.iter().rev() {
            let Some(e) = d.element_data(node) else {
                continue;
            };
            if e.ns == Html && tags.contains(&e.tag.as_str()) {
                return true;
            }
            if is_scope_boundary(e, scope) {
                return false;
            }
        }
        false
    }

    fn node_in_scope(&self, d: &Dom, target: NodeId) -> bool {
        for &node in self.open.iter().rev() {
            if node == target {
                return true;
            }
            if d.element_data(node).is_some_and(|e| is_scope_boundary(e, Scope::Default)) {
                return false;
            }
        }
        false
    }

    fn p_in_button_scope(&self, d: &Dom) -> bool {
        self.open_p > 0 && self.in_scope(d, &["p"], Scope::Button)
    }

    fn generate_implied_end_tags(&mut self, d: &Dom, except: Option<&str>) {
        while let Some(e) = self.current().and_then(|n| d.element_data(n)) {
            let implied = e.ns == Html
                && matches!(
                    e.tag.as_str(),
                    "dd" | "dt" | "li" | "optgroup" | "option" | "p" | "rb" | "rp" | "rt" | "rtc"
                )
                && except != Some(e.tag.as_str());
            if !implied {
                break;
            }
            self.pop(d);
        }
    }

    fn generate_all_implied_end_tags_thoroughly(&mut self, d: &Dom) {
        while self.current_is_any(
            d,
            &[
                "caption", "colgroup", "dd", "dt", "li", "optgroup", "option", "p", "rb", "rp", "rt", "rtc",
                "tbody", "td", "tfoot", "th", "thead", "tr",
            ],
        ) {
            self.pop(d);
        }
    }

    fn close_p(&mut self, d: &Dom) {
        self.generate_implied_end_tags(d, Some("p"));
        self.pop_until(d, &["p"]);
    }

    fn close_p_if_in_button_scope(&mut self, d: &Dom) {
        if self.p_in_button_scope(d) {
            self.close_p(d);
        }
    }

    fn clear_stack_back_to(&mut self, d: &Dom, tags: &[&str]) {
        while self.current().is_some() && !self.current_is_any(d, tags) {
            self.pop(d);
        }
    }

    fn stop(&mut self, d: &mut Dom) {
        for (tmpl, _) in self.dsd_templates.drain(..) {
            d.free_subtree(tmpl);
        }
        self.open.clear();
        self.open_p = 0;
        self.stopped = true;
    }

    // ----- the list of active formatting elements -----

    fn afe_index(&self, node: NodeId) -> Option<usize> {
        self.afe.iter().rposition(|e| matches!(e, FormatEntry::Element(n, _) if *n == node))
    }

    /// The last formatting element named `name` after the last marker.
    fn afe_after_marker(&self, name: &str) -> Option<usize> {
        for (i, entry) in self.afe.iter().enumerate().rev() {
            match entry {
                FormatEntry::Marker => return None,
                FormatEntry::Element(_, tag) if tag.name == name => return Some(i),
                FormatEntry::Element(..) => {}
            }
        }
        None
    }

    /// Pushes a formatting element, keeping at most three equal ones after
    /// the last marker (the "Noah's Ark" clause).
    fn push_format(&mut self, node: NodeId, tag: Tag) {
        let mut equal = 0;
        let mut earliest = None;
        for (i, entry) in self.afe.iter().enumerate().rev() {
            match entry {
                FormatEntry::Marker => break,
                FormatEntry::Element(_, t) => {
                    if t.name == tag.name && same_attrs(t, &tag) {
                        equal += 1;
                        earliest = Some(i);
                    }
                }
            }
        }
        if equal >= 3 {
            if let Some(i) = earliest {
                self.afe.remove(i);
            }
        }
        self.afe.push(FormatEntry::Element(node, tag));
    }

    fn clear_afe_to_marker(&mut self) {
        while let Some(entry) = self.afe.pop() {
            if matches!(entry, FormatEntry::Marker) {
                break;
            }
        }
    }

    fn afe_entry_is_open(&self, index: usize) -> bool {
        match &self.afe[index] {
            FormatEntry::Marker => true,
            FormatEntry::Element(node, _) => self.open.iter().rev().any(|n| n == node),
        }
    }

    fn reconstruct_formatting(&mut self, d: &mut Dom) {
        if self.afe.is_empty() || self.afe_entry_is_open(self.afe.len() - 1) {
            return;
        }
        let mut first = self.afe.len() - 1;
        while first > 0 && !self.afe_entry_is_open(first - 1) {
            first -= 1;
        }
        for i in first..self.afe.len() {
            if self.over_node_limit(d) {
                self.node_limit_exceeded = true;
                return;
            }
            let FormatEntry::Element(_, tag) = &self.afe[i] else {
                continue;
            };
            let tag = tag.clone();
            let node = self.insert_html(d, &tag);
            self.afe[i] = FormatEntry::Element(node, tag);
        }
    }

    // ----- creating and inserting nodes -----

    /// The "appropriate place for inserting a node": a parent and the child
    /// to insert before (`None` appends).
    fn appropriate_place(&self, d: &Dom, override_target: Option<NodeId>) -> (NodeId, Option<NodeId>) {
        let target = override_target.or(self.current()).unwrap_or(self.doc);
        let mut parent = target;
        let mut before = None;
        if self.foster_parenting && is_html_any(d, target, &["table", "tbody", "tfoot", "thead", "tr"]) {
            let last_template = self.open.iter().rposition(|&n| is_html(d, n, "template"));
            let last_table = self.open.iter().rposition(|&n| is_html(d, n, "table"));
            match (last_template, last_table) {
                (Some(template), table) if table.is_none_or(|table| template > table) => {
                    parent = self.open[template];
                }
                (_, None) => parent = self.open.first().copied().unwrap_or(target),
                (_, Some(table)) => {
                    let node = self.open[table];
                    match d.parent(node) {
                        Some(p) => {
                            parent = p;
                            before = Some(node);
                        }
                        None => parent = self.open[table.saturating_sub(1)],
                    }
                }
            }
        } else if self.open.len() > MAX_TREE_DEPTH && override_target.is_none() {
            if let Some(above) = d.parent(target).filter(|&p| d.element_data(p).is_some()) {
                parent = above;
            }
        }
        if before.is_none() {
            if let Some(shadow) = self.dsd_shadow(parent) {
                parent = shadow;
            } else if let Some(content) = d.template_content(parent) {
                parent = content;
            }
        }
        (parent, before)
    }

    fn insert_at(&mut self, d: &mut Dom, node: NodeId, place: (NodeId, Option<NodeId>)) {
        // The tree may have been changed by a script in ways the standard's
        // parser never produces; an insertion the DOM refuses is dropped.
        let _ = d.insert_before(place.0, node, place.1);
    }

    fn create_element_for(&mut self, d: &mut Dom, tag: &Tag, ns: Namespace, intended_parent: NodeId) -> NodeId {
        let name = match ns {
            Svg => svg_tag_name(&tag.name).unwrap_or(&tag.name),
            _ => &tag.name,
        };
        let el = d.create_element(ns, name);
        for (attr, value) in &tag.attrs {
            match ns {
                Html => d.set_attr(el, attr, value),
                Svg => d.set_attr_ns(el, foreign_attr_namespace(attr), svg_attr_name(attr).unwrap_or(attr), value),
                MathMl => {
                    let name = if attr == "definitionurl" { "definitionURL" } else { attr };
                    d.set_attr_ns(el, foreign_attr_namespace(attr), name, value);
                }
            }
        }
        if ns == Html && is_form_associated(&tag.name) {
            if let Some(form) = self.form {
                let listed = tag.name != "img";
                if !self.has_open(d, "template")
                    && !(listed && tag.attr("form").is_some())
                    && d.subtree_root(intended_parent) == d.subtree_root(form)
                {
                    if let Some(state) = d.form_state_mut(el) {
                        state.owner = Some(form);
                    }
                }
            }
        }
        el
    }

    fn insert_element(&mut self, d: &mut Dom, tag: &Tag, ns: Namespace) -> NodeId {
        let place = self.appropriate_place(d, None);
        let el = self.create_element_for(d, tag, ns, place.0);
        self.insert_at(d, el, place);
        self.push(d, el);
        el
    }

    fn insert_html(&mut self, d: &mut Dom, tag: &Tag) -> NodeId {
        self.insert_element(d, tag, Html)
    }

    fn insert_text(&mut self, d: &mut Dom, text: &str) {
        let (parent, before) = self.appropriate_place(d, None);
        if d.node(parent).is_some_and(|n| n.is_document()) {
            return;
        }
        let previous = match before {
            Some(b) => d.prev_sibling(b),
            None => d.last_child(parent),
        };
        match previous {
            Some(prev) if d.node(prev).is_some_and(|n| n.is_text()) => d.append_character_data(prev, text),
            _ => {
                let node = d.create_text(text);
                self.insert_at(d, node, (parent, before));
            }
        }
    }

    fn insert_comment(&mut self, d: &mut Dom, data: &str) {
        let place = self.appropriate_place(d, None);
        let node = d.create_comment(data);
        self.insert_at(d, node, place);
    }

    fn append_comment(&mut self, d: &mut Dom, parent: NodeId, data: &str) {
        let node = d.create_comment(data);
        self.insert_at(d, node, (parent, None));
    }

    /// The generic raw text and RCDATA element parsing algorithms.
    fn parse_text_element(&mut self, d: &mut Dom, tag: &Tag, state: State) {
        self.insert_html(d, tag);
        self.tkz.set_state(state);
        self.orig_mode = self.mode;
        self.mode = Mode::Text;
    }

    fn merge_attrs(d: &mut Dom, el: NodeId, tag: &Tag) {
        for (name, value) in &tag.attrs {
            if !d.element_data(el).is_some_and(|e| e.attr_ns(AttrNamespace::None, name).is_some()) {
                d.set_attr(el, name, value);
            }
        }
    }

    fn reset_insertion_mode(&mut self, d: &Dom) {
        for i in (0..self.open.len()).rev() {
            let last = i == 0;
            let node = match self.context {
                Some(context) if last => context,
                _ => self.open[i],
            };
            let Some(e) = d.element_data(node).filter(|e| e.ns == Html) else {
                if last {
                    break;
                }
                continue;
            };
            let mode = match e.tag.as_str() {
                "select" => {
                    let mut mode = Mode::InSelect;
                    if !last {
                        for &ancestor in self.open[..i].iter().rev() {
                            if is_html(d, ancestor, "template") {
                                break;
                            }
                            if is_html(d, ancestor, "table") {
                                mode = Mode::InSelectInTable;
                                break;
                            }
                        }
                    }
                    mode
                }
                "td" | "th" if !last => Mode::InCell,
                "tr" => Mode::InRow,
                "tbody" | "thead" | "tfoot" => Mode::InTableBody,
                "caption" => Mode::InCaption,
                "colgroup" => Mode::InColumnGroup,
                "table" => Mode::InTable,
                "template" => self.template_modes.last().copied().unwrap_or(Mode::InBody),
                "head" if !last => Mode::InHead,
                "body" => Mode::InBody,
                "frameset" => Mode::InFrameset,
                "html" => {
                    if self.head.is_none() {
                        Mode::BeforeHead
                    } else {
                        Mode::AfterHead
                    }
                }
                _ if last => Mode::InBody,
                _ => continue,
            };
            self.mode = mode;
            return;
        }
        self.mode = Mode::InBody;
    }

}
