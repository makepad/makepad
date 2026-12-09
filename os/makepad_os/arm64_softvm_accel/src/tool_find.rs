//! `find -P`: a depth-bounded expression parser and an iterative, pre-order walk.
//!
//! Supported: `-P`; global `-maxdepth`/`-mindepth`; tests `-name`, `-iname`,
//! `-path`/`-wholename`, `-type f|d|l`, `-empty`, `-size`, `-true`, `-false`;
//! actions `-print`, `-print0`, `-prune`; operators `( )`, `!`/`-not`,
//! `-a`/`-and`/juxtaposition, `-o`/`-or`. Anything else falls back.
//!
//! An entry's evaluation is resumable: an explicit frame stack over the
//! expression, at most one VFS call per unit of work, glob matches one DP row
//! at a time, and `-print` paths streamed so pending output never passes
//! `MAX_EMIT_CHUNK`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::glob::{compile_glob, Glob, GlobOpts, GlobRun, GlobScratch};
use crate::walk::{WalkEntry, WalkError, WalkStep, Walker};
use crate::{charge, check_targets, errno_text, AccelFallback, AccelRequest, Out, ReadOnlyVfs, VfsKind, Work, EIO, FUEL_VFS_OP, MAX_EMIT_CHUNK, MAX_NESTING_DEPTH};

/// Primaries and operators one expression may hold; bounds each entry's
/// evaluation and the `-print`s one entry can emit.
const MAX_FIND_NODES: usize = 512;

fn fb(reason: &'static str) -> AccelFallback {
    AccelFallback::new(reason)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cmp {
    Less,
    Equal,
    Greater,
}

/// An expression node; operators name their operands by index.
enum Node {
    And(Vec<usize>),
    Or(Vec<usize>),
    Not(usize),
    Name(Glob),
    Path(Glob),
    Type(VfsKind),
    Empty,
    Size { cmp: Cmp, n: u64, unit: u64 },
    Print,
    Print0,
    Prune,
    Bool(bool),
}

struct Parser<'a> {
    toks: &'a [String],
    pos: usize,
    depth: usize,
    utf8: bool,
    has_action: bool,
    has_print: bool,
    count: usize,
    nodes: Vec<Node>,
    max_depth: Option<usize>,
    min_depth: usize,
}

fn number(value: &str) -> Result<u64, AccelFallback> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(fb("malformed find expression"));
    }
    let mut n: u64 = 0;
    for b in value.bytes() {
        n = n.checked_mul(10).and_then(|n| n.checked_add((b - b'0') as u64)).ok_or(fb("malformed find expression"))?;
    }
    Ok(n)
}

impl Parser<'_> {
    fn count_node(&mut self) -> Result<(), AccelFallback> {
        self.count += 1;
        if self.count > MAX_FIND_NODES {
            return Err(fb("find expression too large"));
        }
        Ok(())
    }

    fn add(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    fn peek(&self) -> Option<&str> {
        self.toks.get(self.pos).map(|s| s.as_str())
    }

    fn next(&mut self) -> Option<&str> {
        let tok = self.toks.get(self.pos).map(|s| s.as_str());
        self.pos += 1;
        tok
    }

    fn arg(&mut self) -> Result<String, AccelFallback> {
        self.next().map(String::from).ok_or(fb("find primary missing its argument"))
    }

    fn or(&mut self) -> Result<usize, AccelFallback> {
        let mut alts = alloc::vec![self.and()?];
        while matches!(self.peek(), Some("-o") | Some("-or")) {
            self.pos += 1;
            alts.push(self.and()?);
        }
        Ok(if let [one] = alts.as_slice() { *one } else { self.add(Node::Or(alts)) })
    }

    fn and(&mut self) -> Result<usize, AccelFallback> {
        let mut items = alloc::vec![self.unary()?];
        loop {
            match self.peek() {
                None | Some(")") | Some("-o") | Some("-or") => break,
                Some("-a") | Some("-and") => {
                    self.pos += 1;
                    items.push(self.unary()?);
                }
                Some(_) => items.push(self.unary()?),
            }
        }
        Ok(if let [one] = items.as_slice() { *one } else { self.add(Node::And(items)) })
    }

    fn unary(&mut self) -> Result<usize, AccelFallback> {
        match self.peek() {
            Some("!") | Some("-not") | Some("(") => {
                self.count_node()?;
                self.depth += 1;
                if self.depth > MAX_NESTING_DEPTH {
                    return Err(fb("find expression nesting exceeds MAX_NESTING_DEPTH"));
                }
                let open = self.next() == Some("(");
                let node = if open {
                    if self.peek() == Some(")") {
                        return Err(fb("empty parentheses in find expression"));
                    }
                    let inner = self.or()?;
                    if self.next() != Some(")") {
                        return Err(fb("unbalanced parentheses in find expression"));
                    }
                    inner
                } else {
                    let inner = self.unary()?;
                    self.add(Node::Not(inner))
                };
                self.depth -= 1;
                Ok(node)
            }
            _ => {
                let node = self.primary()?;
                Ok(self.add(node))
            }
        }
    }

    fn glob(&self, pattern: &str, ascii_ci: bool) -> Result<Glob, AccelFallback> {
        compile_glob(pattern, GlobOpts { path_sep_aware: false, ascii_ci, utf8: self.utf8 })
    }

    fn primary(&mut self) -> Result<Node, AccelFallback> {
        let Some(tok) = self.next().map(String::from) else { return Err(fb("malformed find expression")) };
        self.count_node()?;
        Ok(match tok.as_str() {
            "-name" | "-iname" => {
                let pattern = self.arg()?;
                Node::Name(self.glob(&pattern, tok == "-iname")?)
            }
            "-path" | "-wholename" => {
                let pattern = self.arg()?;
                Node::Path(self.glob(&pattern, false)?)
            }
            "-type" => match self.arg()?.as_str() {
                "f" => Node::Type(VfsKind::File),
                "d" => Node::Type(VfsKind::Dir),
                "l" => Node::Type(VfsKind::Symlink),
                _ => return Err(fb("unsupported find -type")),
            },
            "-empty" => Node::Empty,
            "-size" => {
                let spec = self.arg()?;
                let (cmp, rest) = match spec.as_bytes().first() {
                    Some(b'+') => (Cmp::Greater, spec.get(1..).unwrap_or("")),
                    Some(b'-') => (Cmp::Less, spec.get(1..).unwrap_or("")),
                    _ => (Cmp::Equal, spec.as_str()),
                };
                let (digits, unit) = match rest.as_bytes().last() {
                    Some(b'b') => (rest.get(..rest.len() - 1), 512),
                    Some(b'c') => (rest.get(..rest.len() - 1), 1),
                    Some(b'w') => (rest.get(..rest.len() - 1), 2),
                    Some(b'k') => (rest.get(..rest.len() - 1), 1024),
                    Some(b'M') => (rest.get(..rest.len() - 1), 1024 * 1024),
                    Some(b'G') => (rest.get(..rest.len() - 1), 1024 * 1024 * 1024),
                    _ => (Some(rest), 512),
                };
                Node::Size { cmp, n: number(digits.unwrap_or(""))?, unit }
            }
            "-print" => {
                self.has_action = true;
                self.has_print = true;
                Node::Print
            }
            "-print0" => {
                self.has_action = true;
                Node::Print0
            }
            "-prune" => Node::Prune,
            "-true" => Node::Bool(true),
            "-false" => Node::Bool(false),
            "-maxdepth" => {
                self.max_depth = Some(usize::try_from(number(&self.arg()?)?).unwrap_or(usize::MAX));
                Node::Bool(true)
            }
            "-mindepth" => {
                self.min_depth = usize::try_from(number(&self.arg()?)?).unwrap_or(usize::MAX);
                Node::Bool(true)
            }
            "-follow" => return Err(fb("find -follow")),
            _ => return Err(fb("unsupported find primary")),
        })
    }
}

/// A node under evaluation; `next` is the operand an operator tries next.
#[derive(Clone, Copy)]
struct Frame {
    node: usize,
    next: usize,
}

/// One entry under evaluation, resumable between any two units of work. Its
/// size and emptiness are fetched only when a test reaches them, then kept.
struct Visit {
    ino: u64,
    kind: VfsKind,
    name: String,
    path: String,
    size: Option<u64>,
    empty: Option<bool>,
    stack: Vec<Frame>,
    /// The value of the node just finished, for its parent.
    val: Option<bool>,
    run: GlobRun,
    /// Bytes of the current `-print`'s path already queued.
    print_off: usize,
    prune: bool,
    then: Then,
}

/// What follows a visit.
enum Then {
    Root(usize),
    Walk(usize, WalkEntry),
}

struct Root {
    ino: u64,
    display: String,
}

enum Phase {
    Root(usize),
    Visit(alloc::boxed::Box<Visit>),
    Walk(usize),
    Done,
}

pub(crate) struct FindEngine {
    nodes: Vec<Node>,
    root: usize,
    max_depth: Option<usize>,
    min_depth: usize,
    roots: Vec<Root>,
    walker: Walker,
    scratch: GlobScratch,
    phase: Phase,
}

/// `base_name` with trailing slashes removed, as findutils matches `-name` on operands.
fn operand_name(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return if path.is_empty() { path } else { "/" };
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

impl FindEngine {
    pub fn new(req: &AccelRequest) -> Result<Self, AccelFallback> {
        let args = &req.args;
        let mut i = 0;
        while let Some(arg) = args.get(i) {
            match arg.as_str() {
                "-P" => i += 1,
                "-H" => return Err(fb("find -H")),
                "-L" => return Err(fb("find -L")),
                "--" => {
                    i += 1;
                    break;
                }
                a if a.starts_with("-D") || a.starts_with("-O") => return Err(fb("find debug/optimisation options")),
                _ => break,
            }
        }
        let mut paths = Vec::new();
        while let Some(arg) = args.get(i) {
            if arg.starts_with('-') || arg == "(" || arg == "!" || arg == ")" {
                break;
            }
            paths.push(arg.clone());
            i += 1;
        }
        check_targets(&paths, &req.targets)?;
        let toks = args.get(i..).unwrap_or(&[]);
        let utf8 = !matches!(req.locale.as_str(), "" | "C" | "POSIX");
        let mut p = Parser { toks, pos: 0, depth: 0, utf8, has_action: false, has_print: false, count: 0, nodes: Vec::new(), max_depth: None, min_depth: 0 };
        let mut root = if toks.is_empty() { p.add(Node::Bool(true)) } else { p.or()? };
        if p.pos != toks.len() {
            return Err(fb("malformed find expression"));
        }
        // findutils quotes control characters in `-print` output to a terminal.
        if req.stdout_is_tty && (p.has_print || !p.has_action) {
            return Err(fb("find -print on tty"));
        }
        if !p.has_action {
            let print = p.add(Node::Print);
            root = p.add(Node::And(alloc::vec![root, print]));
        }
        let roots = if req.targets.is_empty() {
            alloc::vec![Root { ino: req.cwd_ino, display: String::from(".") }]
        } else {
            req.targets.iter().map(|t| Root { ino: t.ino, display: t.display.clone() }).collect()
        };
        Ok(FindEngine {
            nodes: p.nodes,
            root,
            max_depth: p.max_depth,
            min_depth: p.min_depth,
            roots,
            walker: Walker::new(),
            scratch: GlobScratch::new(),
            phase: Phase::Root(0),
        })
    }

    fn cap(path: &str, err: i32) -> Work {
        let mut message = Vec::new();
        message.extend_from_slice("find: \u{2018}".as_bytes());
        message.extend_from_slice(path.as_bytes());
        message.extend_from_slice("\u{2019}: ".as_bytes());
        message.extend_from_slice(errno_text(err).as_bytes());
        message.push(b'\n');
        Work::Cap { reason: "VFS error during find", message, code: 1 }
    }

    #[allow(clippy::too_many_arguments)]
    fn visit(&self, ino: u64, kind: VfsKind, size: Option<u64>, name: String, path: String, depth: usize, then: Then) -> Phase {
        let stack = if depth < self.min_depth { Vec::new() } else { alloc::vec![Frame { node: self.root, next: 0 }] };
        Phase::Visit(alloc::boxed::Box::new(Visit { ino, kind, name, path, size, empty: None, stack, val: None, run: GlobRun::default(), print_off: 0, prune: false, then }))
    }

    pub fn work(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, out: &mut Out) -> Work {
        match core::mem::replace(&mut self.phase, Phase::Done) {
            Phase::Done => Work::Finished(0),
            Phase::Root(idx) => {
                let Some(root) = self.roots.get(idx) else { return Work::Continue };
                let (ino, display) = (root.ino, root.display.clone());
                charge(fuel, FUEL_VFS_OP);
                let meta = match vfs.getattr(ino) {
                    Ok(meta) => meta,
                    Err(e) => return Self::cap(&display, e),
                };
                let name = String::from(operand_name(&display));
                self.phase = self.visit(ino, meta.kind, Some(meta.size), name, display, 0, Then::Root(idx));
                Work::Continue
            }
            Phase::Visit(mut v) => match self.eval(vfs, fuel, out, &mut v) {
                Err(w) => w,
                Ok(false) => {
                    self.phase = Phase::Visit(v);
                    Work::Continue
                }
                Ok(true) => self.visited(*v),
            },
            Phase::Walk(idx) => {
                self.phase = Phase::Walk(idx);
                match self.walker.next(vfs, fuel) {
                    Err(WalkError::Vfs(e)) => {
                        let path = self.walker.display.clone();
                        Self::cap(&path, e)
                    }
                    Err(WalkError::TooDeep) => {
                        let path = self.walker.display.clone();
                        Work::Cap { reason: "walk depth exceeds MAX_WALK_DEPTH", message: too_deep(&path), code: 1 }
                    }
                    Ok(WalkStep::Progress) | Ok(WalkStep::Left) => Work::Continue,
                    Ok(WalkStep::Done) => {
                        self.phase = Phase::Root(idx + 1);
                        Work::Continue
                    }
                    Ok(WalkStep::Entry(entry)) => {
                        let path = self.walker.child_display(&entry.name);
                        self.phase = self.visit(entry.ino, entry.kind, None, entry.name.clone(), path, entry.depth, Then::Walk(idx, entry));
                        Work::Continue
                    }
                }
            }
        }
    }

    /// Continues the walk after an entry's evaluation finished.
    fn visited(&mut self, v: Visit) -> Work {
        match v.then {
            Then::Root(idx) => {
                if v.kind == VfsKind::Dir && !v.prune && self.max_depth != Some(0) {
                    self.walker.start(v.ino, &v.path, "");
                    self.phase = Phase::Walk(idx);
                } else {
                    self.phase = Phase::Root(idx + 1);
                }
            }
            Then::Walk(idx, entry) => {
                self.phase = Phase::Walk(idx);
                let descend = entry.kind == VfsKind::Dir && !v.prune && self.max_depth.is_none_or(|m| entry.depth < m);
                if descend && self.walker.enter(&entry).is_err() {
                    return Work::Cap { reason: "walk depth exceeds MAX_WALK_DEPTH", message: too_deep(&v.path), code: 1 };
                }
            }
        }
        Work::Continue
    }

    /// Advances `v`'s evaluation by leaves (one fuel each, globs by DP rows):
    /// `Ok(true)` once finished, `Ok(false)` to resume after fuel ran out, a
    /// VFS call was made, or a full chunk of output is pending.
    fn eval(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, out: &mut Out, v: &mut Visit) -> Result<bool, Work> {
        let mut progressed = false;
        loop {
            let Some(&Frame { node: id, next }) = v.stack.last() else { return Ok(true) };
            let Some(node) = self.nodes.get(id) else { return Ok(true) };
            let result = match node {
                Node::And(items) | Node::Or(items) => {
                    let and = matches!(node, Node::And(_));
                    match v.val.take() {
                        // `-a` stops at a false operand, `-o` at a true one.
                        Some(val) if val != and => val,
                        _ => match items.get(next) {
                            Some(&child) => {
                                if let Some(top) = v.stack.last_mut() {
                                    top.next += 1;
                                }
                                v.stack.push(Frame { node: child, next: 0 });
                                continue;
                            }
                            None => and,
                        },
                    }
                }
                Node::Not(child) => match v.val.take() {
                    Some(val) => !val,
                    None => {
                        v.stack.push(Frame { node: *child, next: 0 });
                        continue;
                    }
                },
                leaf => {
                    if progressed && *fuel == 0 {
                        return Ok(false);
                    }
                    progressed = true;
                    charge(fuel, 1);
                    match Self::leaf(leaf, &mut self.scratch, vfs, fuel, out, v)? {
                        Some(b) => b,
                        None => return Ok(false),
                    }
                }
            };
            v.stack.pop();
            v.val = Some(result);
        }
    }

    /// One leaf's value, or `None` to resume it later.
    fn leaf(node: &Node, scratch: &mut GlobScratch, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, out: &mut Out, v: &mut Visit) -> Result<Option<bool>, Work> {
        Ok(Some(match node {
            Node::Name(g) => return Ok(g.match_step(&v.name, &mut v.run, scratch, fuel)),
            Node::Path(g) => return Ok(g.match_step(&v.path, &mut v.run, scratch, fuel)),
            Node::Type(k) => v.kind == *k,
            Node::Empty => match (v.empty, v.kind, v.size) {
                (Some(empty), _, _) => empty,
                (None, VfsKind::File, Some(size)) => size == 0,
                (None, VfsKind::Dir, _) => {
                    charge(fuel, FUEL_VFS_OP);
                    let entries = vfs.readdir_after(v.ino, None, 1).map_err(|e| Self::cap(&v.path, e))?;
                    if entries.len() > 1 {
                        return Err(Self::cap(&v.path, EIO));
                    }
                    v.empty = Some(entries.is_empty());
                    return Ok(None);
                }
                (None, VfsKind::Symlink, _) => false,
                (None, VfsKind::File, None) => return Self::fetch_size(vfs, fuel, v),
            },
            Node::Size { cmp, n, unit } => {
                let Some(size) = v.size else { return Self::fetch_size(vfs, fuel, v) };
                let units = if *unit == 1 { size } else { size.div_ceil(*unit) };
                match cmp {
                    Cmp::Less => units < *n,
                    Cmp::Equal => units == *n,
                    Cmp::Greater => units > *n,
                }
            }
            Node::Print | Node::Print0 => {
                // Stream the path and its terminator within one chunk of pending output.
                let room = MAX_EMIT_CHUNK.saturating_sub(out.pending_stdout());
                let path = v.path.as_bytes();
                let to = v.print_off + room.min(path.len() + 1 - v.print_off);
                out.stdout.extend_from_slice(path.get(v.print_off..to.min(path.len())).unwrap_or(&[]));
                if to <= path.len() {
                    v.print_off = to;
                    return Ok(None);
                }
                out.stdout.push(if matches!(node, Node::Print0) { 0 } else { b'\n' });
                v.print_off = 0;
                true
            }
            Node::Prune => {
                v.prune = true;
                true
            }
            Node::Bool(b) => *b,
            Node::And(_) | Node::Or(_) | Node::Not(_) => false,
        }))
    }

    fn fetch_size(vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64, v: &mut Visit) -> Result<Option<bool>, Work> {
        charge(fuel, FUEL_VFS_OP);
        v.size = Some(vfs.getattr(v.ino).map_err(|e| Self::cap(&v.path, e))?.size);
        Ok(None)
    }
}

fn too_deep(path: &str) -> Vec<u8> {
    let mut message = Vec::new();
    message.extend_from_slice("find: \u{2018}".as_bytes());
    message.extend_from_slice(path.as_bytes());
    message.extend_from_slice("\u{2019}: directory nesting too deep\n".as_bytes());
    message
}
