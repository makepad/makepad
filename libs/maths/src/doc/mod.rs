//! The `.maths` document: plain text that is a book of prose, formulas, definitions and claims, live in any order.
//!
//! ```text
//! # The missing point
//!
//! Prose is anything else; $a + 1$ inside it is a formula, and $\alpha^2$ is TeX.
//!
//! a = slider(2, 0..5, 0.1)
//! f = |x| (x**2 - a**2)/(x - a)
//!
//!   plot(f, -5..5)
//!
//! > f(x) == x + a
//!
//! > (x**2 - a**2)/(x - a)
//! > = (x - a)*(x + a)/(x - a) -- a difference of squares
//! > = x + a
//! ```
//!
//! - `#` to `######`: a heading.
//! - `name = value`, `f = |x| body`, `fn f(x) { body }` at the start of a line: a definition. `slider(value, from..to, step)`
//!   is a number with a slider.
//! - Lines indented by two spaces or a tab: a formula to evaluate.
//! - `>`: a claim, checked; `when x > 0` after it says where it is to hold. A line that starts with `=` continues the one
//!   above it: a derivation, each step checked where both sides have a value. `-- text` gives the reason.
//! - A line that starts with `\` is prose whatever it looks like.
//!
//! A definition or formula goes on over indented lines and until its brackets close, never past an empty line, so a
//! bracket left open spoils one block and not the rest of the book.
//!
//! The text is the only truth: [`Document`] keeps every byte, and all else is derived from it. A document never changes;
//! an edit makes the next one, sharing every block it leaves alone. [`Graph`] orders the blocks by what they use, and
//! [`Book`] evaluates them, again only where something changed.

mod book;
mod graph;

pub use book::{Book, Outcome};
pub use graph::{Graph, Problem};

use crate::error::{MathsError, Result};
use crate::expr::numeric::to_real;
use crate::expr::SymId;
use crate::syntax::{self, OccId, Syntax, SyntaxKind, SyntaxNode};
use std::ops::Range;
use std::sync::Arc;

/// A block for as long as the document lives, also while its text changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlockId(pub u32);

/// A formula in the text and what the parser made of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Formula {
    /// Its bytes within the block.
    pub span: Range<usize>,
    pub syntax: Result<Syntax>,
}

impl Formula {
    fn new(text: &str, span: Range<usize>) -> Formula {
        Formula { syntax: syntax::parse(&text[span.clone()]), span }
    }
}

/// A slider on a definition's number.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Control {
    pub min: f64,
    pub max: f64,
    /// `None`: as fine as the screen shows.
    pub step: Option<f64>,
}

/// A formula, and the slider that drives it if it has one.
#[derive(Clone, Debug, PartialEq)]
pub struct Statement {
    /// `a` in `a = 2`, `f` in `fn f(x) { x**2 }`, also while the rest does not parse.
    pub name: Option<SymId>,
    pub formula: Formula,
    pub control: Option<Control>,
}

/// One line of a claim.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub formula: Formula,
    /// Whether it is equal to the line above, rather than a statement of its own.
    pub continues: bool,
    /// What it takes for granted: `x > 0` after `when`.
    pub given: Option<Formula>,
    /// The bytes of the reason given, within the block.
    pub reason: Option<Range<usize>>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum BlockKind {
    /// 1 to 6, and the bytes of the title.
    Heading { level: u8, title: Range<usize> },
    /// The bytes of the text, and the formulas inside it.
    Prose { text: Range<usize>, formulas: Vec<Formula> },
    Definition(Statement),
    Equation(Formula),
    Claim(Vec<Step>),
}

/// A piece of the document with the empty lines after it. Its spans count from its own start, so it can move unchanged.
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub id: BlockId,
    pub text: Arc<str>,
    pub kind: BlockKind,
}

impl Block {
    pub fn formulas(&self) -> Vec<&Formula> {
        match &self.kind {
            BlockKind::Heading { .. } => Vec::new(),
            BlockKind::Prose { formulas, .. } => formulas.iter().collect(),
            BlockKind::Definition(s) => vec![&s.formula],
            BlockKind::Equation(f) => vec![f],
            BlockKind::Claim(steps) => steps.iter().flat_map(|s| std::iter::once(&s.formula).chain(&s.given)).collect(),
        }
    }

    /// The name this block defines for the whole document.
    pub fn defines(&self) -> Option<SymId> {
        match &self.kind {
            BlockKind::Definition(s) => s.name,
            _ => None,
        }
    }

    pub fn control(&self) -> Option<Control> {
        match &self.kind {
            BlockKind::Definition(s) => s.control,
            _ => None,
        }
    }
}

/// A change of the text, and enough to take it back.
#[derive(Clone, Debug, PartialEq)]
pub struct Edit {
    /// Where the old text began in the source.
    pub at: usize,
    pub old: Arc<str>,
    pub new: Arc<str>,
}

impl Edit {
    /// The edit that undoes this one.
    pub fn inverse(&self) -> Edit {
        Edit { at: self.at, old: self.new.clone(), new: self.old.clone() }
    }

    /// This edit and then `next` as one, where `next` replaces just what this one wrote: the frames of one drag.
    pub fn then(&self, next: &Edit) -> Option<Edit> {
        (self.at == next.at && self.new == next.old).then(|| Edit { at: self.at, old: self.old.clone(), new: next.new.clone() })
    }
}

/// An unchangeable revision of the text and its blocks. A clone costs nothing.
#[derive(Clone, Debug)]
pub struct Document {
    source: Arc<str>,
    blocks: Arc<[(usize, Arc<Block>)]>,
    next: u32,
    revision: u64,
}

impl Document {
    /// Any text is a document: what does not parse is a block that says so.
    pub fn parse(source: &str) -> Document {
        Document { source: "".into(), blocks: Arc::new([]), next: 0, revision: 0 }.with_source(source.into(), 0)
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// Counts the edits since the document was opened.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The blocks in order, each with where it starts in the source.
    pub fn blocks(&self) -> impl ExactSizeIterator<Item = (usize, &Arc<Block>)> {
        self.blocks.iter().map(|(at, b)| (*at, b))
    }

    pub fn block(&self, id: BlockId) -> Option<(usize, &Arc<Block>)> {
        self.blocks().find(|b| b.1.id == id)
    }

    /// The block holding a byte of the source.
    pub fn block_at(&self, offset: usize) -> Option<(usize, &Arc<Block>)> {
        let i = self.blocks.partition_point(|b| b.0 <= offset).checked_sub(1)?;
        self.blocks().nth(i)
    }

    /// The text put together from the blocks: the source, byte for byte.
    pub fn serialize(&self) -> String {
        self.blocks.iter().map(|b| &*b.1.text).collect()
    }

    /// Replaces a range of the source.
    pub fn edit(&self, range: Range<usize>, text: &str) -> Result<(Document, Edit)> {
        let Some(old) = self.source.get(range.clone()) else {
            return Err(MathsError::Argument(format!("the document has no text at {}..{}", range.start, range.end)));
        };
        let edit = Edit { at: range.start, old: old.into(), new: text.into() };
        let source = [&self.source[..range.start], text, &self.source[range.end..]].concat();
        Ok((self.with_source(source.into(), self.revision + 1), edit))
    }

    /// Repeats or takes back an edit. Fails if the text it replaces is not there.
    pub fn apply(&self, edit: &Edit) -> Result<Document> {
        let range = edit.at..edit.at + edit.old.len();
        if self.source.get(range.clone()) != Some(&*edit.old) {
            return Err(MathsError::Argument("the edit belongs to another revision".into()));
        }
        Ok(self.edit(range, &edit.new)?.0)
    }

    /// The bytes in the source of an occurrence in formula `formula` of a block.
    pub fn occurrence(&self, block: BlockId, formula: usize, occ: OccId) -> Option<Range<usize>> {
        let (at, block) = self.block(block)?;
        let formula = *block.formulas().get(formula)?;
        let span = &formula.syntax.as_ref().ok()?.root.find(occ)?.span;
        let start = at + formula.span.start;
        Some(start + span.start..start + span.end)
    }

    /// Writes another number where one stands: a step of scrubbing.
    pub fn scrub(&self, block: BlockId, formula: usize, occ: OccId, value: &str) -> Result<(Document, Edit)> {
        match self.occurrence(block, formula, occ) {
            Some(range) => self.edit(range, value),
            None => Err(MathsError::Argument("there is no such number in the document".into())),
        }
    }

    /// The document of another text, keeping the blocks that stayed and the ids of those that changed.
    fn with_source(&self, source: Arc<str>, revision: u64) -> Document {
        let new = split(&source);
        let old = &self.blocks;
        let text = |r: &(Shape, Range<usize>)| &source[r.1.clone()];
        let before = new.iter().zip(old.iter()).take_while(|(n, o)| text(n) == &*o.1.text).count();
        let after = new[before..].iter().rev().zip(old[before..].iter().rev()).take_while(|(n, o)| text(n) == &*o.1.text).count();
        let mut left: Vec<&Arc<Block>> = old[before..old.len() - after].iter().map(|b| &b.1).collect();
        let changed = new.len() - before - after;
        let one_to_one = changed == left.len();
        let mut next = self.next;
        let mut blocks = Vec::with_capacity(new.len());
        for (i, (shape, range)) in new.iter().enumerate() {
            let block = if i < before {
                old[i].1.clone()
            } else if i >= new.len() - after {
                old[old.len() - (new.len() - i)].1.clone()
            } else {
                let mut block = Block { id: BlockId(0), text: source[range.clone()].into(), kind: shape.kind(&source[range.clone()]) };
                // A changed block is the old one that defines the same name, else the one in the same place.
                let name = block.defines();
                let same_name = || left.iter().position(|o| name.is_some() && o.defines() == name);
                let in_place = || (one_to_one && !left.is_empty()).then_some(0).filter(|_| left[0].defines().is_none() || name.is_none() || changed == 1);
                match same_name().or_else(in_place) {
                    Some(k) => block.id = left.remove(k).id,
                    None => {
                        block.id = BlockId(next);
                        next += 1;
                    }
                }
                Arc::new(block)
            };
            blocks.push((range.start, block));
        }
        Document { source, blocks: blocks.into(), next, revision }
    }
}

/// What a block's first line makes it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    Heading,
    Prose,
    Definition,
    Equation,
    Claim,
}

impl Shape {
    /// The shape of a line that is not empty.
    fn of(line: &str) -> Shape {
        let hashes = line.bytes().take_while(|b| *b == b'#').count();
        if (1..=6).contains(&hashes) && line[hashes..].chars().next().is_none_or(char::is_whitespace) {
            Shape::Heading
        } else if line.starts_with('>') {
            Shape::Claim
        } else if indented(line) {
            Shape::Equation
        } else if defined(line).is_some() {
            Shape::Definition
        } else {
            Shape::Prose
        }
    }

    fn kind(self, text: &str) -> BlockKind {
        let whole = trimmed(text, 0..text.len());
        match self {
            Shape::Heading => {
                let level = text[whole.clone()].bytes().take_while(|b| *b == b'#').count();
                BlockKind::Heading { level: level as u8, title: trimmed(text, whole.start + level..whole.end) }
            }
            Shape::Prose => BlockKind::Prose { formulas: inline(text, whole.clone()), text: whole },
            Shape::Definition => BlockKind::Definition(statement(text, whole)),
            Shape::Equation => BlockKind::Equation(Formula::new(text, whole)),
            Shape::Claim => BlockKind::Claim(steps(text)),
        }
    }
}

fn trimmed(text: &str, range: Range<usize>) -> Range<usize> {
    let part = &text[range.clone()];
    let start = range.start + (part.len() - part.trim_start().len());
    start..start.max(range.start + part.trim_end().len())
}

fn indented(line: &str) -> bool {
    line.starts_with("  ") || line.starts_with('\t')
}

/// The name a line defines: `name =`, `let name =`, `fn name(`, but not `name ==`.
fn defined(line: &str) -> Option<&str> {
    let word = |s: &str| s.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(s.len());
    let (is_function, rest) = match line.split_once([' ', '\t']) {
        Some(("fn", rest)) => (true, rest.trim_start()),
        Some(("let", rest)) => (false, rest.trim_start()),
        _ => (false, line),
    };
    if !rest.starts_with(char::is_alphabetic) {
        return None;
    }
    let (name, rest) = rest.split_at(word(rest));
    let rest = rest.trim_start();
    let defines = if is_function { rest.starts_with('(') } else { rest.starts_with('=') && !rest.starts_with("==") };
    defines.then_some(name)
}

/// How many brackets a line leaves open, strings aside.
fn open_brackets(line: &str) -> i32 {
    let (mut depth, mut quoted, mut escaped) = (0, false, false);
    for c in line.chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
    }
    depth
}

/// The blocks' bytes: they follow each other without a gap from the first byte to the last.
fn split(source: &str) -> Vec<(Shape, Range<usize>)> {
    let mut lines = Vec::new();
    let mut at = 0;
    for line in source.split_inclusive('\n') {
        lines.push((at, line));
        at += line.len();
    }
    let empty = |i: usize| lines.get(i).is_some_and(|l: &(usize, &str)| l.1.trim().is_empty());
    let mut out: Vec<(Shape, Range<usize>)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let from = lines[i].0;
        // Empty lines belong to the block before them; the first block has those at the top.
        while empty(i) {
            i += 1;
        }
        let Some((_, first)) = lines.get(i) else {
            out.push((Shape::Prose, from..source.len()));
            break;
        };
        let shape = Shape::of(first);
        let mut open = open_brackets(first);
        i += 1;
        while i < lines.len() && !empty(i) {
            let line = lines[i].1;
            let goes_on = match shape {
                Shape::Heading => false,
                Shape::Claim => line.starts_with('>'),
                Shape::Prose => indented(line) || Shape::of(line) == Shape::Prose,
                Shape::Definition | Shape::Equation => indented(line) || open > 0,
            };
            if !goes_on {
                break;
            }
            open += open_brackets(line);
            i += 1;
        }
        while empty(i) {
            i += 1;
        }
        out.push((shape, from..lines.get(i).map_or(source.len(), |l| l.0)));
    }
    out
}

/// The formulas between dollar signs. A dollar sign before a space or without a partner is one.
fn inline(text: &str, range: Range<usize>) -> Vec<Formula> {
    let mut out = Vec::new();
    let mut from = range.start;
    while let Some(open) = text[from..range.end].find('$').map(|i| from + i) {
        let start = open + 1;
        let Some(close) = text[start..range.end].find(['$', '\n']).map(|i| start + i) else { break };
        let inside = &text[start..close];
        if !text[close..].starts_with('$') || inside.is_empty() || inside.starts_with(char::is_whitespace) || inside.ends_with(char::is_whitespace) {
            from = start;
            continue;
        }
        // What is written in TeX is set as it is, and so is what no formula would say: `> 0`, `f'(x)`, `A B`.
        if !inside.contains(['\\', '^']) && !inside.contains("_{") {
            let formula = Formula::new(text, start..close);
            let is_one = formula.syntax.as_ref().is_ok_and(|s| !matches!(s.root.kind, SyntaxKind::Block));
            out.extend(is_one.then_some(formula));
        }
        from = close + 1;
    }
    out
}

/// A definition, with its slider: `a = slider(2, 0..5, 0.1)`.
fn statement(text: &str, range: Range<usize>) -> Statement {
    let mut formula = Formula::new(text, range.clone());
    let control = formula.syntax.as_ref().map_err(Clone::clone).and_then(slider);
    let control = control.unwrap_or_else(|error| {
        formula.syntax = Err(error);
        None
    });
    Statement { name: defined(&text[range]).map(SymId::new), formula, control }
}

fn slider(syntax: &Syntax) -> Result<Option<Control>> {
    let SyntaxKind::Define(_) = &syntax.root.kind else { return Ok(None) };
    let call = &syntax.root.children[0];
    let [callee, args @ ..] = &call.children[..] else { return Ok(None) };
    if call.kind != SyntaxKind::Call || !matches!(&callee.kind, SyntaxKind::Name(f) if &**f == "slider") {
        return Ok(None);
    }
    let number = |n: &SyntaxNode| syntax::term(syntax, n).ok().and_then(|e| to_real(&e)).filter(|x| x.is_finite());
    let ends = args.get(1).filter(|r| matches!(&r.kind, SyntaxKind::Infix(op) if op.starts_with("..")));
    let ends = ends.and_then(|r| Some((number(&r.children[0])?, number(&r.children[1])?))).filter(|(min, max)| min < max);
    let step = args.get(2).map(number);
    match (ends, step) {
        (Some((min, max)), None) => Ok(Some(Control { min, max, step: None })),
        (Some((min, max)), Some(Some(step))) if step > 0.0 && args.len() == 3 => Ok(Some(Control { min, max, step: Some(step) })),
        _ => Err(MathsError::parse(call.span.clone(), "a slider goes from a number up to a larger one, in steps above 0: slider(2, 0..5, 0.1)")),
    }
}

fn steps(text: &str) -> Vec<Step> {
    let mut out: Vec<Step> = Vec::new();
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let start = at;
        at += line.len();
        let Some(body) = line.strip_prefix('>') else { continue };
        let mut range = trimmed(text, start + 1..start + 1 + body.len());
        let mut reason = None;
        if let Some(i) = text[range.clone()].find(" -- ").map(|i| range.start + i) {
            reason = Some(trimmed(text, i + 4..range.end));
            range = trimmed(text, range.start..i);
        }
        let mut given = None;
        if let Some(i) = text[range.clone()].find(" when ").map(|i| range.start + i) {
            given = Some(Formula::new(text, trimmed(text, i + 6..range.end)));
            range = trimmed(text, range.start..i);
        }
        if range.is_empty() {
            continue;
        }
        let sign = ["==", "="].into_iter().find(|s| text[range.clone()].starts_with(s)).map_or(0, str::len);
        let continues = sign > 0 && !out.is_empty();
        if continues {
            range = trimmed(text, range.start + sign..range.end);
        }
        out.push(Step { formula: Formula::new(text, range), continues, given, reason });
    }
    out
}
