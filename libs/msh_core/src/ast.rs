use crate::{CommandSpec, ExprHandle, ProgramHandle};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParseDiag {
    pub span: Span,
    pub message: String,
    pub incomplete: bool,
}

impl ParseDiag {
    pub fn new(span: Span, message: impl Into<String>) -> Self {
        Self { span, message: message.into(), incomplete: false }
    }

    pub fn incomplete(span: Span, message: impl Into<String>) -> Self {
        Self { incomplete: true, ..Self::new(span, message) }
    }
}

impl std::fmt::Display for ParseDiag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} at {}..{}", self.message, self.span.start, self.span.end)
    }
}
impl std::error::Error for ParseDiag {}

#[derive(Clone, Debug, PartialEq)]
pub enum Selector { Field(String), Index(u64) }

#[derive(Clone, Debug, PartialEq)]
pub struct Reference {
    pub name: String,
    pub selectors: Vec<Selector>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Quote { Bare, Single, Double, Escaped }

#[derive(Clone, Debug, PartialEq)]
pub enum PartKind {
    Literal(String),
    Ref(Reference),
    Island(ExprHandle),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub span: Span,
    pub quote: Quote,
    pub kind: PartKind,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub span: Span,
    pub parts: Vec<Part>,
}

impl Word {
    pub fn bare(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [Part { quote: Quote::Bare, kind: PartKind::Literal(s), .. }] => Some(s),
            _ => None,
        }
    }

    pub fn value(&self) -> Option<&PartKind> {
        match self.parts.as_slice() {
            [Part { quote: Quote::Bare, kind, .. }] if !matches!(kind, PartKind::Literal(_)) => Some(kind),
            _ => None,
        }
    }

    pub fn has_pattern(&self) -> bool {
        self.parts.iter().any(|part| part.quote == Quote::Bare &&
            matches!(&part.kind, PartKind::Literal(s) if s.contains(['*', '?', '['])))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Port { In, Out, Err }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedirectMode { Read, Exclusive, Replace, Append }

#[derive(Clone, Debug, PartialEq)]
pub struct Redirect {
    pub port: Port,
    pub mode: RedirectMode,
    pub target: Word,
}

#[derive(Clone, Debug)]
pub struct Stage {
    pub span: Span,
    pub spec: &'static CommandSpec,
    pub flags: Vec<String>,
    pub count: Option<usize>,
    pub args: Vec<Word>,
    pub redirects: Vec<Redirect>,
}

impl Stage {
    pub fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Condition { Always, Success, Failure }

#[derive(Clone, Debug)]
pub struct Pipeline {
    pub condition: Condition,
    pub binding: Option<String>,
    pub stages: Vec<Stage>,
    pub explain: bool,
    pub span: Span,
}

impl Pipeline {
    pub fn explain(&self) -> String {
        self.stages.iter().map(|stage| {
            let spec = stage.spec;
            let mut s = format!("{} {:?} -> {:?} ({:?})", spec.name, spec.input, spec.output, spec.effect);
            for r in &stage.redirects {
                s.push_str(&format!(" {:?} {:?}", r.port, r.mode));
            }
            s
        }).collect::<Vec<_>>().join(" | ")
    }
}

#[derive(Clone, Debug)]
pub struct Submission {
    pub source: Arc<str>,
    pub program: Option<ProgramHandle>,
    pub pipelines: Vec<Pipeline>,
    pub background: bool,
}

impl Submission {
    /// Canonical separators, verbatim stage spellings (including quote masks).
    pub fn pretty(&self) -> String {
        if self.program.is_some() {
            return self.source.to_string();
        }
        let mut out = String::new();
        for p in &self.pipelines {
            if !out.is_empty() {
                out.push_str(match p.condition {
                    Condition::Always => "; ",
                    Condition::Success => " && ",
                    Condition::Failure => " || ",
                });
            }
            if let Some(name) = &p.binding {
                out.push_str(&format!("let {name} = "));
            }
            if p.explain { out.push_str("explain "); }
            for (i, stage) in p.stages.iter().enumerate() {
                if i > 0 { out.push_str(" | "); }
                out.push_str(&self.source[stage.span.start..stage.span.end]);
            }
        }
        if self.background { out.push_str(" &"); }
        out
    }
}
