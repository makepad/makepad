//! Style sheet, declaration list, media query and `@supports` parser.

use crate::selector::SelectorList;
use crate::tokenizer::{block_end, tokenize, Token};
pub use crate::media::*;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stylesheet {
    pub rules: Vec<CssRule>,
}

impl Stylesheet {
    /// Rebase the URLs of the sheet's declarations against the URL of the sheet. A custom property
    /// keeps its URLs as written: what they mean is known only where it is used.
    pub fn rebase_urls(&mut self, resolve: &mut dyn FnMut(&str) -> Option<String>) {
        fn declarations(list: &mut [Declaration], resolve: &mut dyn FnMut(&str) -> Option<String>) {
            for decl in list.iter_mut().filter(|d| !d.name.starts_with("--")) {
                let mut i = 0;
                while i < decl.value.len() {
                    let url = match &decl.value[i] {
                        Token::Url(_) => Some(i),
                        Token::Function(name) if name.eq_ignore_ascii_case("url") => {
                            let end = block_end(&decl.value, i);
                            let args = &decl.value[i + 1..end];
                            let string = matches!(trim_ws(args), [Token::String(_)])
                                .then(|| i + 1 + args.iter().take_while(|t| **t == Token::Whitespace).count());
                            i = end;
                            string
                        }
                        _ => None,
                    };
                    if let Some(Token::Url(url) | Token::String(url)) = url.map(|at| &mut decl.value[at]) {
                        if let Some(absolute) = resolve(url) { *url = absolute; }
                    }
                    i += 1;
                }
            }
        }
        fn visit(rules: &mut [CssRule], resolve: &mut dyn FnMut(&str) -> Option<String>) {
            for rule in rules {
                match rule {
                    CssRule::Style(r) => declarations(&mut r.declarations, resolve),
                    CssRule::Media(r) => visit(&mut r.rules, resolve),
                    CssRule::Supports(r) => visit(&mut r.rules, resolve),
                    CssRule::Container(r) => visit(&mut r.rules, resolve),
                    CssRule::LayerBlock(r) => visit(&mut r.rules, resolve),
                    CssRule::FontFace(r) => declarations(&mut r.declarations, resolve),
                    CssRule::Keyframes(r) => {
                        for frame in &mut r.keyframes { declarations(&mut frame.declarations, resolve); }
                    }
                    CssRule::Import(_) | CssRule::LayerStatement(_) | CssRule::Property(_) => {}
                }
            }
        }
        visit(&mut self.rules, resolve);
    }

    /// The `@import` rules of this sheet, for the caller to fetch.
    pub fn imports(&self) -> impl Iterator<Item = &ImportRule> {
        self.rules.iter().filter_map(|r| match r {
            CssRule::Import(i) => Some(i),
            _ => None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum CssRule {
    Style(StyleRule),
    Media(MediaRule),
    Container(ContainerRule),
    Supports(SupportsRule),
    Import(ImportRule),
    FontFace(FontFaceRule),
    Keyframes(KeyframesRule),
    LayerBlock(LayerBlockRule),
    LayerStatement(LayerStatementRule),
    /// A valid `@property` rule.
    Property(crate::registered::PropertyRule),
}

/// `@layer a.b { ... }`, or an anonymous `@layer { ... }`.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerBlockRule {
    /// Empty when anonymous; the dot-separated segments otherwise.
    pub name: Vec<String>,
    pub rules: Vec<CssRule>,
}

/// `@layer reset, theme.dark;`: declares layer order.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerStatementRule {
    pub names: Vec<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StyleRule {
    pub selectors: SelectorList,
    pub declarations: Vec<Declaration>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaRule {
    pub query: MediaQueryList,
    pub rules: Vec<CssRule>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContainerRule {
    pub name: Option<String>,
    pub condition: Condition<MediaFeature>,
    pub rules: Vec<CssRule>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SupportsRule {
    /// The condition, evaluated against the properties this engine knows.
    pub supported: bool,
    pub rules: Vec<CssRule>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImportRule {
    pub url: String,
    pub media: MediaQueryList,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FontFaceRule {
    pub declarations: Vec<Declaration>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct KeyframesRule {
    pub name: String,
    pub keyframes: Vec<Keyframe>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Keyframe {
    /// Offsets in `0.0..=1.0` (`from` is 0, `to` is 1).
    pub offsets: Vec<f32>,
    pub declarations: Vec<Declaration>,
}

/// One `name: value [!important]` declaration. The value keeps its tokens;
/// shorthands are expanded and values computed by the cascade.
#[derive(Clone, Debug, PartialEq)]
pub struct Declaration {
    /// Lowercase, except for custom properties (`--x`), which keep their case.
    pub name: String,
    pub value: Vec<Token>,
    pub important: bool,
}

pub fn parse_stylesheet(css: &str) -> Stylesheet {
    let tokens = tokenize(css);
    let mut p = Parser { t: &tokens, pos: 0 };
    Stylesheet { rules: p.parse_rule_list(true) }
}

/// Parses the contents of a `style` attribute.
pub fn parse_inline_style(css: &str) -> Vec<Declaration> {
    parse_declaration_list(&tokenize(css))
}

struct Parser<'a> {
    t: &'a [Token],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn parse_rule_list(&mut self, top_level: bool) -> Vec<CssRule> {
        let mut rules = Vec::new();
        loop {
            match self.t.get(self.pos) {
                None => break,
                Some(Token::Whitespace) => self.pos += 1,
                Some(Token::Cdo) | Some(Token::Cdc) if top_level => self.pos += 1,
                Some(Token::AtKeyword(name)) => {
                    let name = name.to_ascii_lowercase();
                    self.pos += 1;
                    self.parse_at_rule(&name, &mut rules);
                }
                Some(_) => self.parse_qualified_rule(&mut rules),
            }
        }
        rules
    }

    /// Skips one component value: a whole block or function, or one token.
    fn skip_component_value(&mut self) {
        if self.t[self.pos].is_open() {
            self.pos = (block_end(self.t, self.pos) + 1).min(self.t.len());
        } else {
            self.pos += 1;
        }
    }

    /// Consumes a prelude up to a top-level `{` (or `;` for an at-rule).
    fn consume_prelude(&mut self, at_rule: bool) -> &'a [Token] {
        let start = self.pos;
        while let Some(tok) = self.t.get(self.pos) {
            match tok {
                Token::LeftBrace => break,
                Token::Semicolon if at_rule => break,
                _ => self.skip_component_value(),
            }
        }
        &self.t[start..self.pos]
    }

    /// Consumes the `{}` block at the cursor and returns its contents.
    fn consume_block(&mut self) -> &'a [Token] {
        let start = self.pos + 1;
        let end = block_end(self.t, self.pos);
        self.pos = (end + 1).min(self.t.len());
        &self.t[start.min(end)..end]
    }

    fn sub_rules(block: &[Token]) -> Vec<CssRule> {
        Parser { t: block, pos: 0 }.parse_rule_list(false)
    }

    fn parse_qualified_rule(&mut self, rules: &mut Vec<CssRule>) {
        let prelude = self.consume_prelude(false);
        if self.t.get(self.pos).is_none() {
            return;
        }
        let block = self.consume_block();
        crate::nesting::parse_style_rule(prelude, block, rules);
    }

    fn parse_at_rule(&mut self, name: &str, rules: &mut Vec<CssRule>) {
        let prelude = self.consume_prelude(true);
        let block = match self.t.get(self.pos) {
            Some(Token::Semicolon) => {
                self.pos += 1;
                None
            }
            Some(Token::LeftBrace) => Some(self.consume_block()),
            _ => None,
        };
        match (name, block) {
            ("media", Some(b)) => rules.push(CssRule::Media(MediaRule {
                query: parse_media_query_list(prelude),
                rules: Self::sub_rules(b),
            })),
            ("supports", Some(b)) => rules.push(CssRule::Supports(SupportsRule {
                supported: eval_supports(prelude),
                rules: Self::sub_rules(b),
            })),
            ("container", Some(b)) => {
                if let Some(mut rule) = ContainerRule::parse(prelude) {
                    rule.rules = Self::sub_rules(b);
                    rules.push(CssRule::Container(rule));
                }
            }
            ("import", None) => {
                if let Some(rule) = parse_import(prelude) {
                    rules.push(CssRule::Import(rule));
                }
            }
            ("font-face", Some(b)) => rules.push(CssRule::FontFace(FontFaceRule {
                declarations: parse_declaration_list(b),
            })),
            ("keyframes" | "-webkit-keyframes" | "-moz-keyframes", Some(b)) => {
                rules.push(CssRule::Keyframes(parse_keyframes(prelude, b)));
            }
            ("layer", Some(b)) => {
                let p = trim_ws(prelude);
                if let Some(name) = if p.is_empty() { Some(Vec::new()) } else { layer_name(p) } {
                    rules.push(CssRule::LayerBlock(LayerBlockRule { name, rules: Self::sub_rules(b) }));
                }
            }
            ("property", Some(b)) => {
                if let Some(rule) = crate::registered::parse_property_rule(prelude, b) {
                    rules.push(CssRule::Property(rule));
                }
            }
            ("layer", None) => {
                let names: Option<Vec<_>> = crate::values::split_commas(prelude).into_iter().map(|n| layer_name(trim_ws(n))).collect();
                if let Some(names) = names {
                    rules.push(CssRule::LayerStatement(LayerStatementRule { names }));
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn trim_ws(mut t: &[Token]) -> &[Token] {
    while let [Token::Whitespace, rest @ ..] = t {
        t = rest;
    }
    while let [rest @ .., Token::Whitespace] = t {
        t = rest;
    }
    t
}

/// `<ident> [ '.' <ident> ]*` with nothing between the parts (Cascade 5 §6.1).
pub(crate) fn layer_name(t: &[Token]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for (i, tok) in t.iter().enumerate() {
        match (i % 2, tok) {
            (0, Token::Ident(n)) => out.push(n.clone()),
            (1, Token::Delim('.')) => {}
            _ => return None,
        }
    }
    (t.len() % 2 == 1).then_some(out)
}

fn parse_import(prelude: &[Token]) -> Option<ImportRule> {
    let p = trim_ws(prelude);
    let (url, rest) = match p {
        [Token::String(u), rest @ ..] | [Token::Url(u), rest @ ..] => (u.clone(), rest),
        [Token::Function(f), ..] if f.eq_ignore_ascii_case("url") => {
            let end = block_end(p, 0);
            let url = p[1..end].iter().find_map(|t| match t {
                Token::String(u) => Some(u.clone()),
                _ => None,
            })?;
            (url, &p[(end + 1).min(p.len())..])
        }
        _ => return None,
    };
    Some(ImportRule { url, media: parse_media_query_list(rest) })
}

fn parse_keyframes(prelude: &[Token], block: &[Token]) -> KeyframesRule {
    let name = trim_ws(prelude)
        .iter()
        .find_map(|t| match t {
            Token::Ident(n) | Token::String(n) => Some(n.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let mut keyframes = Vec::new();
    let mut p = Parser { t: block, pos: 0 };
    loop {
        while matches!(p.t.get(p.pos), Some(Token::Whitespace)) {
            p.pos += 1;
        }
        if p.t.get(p.pos).is_none() {
            break;
        }
        let prelude = p.consume_prelude(false);
        if p.t.get(p.pos).is_none() {
            break;
        }
        let body = p.consume_block();
        let offsets: Vec<f32> = prelude
            .iter()
            .filter_map(|t| match t {
                Token::Percentage(v) => Some(*v / 100.0),
                Token::Ident(n) if n.eq_ignore_ascii_case("from") => Some(0.0),
                Token::Ident(n) if n.eq_ignore_ascii_case("to") => Some(1.0),
                _ => None,
            })
            .collect();
        // `!important` is ignored in a keyframe (Animations 1 §3).
        let declarations = parse_declaration_list(body).into_iter().filter(|d| !d.important).collect();
        keyframes.push(Keyframe { offsets, declarations });
    }
    KeyframesRule { name, keyframes }
}

/// Parses the contents of a declaration block.
pub fn parse_declaration_list(tokens: &[Token]) -> Vec<Declaration> {
    let mut out = Vec::new();
    let mut p = Parser { t: tokens, pos: 0 };
    loop {
        match p.t.get(p.pos) {
            None => break,
            Some(Token::Whitespace) | Some(Token::Semicolon) => p.pos += 1,
            Some(Token::AtKeyword(_)) => {
                p.pos += 1;
                p.consume_prelude(true);
                match p.t.get(p.pos) {
                    Some(Token::Semicolon) => p.pos += 1,
                    Some(Token::LeftBrace) => {
                        p.consume_block();
                    }
                    _ => {}
                }
            }
            Some(first) => {
                let custom = matches!(first, Token::Ident(n) if n.starts_with("--"));
                let start = p.pos;
                let mut nested_rule = false;
                while let Some(tok) = p.t.get(p.pos) {
                    match tok {
                        Token::Semicolon => break,
                        // A `{}` block that is not a custom property's value
                        // is a nested rule: it ends here and is dropped.
                        Token::LeftBrace if !custom => {
                            p.consume_block();
                            nested_rule = true;
                            break;
                        }
                        _ => p.skip_component_value(),
                    }
                }
                if !nested_rule {
                    if let Some(d) = parse_declaration(&p.t[start..p.pos]) {
                        out.push(d);
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn parse_declaration(tokens: &[Token]) -> Option<Declaration> {
    let t = trim_ws(tokens);
    let Some(Token::Ident(raw_name)) = t.first() else {
        return None;
    };
    let rest = trim_ws(&t[1..]);
    let Some(Token::Colon) = rest.first() else {
        return None;
    };
    let mut value = trim_ws(&rest[1..]);
    let mut important = false;
    if let [head @ .., Token::Ident(word)] = value {
        if word.eq_ignore_ascii_case("important") {
            if let [before @ .., Token::Delim('!')] = trim_ws(head) {
                important = true;
                value = trim_ws(before);
            }
        }
    }
    let custom = raw_name.starts_with("--");
    if value.is_empty() && !custom {
        return None;
    }
    let name = if custom { raw_name.clone() } else { raw_name.to_ascii_lowercase() };
    Some(Declaration { name, value: value.to_vec(), important })
}

fn eval_supports(prelude: &[Token]) -> bool {
    crate::cssom::eval_supports_tokens(prelude)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rules_at_rules_and_declarations() {
        let sheet = parse_stylesheet(
            "@charset \"utf-8\"; @import url(\"a.css\") screen;\n\
             a, b > c { color: red; margin: 0 !important; --x: { a: b }; bad }\n\
             @media (min-width: 10px) { d { top: 1px } }\n\
             @supports (display: flex) and (not (bogus-prop: 1)) { e { left: 0 } }\n\
             @font-face { font-family: X; src: url(x.woff) }\n\
             @keyframes spin { from { opacity: 0 } 50%, to { opacity: 1 } }\n\
             f { g { nested: 1 } color: blue } ] broken { } h { top: 0",
        );
        assert_eq!(sheet.imports().map(|i| i.url.as_str()).collect::<Vec<_>>(), ["a.css"]);
        let CssRule::Style(first) = &sheet.rules[1] else { panic!("style rule") };
        assert_eq!(first.selectors.selectors.len(), 2);
        let names: Vec<_> = first.declarations.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["color", "margin", "--x"]);
        assert!(first.declarations[1].important && !first.declarations[0].important);
        assert!(matches!(&sheet.rules[2], CssRule::Media(m) if m.rules.len() == 1));
        assert!(matches!(&sheet.rules[3], CssRule::Supports(s) if s.supported));
        assert!(matches!(&sheet.rules[4], CssRule::FontFace(f) if f.declarations.len() == 2));
        let CssRule::Keyframes(k) = &sheet.rules[5] else { panic!("keyframes") };
        assert_eq!(k.name, "spin");
        assert_eq!(k.keyframes[1].offsets, [0.5, 1.0]);
        // CSS Nesting: `g` desugars to `:is(f) g`, and the declaration after
        // it forms a rule of its own that follows it.
        let CssRule::Style(g) = &sheet.rules[6] else { panic!("nested style rule") };
        assert_eq!(g.declarations[0].name, "nested");
        assert_eq!(g.selectors.selectors.len(), 1);
        let CssRule::Style(f) = &sheet.rules[7] else { panic!("style rule f") };
        assert_eq!(f.declarations.len(), 1);
        assert_eq!(f.declarations[0].name, "color");
        // The unclosed last rule still parses.
        assert!(matches!(sheet.rules.last(), Some(CssRule::Style(h)) if h.declarations.len() == 1));
    }
}
