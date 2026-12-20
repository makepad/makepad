use crate::{ast::*, lexer::{self, Kind, Token}, spec, Effect, Shape, SplashFrontEnd};
use std::iter::Peekable;
use std::collections::BTreeSet;

// Field checks are possible before execution for known schemas. Imported
// documents and prior results carry their own schema at bind time.
fn check_fields(stage: &Stage, columns: &mut Option<BTreeSet<String>>) -> Result<(), ParseDiag> {
    let name = stage.spec.name;
    let schema = |fields: &[&str]| Some(fields.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>());
    match name {
        "ls" | "stat" | "tree" | "find" => *columns = schema(crate::walk::COLUMNS),
        "ps" => *columns = schema(&["pid", "name"]),
        "env" => *columns = schema(&["name", "value"]),
        "each" => *columns = schema(&["value"]),
        "rg" | "grep" => {
            if let Some(fields) = columns {
                fields.extend(["match_start".into(), "match_end".into()]);
            }
        }
        "where" | "head" | "tail" | "table" | "grid" | "uniq" => {}
        "select" | "sort" | "chart" | "plot" | "spark" => {
            let mut selected = BTreeSet::new();
            let count = if name == "sort" { 1 } else { stage.args.len() };
            for arg in stage.args.iter().take(count) {
                let Some(field) = arg.literal() else {
                    if name == "select" { *columns = None; }
                    return Ok(());
                };
                let field = field.strip_prefix('.').unwrap_or(&field);
                if field.is_empty() || columns.as_ref().is_some_and(|schema| !schema.contains(field)) {
                    return Err(ParseDiag::new(arg.span, format!("unknown field {field}")));
                }
                if name == "select" && !selected.insert(field.to_owned()) {
                    return Err(ParseDiag::new(arg.span, "duplicate projection"));
                }
            }
            if name == "select" { *columns = Some(selected); }
        }
        _ => *columns = None,
    }
    Ok(())
}

struct Parser {
    tokens: Peekable<std::vec::IntoIter<Token>>,
    end: Span,
}

impl Parser {
    fn newlines(&mut self) {
        while self.tokens.next_if(|t| t.kind == Kind::Newline).is_some() {}
    }

    fn word(&mut self, expected: &str) -> Result<Word, ParseDiag> {
        let Some(token) = self.tokens.next() else {
            return Err(ParseDiag::incomplete(self.end, expected));
        };
        match token.kind {
            Kind::Word(w) => Ok(w),
            _ => Err(ParseDiag::new(token.span, expected)),
        }
    }

    fn take(&mut self, s: &str) -> bool {
        self.tokens.next_if(|t| matches!(&t.kind, Kind::Word(w) if w.bare() == Some(s))).is_some()
    }

    fn stage(&mut self, upstream: Shape) -> Result<Stage, ParseDiag> {
        let head = self.word("expected a command")?;
        let span = head.span;
        let mut words = Vec::new();
        let spec = if upstream == Shape::None && head.value().is_some() {
            words.push(head);
            &spec::VALUE
        } else {
            let name = head.bare().ok_or_else(|| ParseDiag::new(span, "expected literal command name"))?;
            spec::command(name).filter(|s| s.name != "explain")
                .ok_or_else(|| ParseDiag::new(span, format!("unknown command {name}")))?
        };
        let mut stage = Stage { spec, span, flags: Vec::new(), count: None, args: Vec::new(), redirects: Vec::new() };
        let mut input = upstream;
        while let Some(t) = self.tokens.next_if(|t| matches!(t.kind, Kind::Word(_) | Kind::Redirect(..))) {
            stage.span.end = t.span.end;
            match t.kind {
                Kind::Word(word) => words.push(word),
                Kind::Redirect(port, mode) => {
                    if stage.redirects.iter().any(|r| r.port == port) || port == Port::In && input != Shape::None {
                        return Err(ParseDiag::new(t.span, "duplicate or conflicting channel"));
                    }
                    self.newlines();
                    let target = self.word("missing redirect target")?;
                    if target.has_pattern() || matches!(target.value(), Some(PartKind::Island(_))) {
                        return Err(ParseDiag::new(target.span, "expected a path, quote literal wildcard characters"));
                    }
                    if port == Port::In { input = Shape::Bytes; }
                    stage.span.end = target.span.end;
                    stage.redirects.push(Redirect { port, mode, target });
                }
                _ => unreachable!(),
            }
        }
        stage.admit(words)?;
        let n = stage.args.len();
        if input == Shape::None {
            let requires_input = match spec.name {
                "cat" | "head" | "tail" | "wc" | "img" => n == 0,
                "grep" | "rg" | "http" => false,
                _ => spec.input != Shape::None,
            };
            if requires_input { return Err(ParseDiag::new(span, "missing pipeline input")); }
        } else {
            if (input == Shape::Bytes && spec.name == "sort" && n > 0) ||
                (input == Shape::Rows && spec.name == "from") ||
                spec.input == Shape::None || (input != Shape::Any && spec.input != Shape::Any && input != spec.input) {
                return Err(ParseDiag::new(span, format!("cannot pipe {input:?} to {}", spec.name)));
            }
            if matches!(spec.name, "cat" | "head" | "tail" | "wc" | "img") && n != 0 ||
                matches!(spec.name, "grep" | "rg") && n > 1 {
                return Err(ParseDiag::new(span, "input competes with file operands"));
            }
        }
        Ok(stage)
    }

    fn pipeline(&mut self, condition: Condition) -> Result<Pipeline, ParseDiag> {
        let start = self.tokens.peek().map_or(self.end.start, |t| t.span.start);
        let binding = if self.take("let") {
            let word = self.word("expected binding name")?;
            let key = word.bare().filter(|s| lexer::name(s) && *s != "last" && !s.starts_with("drop_"))
                .ok_or_else(|| ParseDiag::new(word.span, "invalid or reserved name"))?;
            let eq = self.word("expected =")?;
            if eq.bare() != Some("=") { return Err(ParseDiag::new(eq.span, "expected bare =")); }
            self.newlines();
            Some(key.to_owned())
        } else { None };
        let explain = self.take("explain");
        let mut stages = Vec::new();
        let mut upstream = Shape::None;
        let mut targets = BTreeSet::new();
        let mut columns = None;
        let mut inputs = BTreeSet::new();
        loop {
            let stage = self.stage(upstream)?;
            check_fields(&stage, &mut columns)?;
            if let Some(start) = stage.spec.paths_from {
                let end = if stage.spec.name == "find" { 1 } else { stage.args.len() };
                for arg in stage.args.iter().take(end).skip(start).filter(|w| !w.has_pattern()) {
                    if let Some(path) = arg.literal() { inputs.insert(std::path::PathBuf::from(path)); }
                }
            }
            let pipe = self.tokens.next_if(|t| t.kind == Kind::Pipe).is_some();
            for r in &stage.redirects {
                if r.port == Port::Out && pipe {
                    return Err(ParseDiag::new(r.target.span, "stdout already piped"));
                }
                if let Some(target) = r.target.literal() {
                    let path = std::path::PathBuf::from(target);
                    if (r.port != Port::In && inputs.contains(&path)) || !targets.insert(path) {
                        return Err(ParseDiag::new(r.target.span, "redirect targets alias"));
                    }
                }
            }
            if stage.spec.effect == Effect::Session && (pipe || !stages.is_empty()) {
                return Err(ParseDiag::new(stage.span, "session change must be standalone"));
            }
            upstream = match stage.spec.name {
                "head" | "tail" | "uniq" | "sort" if upstream == Shape::None => Shape::Bytes,
                "head" | "tail" | "uniq" | "sort" => upstream,
                _ => stage.spec.output,
            };
            let span = Span::new(start, stage.span.end);
            stages.push(stage);
            if !pipe { return Ok(Pipeline { span, stages, binding, condition, explain }); }
            self.newlines();
        }
    }
}

/// Admit the entire submission. No provider, VM evaluation or mutable session is needed.
pub fn parse(src: &str, engine: Option<&dyn SplashFrontEnd>) -> Result<Submission, ParseDiag> {
    let mut result = Submission { source: src.into(), program: None, pipelines: Vec::new(), background: false };
    let end = Span::new(src.len(), src.len());
    if let Some(code) = src.trim_start_matches([' ', '\t', '\n', '\r']).strip_prefix('=') {
        if code.trim().is_empty() { return Err(ParseDiag::incomplete(end, "expected Splash source")); }
        let offset = src.len() - code.len();
        let front = engine.ok_or_else(|| ParseDiag::new(Span::new(offset - 1, offset), "Splash adapter required"))?;
        result.program = Some(front.check_program(code).map_err(|mut d| {
            d.span.start += offset;
            d.span.end += offset;
            d
        })?);
        return Ok(result);
    }
    let mut p = Parser { tokens: lexer::lex(src, engine)?.into_iter().peekable(), end };
    p.newlines();
    let mut condition = Condition::Always;
    while p.tokens.peek().is_some() {
        let pipe = p.pipeline(condition)?;
        result.pipelines.push(pipe);
        let Some(t) = p.tokens.next() else { break };
        condition = match t.kind {
            Kind::Newline | Kind::Semi => Condition::Always,
            Kind::And => Condition::Success,
            Kind::Or => Condition::Failure,
            Kind::Background => {
                p.newlines();
                let first = &result.pipelines[0];
                if result.pipelines.len() != 1 || p.tokens.peek().is_some() || first.binding.is_some() ||
                    first.stages.iter().any(|s| s.spec.effect == Effect::Session) {
                    return Err(ParseDiag::new(t.span, "background requires a single pipeline without session changes"));
                }
                result.background = true;
                break;
            }
            _ => return Err(ParseDiag::new(t.span, "expected separator")),
        };
        p.newlines();
        if condition != Condition::Always && p.tokens.peek().is_none() {
            return Err(ParseDiag::incomplete(end, "expected pipeline after operator"));
        }
    }
    Ok(result)
}

pub fn needs_continuation(src: &str, engine: Option<&dyn SplashFrontEnd>) -> bool {
    parse(src, engine).is_err_and(|e| e.incomplete)
}
