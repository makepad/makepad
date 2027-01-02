//! Document preamble, `<head>`, `<body>`, text and adoption-agency insertion modes.

use crate::node::{Namespace, NodeId, QuirksMode, ShadowMode, ShadowRootOptions, SlotAssignmentMode};
use crate::tokenizer::{State, Tag, Token};
use crate::tree::Dom;

use super::tables::*;
use super::{FormatEntry, HtmlParser, Mode, Scope, Step};
use Namespace::{Html, MathMl, Svg};

impl HtmlParser {
    // ----- the insertion modes -----

    pub(super) fn initial(&mut self, d: &mut Dom, token: Token) -> Step {
        match token {
            Token::Whitespace(_) => Step::Done,
            Token::Comment(c) => {
                self.append_comment(d, self.doc, &c);
                Step::Done
            }
            Token::Doctype(doctype) => {
                let node = d.create_doctype(
                    doctype.name.as_deref().unwrap_or(""),
                    doctype.public_id.as_deref().unwrap_or(""),
                    doctype.system_id.as_deref().unwrap_or(""),
                );
                self.insert_at(d, node, (self.doc, None));
                d.set_quirks_mode(self.doc, quirks_from_doctype(&doctype));
                self.mode = Mode::BeforeHtml;
                Step::Done
            }
            token => {
                d.set_quirks_mode(self.doc, QuirksMode::Quirks);
                self.mode = Mode::BeforeHtml;
                Step::Reprocess(token)
            }
        }
    }

    pub(super) fn before_html(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Doctype(_) | Token::Whitespace(_) => return Step::Done,
            Token::Comment(c) => {
                self.append_comment(d, self.doc, c);
                return Step::Done;
            }
            Token::StartTag(t) if t.name == "html" => {
                let el = self.create_element_for(d, t, Html, self.doc);
                self.insert_at(d, el, (self.doc, None));
                self.push(d, el);
                self.mode = Mode::BeforeHead;
                return Step::Done;
            }
            Token::EndTag(t) if !matches!(t.name.as_str(), "head" | "body" | "html" | "br") => return Step::Done,
            _ => {}
        }
        let el = d.create_element(Html, "html");
        self.insert_at(d, el, (self.doc, None));
        self.push(d, el);
        self.mode = Mode::BeforeHead;
        Step::Reprocess(token)
    }

    pub(super) fn before_head(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Whitespace(_) | Token::Doctype(_) => return Step::Done,
            Token::Comment(c) => {
                self.insert_comment(d, c);
                return Step::Done;
            }
            Token::StartTag(t) if t.name == "html" => return self.in_body(d, token),
            Token::StartTag(t) if t.name == "head" => {
                self.head = Some(self.insert_html(d, t));
                self.mode = Mode::InHead;
                return Step::Done;
            }
            Token::EndTag(t) if !matches!(t.name.as_str(), "head" | "body" | "html" | "br") => return Step::Done,
            _ => {}
        }
        self.head = Some(self.insert_html(d, &Tag::named("head")));
        self.mode = Mode::InHead;
        Step::Reprocess(token)
    }

    pub(super) fn in_head(&mut self, d: &mut Dom, token: Token) -> Step {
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
                "base" | "basefont" | "bgsound" | "link" | "meta" => {
                    self.insert_html(d, t);
                    self.pop(d);
                    return Step::Done;
                }
                "title" => {
                    self.parse_text_element(d, t, State::Rcdata);
                    return Step::Done;
                }
                "noscript" if !self.scripting => {
                    self.insert_html(d, t);
                    self.mode = Mode::InHeadNoscript;
                    return Step::Done;
                }
                "noscript" | "noframes" | "style" => {
                    self.parse_text_element(d, t, State::Rawtext);
                    return Step::Done;
                }
                "script" => {
                    let el = self.insert_html(d, t);
                    d.set_script_flags(el, true, self.context.is_some() && self.stream.is_none());
                    if let Some(script) = d.element_mut(el) { script.script_line = self.tkz.source_line(); }
                    self.tkz.set_state(State::ScriptData);
                    self.orig_mode = self.mode;
                    self.mode = Mode::Text;
                    return Step::Done;
                }
                "template" => {
                    if self.template_modes.len() >= super::MAX_TREE_DEPTH {
                        // Keep the node, but fold this scope into the last
                        // inert template. Match its end tag before resuming.
                        self.insert_html(d, t);
                        self.pop(d);
                        self.folded_templates += 1;
                        self.flattened_elements += 1;
                        return Step::Done;
                    }
                    let detached = if self.template_modes.len() + 1 == super::MAX_TREE_DEPTH {
                        None
                    } else {
                        self.try_open_declarative_shadow_root(d, t).or_else(|| self.try_open_patch(d, t))
                    };
                    if let Some(tmpl) = detached {
                        self.push(d, tmpl);
                    } else {
                        self.insert_html(d, t);
                    }
                    self.afe.push(FormatEntry::Marker);
                    self.frameset_ok = false;
                    self.mode = Mode::InTemplate;
                    self.template_modes.push(Mode::InTemplate);
                    return Step::Done;
                }
                "head" => return Step::Done,
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "head" => {
                    self.pop(d);
                    self.mode = Mode::AfterHead;
                    return Step::Done;
                }
                "template" => {
                    if self.folded_templates > 0 {
                        self.folded_templates -= 1;
                        return Step::Done;
                    }
                    if self.has_open(d, "template") {
                        self.generate_all_implied_end_tags_thoroughly(d);
                        let template = self.open.iter().rev().copied().find(|&n| is_html(d, n, "template"));
                        self.pop_until(d, &["template"]);
                        self.clear_afe_to_marker();
                        self.template_modes.pop();
                        self.reset_insertion_mode(d);
                        if let Some(template) = template {
                            self.finish_dsd_template(d, template);
                            self.finish_patch(d, template);
                        }
                    }
                    return Step::Done;
                }
                "body" | "html" | "br" => {}
                _ => return Step::Done,
            },
            _ => {}
        }
        self.pop(d);
        self.mode = Mode::AfterHead;
        Step::Reprocess(token)
    }

    /// Declarative shadow DOM (WHATWG HTML §13.2.6.4.4): at `<template shadowrootmode>`
    /// start-tag time, attaches the shadow root to the host (parsing
    /// `shadowrootdelegatesfocus`, `shadowrootslotassignment="manual"`,
    /// `shadowrootclonable`, and `shadowrootserializable`) and returns a
    /// detached placeholder `<template>` pushed onto `self.open` whose children
    /// stream directly into the attached shadow root. When the host cannot take
    /// a shadow root or declarative shadow DOM is disabled, returns `None` so
    /// the caller inserts an ordinary `<template>` element.
    fn try_open_declarative_shadow_root(&mut self, d: &mut Dom, tag: &Tag) -> Option<NodeId> {
        if !self.allow_declarative_shadow_roots {
            return None;
        }
        let mode = match tag.attr("shadowrootmode") {
            Some(m) if m.eq_ignore_ascii_case("open") => ShadowMode::Open,
            Some(m) if m.eq_ignore_ascii_case("closed") => ShadowMode::Closed,
            _ => return None,
        };
        let (host, before) = self.appropriate_place(d, None);
        if before.is_some() {
            return None;
        }
        let slot_assignment = match tag.attr("shadowrootslotassignment") {
            Some(v) if v.eq_ignore_ascii_case("manual") => SlotAssignmentMode::Manual,
            _ => SlotAssignmentMode::Named,
        };
        let options = ShadowRootOptions {
            mode,
            delegates_focus: tag.attr("shadowrootdelegatesfocus").is_some(),
            slot_assignment,
            clonable: tag.attr("shadowrootclonable").is_some(),
            serializable: tag.attr("shadowrootserializable").is_some(),
        };
        let shadow = d.attach_shadow_with_options(host, options).ok()?;
        let placeholder = d.create_element(Html, "template");
        self.dsd_templates.push((placeholder, shadow));
        Some(placeholder)
    }

    pub(super) fn in_head_noscript(&mut self, d: &mut Dom, token: Token) -> Step {
        match &token {
            Token::Doctype(_) => return Step::Done,
            Token::Whitespace(_) | Token::Comment(_) => return self.in_head(d, token),
            Token::StartTag(t) => match t.name.as_str() {
                "html" => return self.in_body(d, token),
                "basefont" | "bgsound" | "link" | "meta" | "noframes" | "style" => return self.in_head(d, token),
                "head" | "noscript" => return Step::Done,
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "noscript" => {
                    self.pop(d);
                    self.mode = Mode::InHead;
                    return Step::Done;
                }
                "br" => {}
                _ => return Step::Done,
            },
            _ => {}
        }
        self.pop(d);
        self.mode = Mode::InHead;
        Step::Reprocess(token)
    }

    pub(super) fn after_head(&mut self, d: &mut Dom, token: Token) -> Step {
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
                "body" => {
                    self.insert_html(d, t);
                    self.frameset_ok = false;
                    self.mode = Mode::InBody;
                    return Step::Done;
                }
                "frameset" => {
                    self.insert_html(d, t);
                    self.mode = Mode::InFrameset;
                    return Step::Done;
                }
                "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style" | "template"
                | "title" => {
                    let Some(head) = self.head else {
                        return Step::Done;
                    };
                    self.push(d, head);
                    let step = self.in_head(d, token);
                    if let Some(index) = self.open_index(head) {
                        self.remove_open_at(d, index);
                    }
                    return step;
                }
                "head" => return Step::Done,
                _ => {}
            },
            Token::EndTag(t) => match t.name.as_str() {
                "template" => return self.in_head(d, token),
                "body" | "html" | "br" => {}
                _ => return Step::Done,
            },
            _ => {}
        }
        self.insert_html(d, &Tag::named("body"));
        self.mode = Mode::InBody;
        Step::Reprocess(token)
    }

    pub(super) fn in_body(&mut self, d: &mut Dom, token: Token) -> Step {
        match token {
            Token::Null | Token::Doctype(_) => Step::Done,
            Token::Whitespace(s) => {
                self.reconstruct_formatting(d);
                self.insert_text(d, &s);
                Step::Done
            }
            Token::Text(s) => {
                self.reconstruct_formatting(d);
                self.insert_text(d, &s);
                self.frameset_ok = false;
                Step::Done
            }
            Token::Comment(c) => {
                self.insert_comment(d, &c);
                Step::Done
            }
            Token::StartTag(mut tag) => {
                let step = self.in_body_start(d, &mut tag);
                self.tkz.recycle(&mut tag);
                step
            }
            Token::EndTag(tag) => self.in_body_end(d, tag),
            Token::Eof => {
                if !self.template_modes.is_empty() {
                    return self.in_template(d, Token::Eof);
                }
                self.stop(d);
                Step::Done
            }
        }
    }

    fn in_body_start(&mut self, d: &mut Dom, tag: &mut Tag) -> Step {
        match tag.name.as_str() {
            "html" => {
                if !self.has_open(d, "template") {
                    if let Some(&root) = self.open.first() {
                        Self::merge_attrs(d, root, tag);
                    }
                }
            }
            "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style" | "template"
            | "title" => return self.in_head(d, Token::StartTag(std::mem::take(tag))),
            "body" => {
                let body = self.open.get(1).copied().filter(|&n| is_html(d, n, "body"));
                if let Some(body) = body {
                    if !self.has_open(d, "template") {
                        self.frameset_ok = false;
                        Self::merge_attrs(d, body, tag);
                    }
                }
            }
            "frameset" => {
                let body = self.open.get(1).copied().filter(|&n| is_html(d, n, "body"));
                if let Some(body) = body {
                    if self.frameset_ok {
                        d.detach(body);
                        if self.context.is_some() { self.detached_body = Some(body); }
                        self.pop_to_len(d, 1);
                        self.insert_html(d, tag);
                        self.mode = Mode::InFrameset;
                    }
                }
            }
            "address" | "article" | "aside" | "blockquote" | "center" | "details" | "dialog" | "dir" | "div"
            | "dl" | "fieldset" | "figcaption" | "figure" | "footer" | "header" | "hgroup" | "main" | "menu"
            | "nav" | "ol" | "p" | "search" | "section" | "summary" | "ul" => {
                self.close_p_if_in_button_scope(d);
                self.insert_html(d, tag);
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.close_p_if_in_button_scope(d);
                if self.current_is_any(d, &HEADINGS) {
                    self.pop(d);
                }
                self.insert_html(d, tag);
            }
            "pre" | "listing" => {
                self.close_p_if_in_button_scope(d);
                self.insert_html(d, tag);
                self.ignore_lf = true;
                self.frameset_ok = false;
            }
            "form" => {
                let in_template = self.has_open(d, "template");
                if self.form.is_none() || in_template {
                    self.close_p_if_in_button_scope(d);
                    let el = self.insert_html(d, tag);
                    if !in_template {
                        self.form = Some(el);
                    }
                }
            }
            "li" | "dd" | "dt" => {
                self.frameset_ok = false;
                let closes: &[&str] = if tag.name == "li" { &["li"] } else { &["dd", "dt"] };
                for i in (0..self.open.len()).rev() {
                    let node = self.open[i];
                    let Some(e) = d.element_data(node) else {
                        continue;
                    };
                    if e.ns == Html && closes.contains(&e.tag.as_str()) {
                        let name = e.tag.clone();
                        self.generate_implied_end_tags(d, Some(&name));
                        self.pop_until(d, &[name.as_str()]);
                        break;
                    }
                    if is_special(e) && !is_html_any(d, node, &["address", "div", "p"]) {
                        break;
                    }
                }
                self.close_p_if_in_button_scope(d);
                self.insert_html(d, tag);
            }
            "plaintext" => {
                self.close_p_if_in_button_scope(d);
                self.insert_html(d, tag);
                self.tkz.set_state(State::Plaintext);
            }
            "button" => {
                if self.in_scope(d, &["button"], Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                    self.pop_until(d, &["button"]);
                }
                self.reconstruct_formatting(d);
                self.insert_html(d, tag);
                self.frameset_ok = false;
            }
            "a" => {
                if let Some(index) = self.afe_after_marker("a") {
                    let FormatEntry::Element(old, _) = self.afe[index] else {
                        return Step::Done;
                    };
                    self.adoption_agency(d, "a");
                    if let Some(i) = self.afe_index(old) {
                        self.remove_format(i);
                    }
                    if let Some(i) = self.open_index(old) {
                        self.remove_open_at(d, i);
                    }
                }
                self.reconstruct_formatting(d);
                let el = self.insert_html(d, tag);
                self.push_format(el, std::mem::take(tag));
            }
            "b" | "big" | "code" | "em" | "font" | "i" | "s" | "small" | "strike" | "strong" | "tt" | "u" => {
                self.reconstruct_formatting(d);
                let el = self.insert_html(d, tag);
                self.push_format(el, std::mem::take(tag));
            }
            "nobr" => {
                self.reconstruct_formatting(d);
                if self.in_scope(d, &["nobr"], Scope::Default) {
                    self.adoption_agency(d, "nobr");
                    self.reconstruct_formatting(d);
                }
                let el = self.insert_html(d, tag);
                self.push_format(el, std::mem::take(tag));
            }
            "applet" | "marquee" | "object" => {
                self.reconstruct_formatting(d);
                self.insert_html(d, tag);
                self.afe.push(FormatEntry::Marker);
                self.frameset_ok = false;
            }
            "table" => {
                if d.quirks_mode(self.doc) != QuirksMode::Quirks {
                    self.close_p_if_in_button_scope(d);
                }
                self.insert_html(d, tag);
                self.frameset_ok = false;
                self.mode = Mode::InTable;
            }
            "area" | "br" | "embed" | "img" | "keygen" | "wbr" => {
                self.reconstruct_formatting(d);
                self.insert_html(d, tag);
                self.pop(d);
                self.frameset_ok = false;
            }
            "input" => {
                self.reconstruct_formatting(d);
                self.insert_html(d, tag);
                self.pop(d);
                if !tag.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("hidden")) {
                    self.frameset_ok = false;
                }
            }
            "param" | "source" | "track" => {
                self.insert_html(d, tag);
                self.pop(d);
            }
            "hr" => {
                self.close_p_if_in_button_scope(d);
                self.insert_html(d, tag);
                self.pop(d);
                self.frameset_ok = false;
            }
            "image" => {
                tag.name = "img".into();
                return Step::Reprocess(Token::StartTag(std::mem::take(tag)));
            }
            "textarea" => {
                self.insert_html(d, tag);
                self.ignore_lf = true;
                self.tkz.set_state(State::Rcdata);
                self.orig_mode = self.mode;
                self.frameset_ok = false;
                self.mode = Mode::Text;
            }
            "xmp" => {
                self.close_p_if_in_button_scope(d);
                self.reconstruct_formatting(d);
                self.frameset_ok = false;
                self.parse_text_element(d, tag, State::Rawtext);
            }
            "iframe" => {
                self.frameset_ok = false;
                self.parse_text_element(d, tag, State::Rawtext);
            }
            "noembed" => self.parse_text_element(d, tag, State::Rawtext),
            "noscript" if self.scripting => self.parse_text_element(d, tag, State::Rawtext),
            "select" => {
                self.reconstruct_formatting(d);
                self.insert_html(d, tag);
                self.frameset_ok = false;
                self.mode = match self.mode {
                    Mode::InTable | Mode::InCaption | Mode::InTableBody | Mode::InRow | Mode::InCell => {
                        Mode::InSelectInTable
                    }
                    _ => Mode::InSelect,
                };
            }
            "optgroup" | "option" => {
                if self.current_is(d, "option") {
                    self.pop(d);
                }
                self.reconstruct_formatting(d);
                self.insert_html(d, tag);
            }
            "rb" | "rtc" => {
                if self.in_scope(d, &["ruby"], Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                }
                self.insert_html(d, tag);
            }
            "rp" | "rt" => {
                if self.in_scope(d, &["ruby"], Scope::Default) {
                    self.generate_implied_end_tags(d, Some("rtc"));
                }
                self.insert_html(d, tag);
            }
            "math" | "svg" => {
                self.reconstruct_formatting(d);
                let ns = if tag.name == "math" { MathMl } else { Svg };
                self.insert_element(d, tag, ns);
                if tag.self_closing {
                    self.pop(d);
                }
            }
            "caption" | "col" | "colgroup" | "frame" | "head" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr" => {}
            _ => {
                self.reconstruct_formatting(d);
                self.insert_html(d, tag);
            }
        }
        Step::Done
    }

    fn in_body_end(&mut self, d: &mut Dom, tag: Tag) -> Step {
        let name = tag.name.as_str();
        match name {
            "template" => return self.in_head(d, Token::EndTag(tag)),
            "body" | "html" => {
                if self.in_scope(d, &["body"], Scope::Default) {
                    self.mode = Mode::AfterBody;
                    if name == "html" {
                        return Step::Reprocess(Token::EndTag(tag));
                    }
                }
            }
            "address" | "article" | "aside" | "blockquote" | "button" | "center" | "details" | "dialog" | "dir"
            | "div" | "dl" | "fieldset" | "figcaption" | "figure" | "footer" | "header" | "hgroup" | "listing"
            | "main" | "menu" | "nav" | "ol" | "pre" | "search" | "section" | "summary" | "ul" => {
                if self.in_scope(d, &[name], Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                    self.pop_until(d, &[name]);
                }
            }
            "form" => {
                if !self.has_open(d, "template") {
                    let node = self.form.take();
                    if let Some(node) = node.filter(|&n| self.node_in_scope(d, n)) {
                        self.generate_implied_end_tags(d, None);
                        if let Some(index) = self.open_index(node) {
                            self.remove_open_at(d, index);
                        }
                    }
                } else if self.in_scope(d, &["form"], Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                    self.pop_until(d, &["form"]);
                }
            }
            "p" => {
                if !self.p_in_button_scope(d) {
                    self.insert_html(d, &Tag::named("p"));
                }
                self.close_p(d);
            }
            "li" => {
                if self.in_scope(d, &["li"], Scope::ListItem) {
                    self.generate_implied_end_tags(d, Some("li"));
                    self.pop_until(d, &["li"]);
                }
            }
            "dd" | "dt" => {
                if self.in_scope(d, &[name], Scope::Default) {
                    self.generate_implied_end_tags(d, Some(name));
                    self.pop_until(d, &[name]);
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                if self.in_scope(d, &HEADINGS, Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                    self.pop_until(d, &HEADINGS);
                }
            }
            "a" | "b" | "big" | "code" | "em" | "font" | "i" | "nobr" | "s" | "small" | "strike" | "strong"
            | "tt" | "u" => {
                if !self.adoption_agency(d, name) {
                    self.any_other_end_tag(d, name);
                }
            }
            "applet" | "marquee" | "object" => {
                if self.in_scope(d, &[name], Scope::Default) {
                    self.generate_implied_end_tags(d, None);
                    self.pop_until(d, &[name]);
                    self.clear_afe_to_marker();
                }
            }
            "br" => return self.in_body_start(d, &mut Tag::named("br")),
            _ => self.any_other_end_tag(d, name),
        }
        Step::Done
    }

    fn any_other_end_tag(&mut self, d: &mut Dom, name: &str) {
        for i in (0..self.open.len()).rev() {
            let Some(e) = d.element_data(self.open[i]) else {
                continue;
            };
            if e.ns == Html && e.tag == name {
                self.generate_implied_end_tags(d, Some(name));
                self.pop_to_len(d, i);
                return;
            }
            if is_special(e) {
                return;
            }
        }
    }

    /// The adoption agency algorithm. Returns `false` when the end tag is to
    /// be handled as "any other end tag" instead.
    fn adoption_agency(&mut self, d: &mut Dom, subject: &str) -> bool {
        if let Some(current) = self.current() {
            if is_html(d, current, subject) && self.afe_index(current).is_none() {
                self.pop(d);
                return true;
            }
        }
        for _ in 0..8 {
            // At most three inner replacements, the formatting element
            // itself and the start tag that triggered adoption.
            if self.over_node_limit(d) || d.try_reserve_nodes(5, None).is_err() {
                self.node_limit_exceeded = true;
                return true;
            }
            let Some(fe_afe) = self.afe_after_marker(subject) else {
                return false;
            };
            let FormatEntry::Element(fe, _) = self.afe[fe_afe] else {
                return true;
            };
            let Some(fe_open) = self.open_index(fe) else {
                self.remove_format(fe_afe);
                return true;
            };
            if !self.node_in_scope(d, fe) {
                return true;
            }
            let furthest_open = (fe_open + 1..self.open.len())
                .find(|&i| d.element_data(self.open[i]).is_some_and(is_special));
            let Some(furthest_open) = furthest_open else {
                self.pop_to_len(d, fe_open);
                self.remove_format(fe_afe);
                return true;
            };
            if fe_open == 0 {
                return true;
            }
            let FormatEntry::Element(_, fe_tag) = &self.afe[fe_afe] else {
                return true;
            };
            let fe_tag = fe_tag.clone();
            let furthest = self.open[furthest_open];
            let common_ancestor = self.open[fe_open - 1];
            let mut bookmark = fe_afe;
            let mut node_index = furthest_open;
            let mut last = furthest;
            let mut inner = 0;
            loop {
                inner += 1;
                // The element above the last one visited; when that one was
                // removed, its slot now holds the element below it.
                node_index -= 1;
                let node = self.open[node_index];
                if node == fe {
                    break;
                }
                let mut node_afe = self.afe_index(node);
                if inner > 3 {
                    if let Some(i) = node_afe.take() {
                        self.remove_format(i);
                        if i < bookmark {
                            bookmark -= 1;
                        }
                    }
                }
                let Some(node_afe) = node_afe else {
                    self.remove_open_at(d, node_index);
                    continue;
                };
                let FormatEntry::Element(_, tag) = std::mem::replace(&mut self.afe[node_afe], FormatEntry::Marker) else {
                    continue;
                };
                let replacement = self.create_element_for(d, &tag, Html, common_ancestor);
                self.afe[node_afe] = FormatEntry::Element(replacement, tag);
                self.open[node_index] = replacement;
                if last == furthest {
                    bookmark = node_afe + 1;
                }
                self.insert_at(d, last, (replacement, None));
                last = replacement;
            }
            let place = self.appropriate_place(d, Some(common_ancestor));
            self.insert_at(d, last, place);
            let replacement = self.create_element_for(d, &fe_tag, Html, furthest);
            let children: Vec<NodeId> = d.children(furthest).collect();
            for child in children {
                self.insert_at(d, child, (replacement, None));
            }
            self.insert_at(d, replacement, (furthest, None));
            if let Some(i) = self.afe_index(fe) {
                self.remove_format(i);
                if i < bookmark {
                    bookmark -= 1;
                }
            }
            let bookmark = bookmark.min(self.afe.len());
            self.afe.insert(bookmark, FormatEntry::Element(replacement, fe_tag));
            if let Some(i) = self.open_index(fe) {
                self.remove_open_at(d, i);
            }
            let below = self.open_index(furthest).map_or(self.open.len(), |i| i + 1);
            self.open.insert(below, replacement);
        }
        true
    }

    pub(super) fn text(&mut self, d: &mut Dom, token: Token) -> Step {
        match token {
            Token::Whitespace(s) | Token::Text(s) => {
                self.insert_text(d, &s);
                Step::Done
            }
            Token::Eof => {
                if let Some(current) = self.current() {
                    if is_html(d, current, "script") {
                        d.set_script_flags(current, true, true);
                    }
                    if self.context.is_none() && is_html(d, current, "textarea") {
                        d.set_closed_by_eof(current);
                    }
                }
                self.pop(d);
                self.mode = self.orig_mode;
                Step::Reprocess(Token::Eof)
            }
            Token::EndTag(tag) => {
                let node = self.pop(d);
                self.mode = self.orig_mode;
                match node {
                    Some(script) if tag.name == "script" && is_html(d, script, "script") => {
                        self.script_closed(d, script)
                    }
                    _ => Step::Done,
                }
            }
            _ => Step::Done,
        }
    }

}
