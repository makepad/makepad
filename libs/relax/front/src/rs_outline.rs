//! Rust outlines. Tokens retain source offsets; no expression, function body,
//! macro expansion or derive is parsed to build an outline.
use crate::cfg::CfgSet;
use crate::lexer::{Tok, T};
use crate::rs_index::NameIndex;

/// What declaration discovery keeps of a file: its name index. The tokens it is built from
/// (the file's lex, its cfg-active tokens) belong to the scan that needs them.
pub struct Outline {
    pub index: NameIndex,
}

impl Outline {
    pub fn build(src: &[u8], edition: u16, cfg: &CfgSet) -> Option<Self> {
        let mut tokens = Vec::with_capacity(src.len() / 4);
        crate::lexer::lex(src, edition, &mut tokens).ok()?;
        Self::of_tokens(src, &tokens, cfg).map(|(outline, _)| outline)
    }

    /// The outline of a file from its (complete, successful) lex, and its cfg-active tokens
    /// (the file's tokens with cfg'd-out items and attributes removed).
    pub fn of_tokens(src: &[u8], tokens: &[Tok], cfg: &CfgSet) -> Option<(Self, Vec<Tok>)> {
        let active = crate::preload::outline_tokens(src, tokens, cfg)?;
        let index = expanded_index(src, &active)?;
        Some((Self { index }, active))
    }
}

/// Eager loads consume the original tokens and have no selection to query the name index.
/// Keep the outline's delimiter checks, including disabled syntax and cfg_attr output.
/// The surface elides whole groups, so only raw bodies can still fail token-tree conversion.
pub(crate) fn check_lexed(src: &[u8], tokens: &[Tok], cfg: &CfgSet) -> Option<()> {
    let active = crate::preload::outline_tokens(src, tokens, cfg)?;
    if active.iter().any(|t| t.kind == T::RawBody) {
        expanded_index(src, &active)?;
    } else {
        matching(&active, true)?;
    }
    Some(())
}

pub(crate) fn expanded_index(src: &[u8], tokens: &[Tok]) -> Option<NameIndex> {
    let mut declarations = Vec::new();
    surface(src, tokens, &matching(tokens, true)?, 0, tokens.len(), &mut declarations, true);
    let index = index(src, &declarations)?;
    check_elided_index(src, tokens, &index);
    Some(index)
}

pub(crate) fn verify_elision() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_VERIFY_OUTLINE").is_some())
}

/// RELAX_VERIFY_OUTLINE: the index of the elided surface is the index of the whole one.
fn check_elided_index(src: &[u8], tokens: &[Tok], got: &NameIndex) {
    if !verify_elision() { return; }
    let Some(ends) = matching(tokens, true) else { return };
    let mut full = Vec::new();
    surface(src, tokens, &ends, 0, tokens.len(), &mut full, false);
    let want = index(src, &full).expect("whole surface indexes");
    assert!(want == *got, "outline index differs with elided groups");
}

fn index(src: &[u8], tokens: &[Tok]) -> Option<NameIndex> {
    let stream = crate::pm_tokens::from_toks_no_docs(src, tokens, &|lo, hi| crate::pm_tokens::Span {
        lo, hi, ..crate::pm_tokens::Span::DUMMY
    }).ok()?;
    Some(crate::rs_index::of_tokens(&stream))
}

/// Openers hold their closing index. The otherwise unused closer slot tells
/// the cfg walk whether the group contains a possible attribute. Outlines
/// require matching kinds, while demand's recovery walk counts only depth.
pub(crate) fn matching(tokens: &[Tok], check_kind: bool) -> Option<Vec<u32>> {
    let mut ends = vec![0u32; tokens.len()];
    let mut stack = Vec::new();
    let mut last_pound = 0;
    for (i, t) in tokens.iter().enumerate() {
        match t.kind {
            T::Pound => last_pound = i,
            T::OpenBrace | T::OpenParen | T::OpenBracket => stack.push((i, t.kind)),
            T::CloseBrace | T::CloseParen | T::CloseBracket => {
                let (open, kind) = stack.pop()?;
                if check_kind && !matches!((kind, t.kind), (T::OpenBrace, T::CloseBrace)
                    | (T::OpenParen, T::CloseParen) | (T::OpenBracket, T::CloseBracket)) { return None; }
                ends[open] = i as u32;
                ends[i] = u32::from(last_pound > open);
            }
            _ => {}
        }
    }
    stack.is_empty().then_some(ends)
}

// Keep declaration headers, imports, attributes and inline module/foreign
// scopes. A brace group belonging to an item body is represented by its original
// delimiters. Macro definitions' order and attributes survive; their transcribers
// remain in `active` for the existing textual macro scanner and demand analysis.
fn surface(src: &[u8], tokens: &[Tok], ends: &[u32], mut at: usize, hi: usize, out: &mut Vec<Tok>, elide: bool) {
    let mut module = false;
    let mut foreign = false;
    let mut import = false;
    let mut initializer = false;
    // between `fn name` and its body or `;`: the parenthesized groups are parameter lists, bounds
    // and the like (not a `fn(A, B)` pointer type, whose arity an impl head spells)
    let mut fn_header = false;
    while at < hi {
        let t = tokens[at];
        match t.kind {
            T::KwMod => module = true,
            T::KwExtern => foreign = true,
            T::KwFn => { foreign = false; initializer = false; fn_header = at + 1 < hi && matches!(tokens[at + 1].kind, T::Ident | T::RawIdent); }
            T::KwCrate => { foreign = false; initializer = false; }
            T::KwConst | T::KwStatic => initializer = true,
            T::KwUse => import = true,
            T::Semi => { module = false; foreign = false; import = false; initializer = false; fn_header = false; }
            T::OpenParen | T::OpenBracket => {
                let end = ends[at] as usize;
                // The name index reads an attribute's group only for cfg, cfg_attr, macro_export and
                // path, and never a parameter list: the other groups keep their delimiters only (they
                // stay one tree for the item scan; their contents are not read)
                let attribute = t.kind == T::OpenBracket && at > 0 && (tokens[at - 1].kind == T::Pound || tokens[at - 1].kind == T::Not && at > 1 && tokens[at - 2].kind == T::Pound);
                let unread = if attribute {
                    !(at + 1 < end && tokens[at + 1].kind == T::Ident && matches!(&src[tokens[at + 1].lo as usize..tokens[at + 1].hi as usize], b"cfg" | b"cfg_attr" | b"macro_export" | b"path"))
                } else {
                    t.kind == T::OpenParen && fn_header
                };
                if unread && elide {
                    out.push(t);
                    out.push(tokens[end]);
                } else {
                    out.extend_from_slice(&tokens[at..=end]);
                }
                at = end + 1;
                continue;
            }
            T::OpenBrace => {
                let end = ends[at] as usize;
                out.push(t);
                if import { out.extend_from_slice(&tokens[at + 1..end]); }
                else if module || foreign || initializer { surface(src, tokens, ends, at + 1, end, out, elide); }
                out.push(tokens[end]);
                module = false; foreign = false; import = false; initializer = false; fn_header = false;
                at = end + 1;
                continue;
            }
            _ => {}
        }
        out.push(t);
        at += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_validates_disabled_groups_and_keeps_configured_offsets() {
        let cfg = CfgSet::host(&Default::default(), &[]);
        let src = b"#[cfg(any())] fn off() { f([1]); } mod m { pub fn on() { g([2]); } }";
        let mut tokens = Vec::new();
        crate::lexer::lex(src, 2021, &mut tokens).unwrap();
        let (_, active) = Outline::of_tokens(src, &tokens, &cfg).unwrap();
        let expected = crate::preload::configured_tokens(src, &tokens, &cfg);
        let spans = |ts: &[Tok]| ts.iter().map(|t| (t.kind, t.lo, t.hi)).collect::<Vec<_>>();
        assert_eq!(spans(&active), spans(&expected));
        assert!(active.len() < tokens.len());
        assert!(check_lexed(src, &tokens, &cfg).is_some());
        let bad = b"#[cfg(any())] fn off() { f([1)]; }";
        assert!(Outline::build(bad, 2021, &cfg).is_none());
        tokens.clear();
        crate::lexer::lex(bad, 2021, &mut tokens).unwrap();
        assert!(check_lexed(bad, &tokens, &cfg).is_none());
    }

    #[test]
    fn expanded_index_preserves_items_after_interleaved_macros_with_comments() {
        let src = br#"
            macro_rules! m1 { () => { pub fn first() {} }; }
            m1!();
            // Between the first expansion and the next declaration.
            pub fn middle() {}
            macro_rules! m1 { () => { pub fn second() {} }; }
            m1!();
            // After the second expansion.
            /// A documented source item.
            pub fn tail() {}
        "#;
        let mut toks = Vec::new();
        assert!(crate::lexer::lex(src, 2021, &mut toks).is_ok());
        let cfg = CfgSet::host(&Default::default(), &[]);
        let ctx = crate::builtins::FileCtx::new("app", "lib.rs", "app", &cfg);
        let surface = crate::parser::rs_expand::expand(src, toks, 2021, ctx.into(), Default::default());
        assert!(surface.unknown.is_empty(), "{:?}", surface.unknown);
        let index = expanded_index(&surface.text(src), &surface.toks).unwrap();
        let names: Vec<_> = index.items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["m1", "first", "middle", "m1", "second", "tail"]);
    }

    #[test]
    fn from_toks_no_docs_matches_rs_index_with_doc_comments() {
        use crate::lexer::{lex_with, LexOptions};
        use crate::pm_tokens::{from_toks, from_toks_no_docs, Span};

        let src = br#"mod documented {
            //! Inner docs
            /// Line docs
            #[cfg(feature = "one")]
            pub fn first() {}
            /** Block docs */
            #[doc = "explicit"]
            pub struct Second;
        }"#;
        let span = |lo, hi| Span { lo, hi, ..Span::DUMMY };
        for trivia in [false, true] {
            let mut toks = Vec::new();
            lex_with(src, &LexOptions { edition: 2021, trivia }, &mut toks).unwrap();
            let full = from_toks(src, &toks, &span).unwrap();
            let bare = from_toks_no_docs(src, &toks, &span).unwrap();
            assert_eq!(full.to_string().matches("doc =").count(), 4);
            assert_eq!(bare.to_string().matches("doc =").count(), 1);
            assert_eq!(crate::rs_index::of_tokens(&bare), crate::rs_index::of_tokens(&full));
        }
    }
}
