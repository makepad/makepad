//! Speculative discovery only. A hint is never permission to fetch, insert,
//! or execute anything. URL resolution and request policy belong to the host.

use crate::tokenizer::{State, Tag, Token, Tokenizer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreloadKind {
    Script,
    StyleSheet,
    Image,
    Preload,
    ModulePreload,
    Preconnect,
    DnsPrefetch,
    /// Apply these to following speculative requests in source order.
    Base,
    Policy,
}

/// The original tag keeps `as`, `type`, `media`, `nonce`, `integrity`,
/// `crossorigin` and other attributes available to the policy layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreloadHint {
    pub kind: PreloadKind,
    pub tag: Tag,
}

impl PreloadHint {
    /// The URL attribute, before trimming or URL normalization.
    pub fn raw_url(&self) -> &str {
        let attr = match self.kind {
            PreloadKind::Script | PreloadKind::Image => "src",
            PreloadKind::Policy => return "",
            _ => "href",
        };
        self.tag.attr(attr).unwrap_or_default()
    }

    /// The entity-decoded URL relative to the document's base.
    pub fn url(&self) -> &str { self.raw_url().trim() }
}

#[derive(Debug, Default)]
pub(super) struct PreloadScanner {
    tokenizer: Tokenizer,
    templates: usize,
    foreign: usize,
    pictures: usize,
    pub(super) hints: Vec<PreloadHint>,
}

impl PreloadScanner {
    // A separate tokenizer may run ahead of the parser's insertion point.
    // It never creates DOM nodes and cannot issue ExecuteScript.
    pub(super) fn push_bytes(&mut self, chunk: &[u8], scripting: bool) {
        self.tokenizer.push_bytes(chunk);
        while let Some(token) = self.tokenizer.next_token() {
            match token {
                Token::StartTag(tag) => self.start(tag, scripting),
                Token::EndTag(tag) if tag.name == "template" => {
                    self.templates = self.templates.saturating_sub(1);
                }
                Token::EndTag(tag) if tag.name == "picture" => {
                    self.pictures = self.pictures.saturating_sub(1);
                }
                Token::EndTag(tag) if matches!(tag.name.as_str(), "svg" | "math") => {
                    self.foreign = self.foreign.saturating_sub(1);
                    self.tokenizer.set_cdata_allowed(self.foreign != 0);
                }
                _ => {}
            }
            self.tokenizer.instructions.clear();
        }
    }

    fn start(&mut self, tag: Tag, scripting: bool) {
        let kind = match tag.name.as_str() {
            "svg" | "math" => {
                if !tag.self_closing {
                    self.foreign += 1;
                    self.tokenizer.set_cdata_allowed(true);
                }
                return;
            }
            "template" => {
                self.templates += 1;
                return;
            }
            "script" => {
                if self.foreign == 0 || !tag.self_closing {
                    self.tokenizer.set_state(State::ScriptData);
                }
                PreloadKind::Script
            }
            "title" | "textarea" if self.foreign == 0 => {
                self.tokenizer.set_state(State::Rcdata);
                return;
            }
            "plaintext" => {
                self.tokenizer.set_state(State::Plaintext);
                return;
            }
            "style" | "xmp" | "iframe" | "noembed" | "noframes" | "noscript"
                if tag.name != "noscript" || scripting =>
            {
                self.tokenizer.set_state(State::Rawtext);
                return;
            }
            "picture" => {
                self.pictures += 1;
                return;
            }
            // Let the element select a responsive candidate and schedule lazy images.
            "img" if self.pictures == 0 && tag.attr("srcset").is_none()
                && !tag.attr("loading").is_some_and(|v| v.eq_ignore_ascii_case("lazy")) => PreloadKind::Image,
            "base" if tag.attr("href").is_some() => PreloadKind::Base,
            "meta" if tag.attr("content").is_some() && (
                tag.attr("name").is_some_and(|v| v.trim().eq_ignore_ascii_case("referrer"))
                || tag.attr("http-equiv").is_some_and(|v| v.trim().eq_ignore_ascii_case("content-security-policy"))
            ) => PreloadKind::Policy,
            "link" => {
                let Some(rel) = tag.attr("rel") else { return };
                let contains = |name| rel.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case(name));
                if contains("stylesheet") {
                    PreloadKind::StyleSheet
                } else if contains("modulepreload") {
                    PreloadKind::ModulePreload
                } else if contains("preload") {
                    PreloadKind::Preload
                } else if contains("preconnect") {
                    PreloadKind::Preconnect
                } else if contains("dns-prefetch") {
                    PreloadKind::DnsPrefetch
                } else {
                    return;
                }
            }
            _ => return,
        };
        let hint = PreloadHint { kind, tag };
        if self.templates == 0 && self.foreign == 0 &&
            (matches!(kind, PreloadKind::Base | PreloadKind::Policy) || !hint.url().is_empty()) {
            self.hints.push(hint);
        }
    }
}
