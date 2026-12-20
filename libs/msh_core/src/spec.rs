use crate::{ParseDiag, PartKind, Stage, Word};
use std::ops::RangeInclusive;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape { None, Bytes, Rows, Any, Artifact }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect { Pure, Read, Write, Trash, Session, Process, Network, View }

#[derive(Debug)]
pub struct CommandSpec {
    pub name: &'static str,
    pub flags: &'static str,
    pub arity: RangeInclusive<usize>,
    pub input: Shape,
    pub output: Shape,
    pub effect: Effect,
    pub help: &'static str,
    pub subcommands: &'static str,
    pub paths_from: Option<usize>,
}

macro_rules! spec {
    ($name:literal,$flags:literal,$arity:expr,$in:ident,$out:ident,$effect:ident,$paths:expr,$subs:literal,$help:literal) => {
        CommandSpec { name: $name, flags: $flags, arity: $arity, input: Shape::$in,
            output: Shape::$out, effect: Effect::$effect, paths_from: $paths, subcommands: $subs, help: $help }
    };
}

const MANY: usize = usize::MAX;
const FILES: Option<usize> = Some(0);
pub static COMMANDS: &[CommandSpec] = &[
    spec!("ls","-l -a -t -r -U --grid",0..=MANY,None,Rows,Read,FILES,"","List entries. -t by mtime, -r reverse, -U unsorted, -a hidden, -l long."),
    spec!("find","-a",0..=2,None,Rows,Read,FILES,"","Walk a directory, optionally filtering by a name pattern."),
    spec!("tree","-a",0..=1,None,Rows,Read,FILES,"","Walk a directory with depth."),
    spec!("stat","",1..=MANY,None,Rows,Read,FILES,"","Inspect file metadata."),
    spec!("cd","",0..=1,None,Any,Session,FILES,"","Change session directory. - returns to the previous one."),
    spec!("pwd","",0..=0,None,Any,Read,None,"","Return the session path."),
    spec!("cat","",0..=MANY,Bytes,Bytes,Read,FILES,"","Concatenate file bytes exactly."),
    spec!("grep","-i -n -r",1..=MANY,Any,Rows,Read,Some(1),"","Match a regex in lines, entries or files."),
    spec!("rg","-i -n",1..=MANY,Any,Rows,Read,Some(1),"","Search files recursively or filter a stream by regex."),
    spec!("cp","",2..=2,None,Any,Write,FILES,"","Copy file to a new path."),
    spec!("mv","",2..=2,None,Any,Write,FILES,"","Move to a vacant path."),
    spec!("rm","-r -R --recursive --permanent --force-permanent --confirm",1..=MANY,None,Rows,Trash,FILES,"","Move to Trash. Permanent recursive or multiple removal requires --confirm."),
    spec!("mkdir","-p",1..=MANY,None,Any,Write,FILES,"","Create directories, including parents with -p."),
    spec!("touch","",1..=MANY,None,Any,Write,FILES,"","Create files or update modification time."),
    spec!("trash","--confirm",1..=2,None,Any,Trash,None,"list restore empty","List receipts, restore an ID or empty Trash with --confirm."),
    spec!("undo","",0..=0,None,Any,Trash,None,"","Restore the last trashed item."),
    spec!("ps","",0..=0,None,Rows,Process,None,"","List processes."),
    spec!("kill","--confirm",1..=2,None,Any,Process,None,"","Signal PID [signal number], requires --confirm."),
    spec!("head","-n",0..=1,Any,Any,Read,FILES,"","Take the first -n rows or lines (default 10)."),
    spec!("tail","-n",0..=1,Any,Any,Read,FILES,"","Keep the last -n rows or lines (default 10)."),
    spec!("wc","-l -w -c",0..=1,Any,Rows,Read,FILES,"","Count lines, words and bytes."),
    spec!("diff","",2..=2,None,Artifact,Read,FILES,"","Describe the differing region of two files."),
    spec!("sort","-r",0..=2,Any,Any,Pure,None,"","Stable sort by .field [asc|desc] or lines."),
    spec!("uniq","",0..=0,Any,Any,Pure,None,"","Remove adjacent duplicates."),
    spec!("where","",1..=1,Rows,Rows,Pure,None,"","Filter rows with @(predicate)."),
    spec!("each","",1..=1,Rows,Any,Pure,None,"","Map rows with @(expression)."),
    spec!("select","",1..=MANY,Rows,Rows,Pure,None,"","Project .fields, preserving row identity."),
    spec!("paths","--null",0..=0,Rows,Bytes,Pure,None,"","Emit entry paths, optionally NUL separated."),
    spec!("table","",0..=0,Rows,Rows,View,None,"","Display rows as a table."),
    spec!("grid","",0..=0,Rows,Rows,View,None,"","Display entries as a grid."),
    spec!("img","",0..=1,Bytes,Artifact,Read,FILES,"","Inspect an image file or byte stream."),
    spec!("chart","--bar --scatter",1..=MANY,Rows,Artifact,View,None,"","Plot .x .y columns or one numeric series."),
    spec!("plot","--bar --scatter",1..=MANY,Rows,Artifact,View,None,"","Plot .x .y columns or one numeric series."),
    spec!("spark","",1..=1,Rows,Artifact,View,None,"","Plot a compact numeric series."),
    spec!("http","",1..=2,Bytes,Artifact,Network,None,"","Request [METHOD] URL with optional body on stdin."),
    spec!("open","",1..=1,None,Any,View,FILES,"","Ask the host to open a path."),
    spec!("preview","",1..=1,None,Artifact,View,FILES,"","Request a file preview."),
    spec!("finder","",0..=1,None,Any,View,FILES,"","Reveal a path in the file manager."),
    spec!("reveal","",0..=1,None,Any,View,FILES,"","Reveal a path in the file manager."),
    spec!("from","",1..=1,Any,Any,Pure,None,"json csv toml text","Decode a byte stream."),
    spec!("to","",1..=1,Any,Bytes,Pure,None,"json csv toml text","Encode structured data."),
    spec!("echo","-n",0..=MANY,None,Bytes,Pure,None,"","Print arguments separated by spaces. -n omits LF."),
    spec!("env","",0..=0,None,Rows,Pure,None,"","List filtered session variables."),
    spec!("export","",1..=2,None,Any,Session,None,"","Set NAME=value or NAME value for this session."),
    spec!("history","",0..=0,None,Rows,Pure,None,"","List redacted commands."),
    spec!("jobs","",0..=0,None,Rows,Pure,None,"","List background runs."),
    spec!("cancel","",1..=1,None,Any,Session,None,"","Stop a background run by ID."),
    spec!("prefix","",1..=1,None,Any,Pure,None,"","Snapshot a retained prefix."),
    spec!("follow","",1..=1,None,Any,Pure,None,"","Drain a background run and read its result."),
    spec!("explain","",1..=MANY,None,Any,Pure,None,"","Describe stages, effects and redirects without running them."),
    spec!("type","",1..=1,None,Any,Pure,None,"","Show command resolution."),
    spec!("man","",0..=1,None,Any,Pure,None,"","Show command usage and flags."),
    spec!("help","",0..=1,None,Any,Pure,None,"","List commands or show usage and flags."),
    spec!("clear","",0..=0,None,Any,Session,None,"","Clear the view, preserving blocks."),
];

pub(crate) static VALUE: CommandSpec = spec!("value","",1..=1,None,Any,Pure,None,"","Replay a value.");

pub fn command(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|c| c.name == name)
}

impl Stage {
    pub(crate) fn admit(&mut self, words: Vec<Word>) -> Result<(), ParseDiag> {
        let spec = self.spec;
        let error = |msg: &str| ParseDiag::new(self.span, format!("{}: {msg}", spec.name));
        let mut options = true;
        let mut it = words.into_iter();
        while let Some(w) = it.next() {
            if let Some(s) = w.bare().filter(|s| options && s.starts_with('-') && *s != "-") {
                if s == "--" { options = false; continue; }
                let mut rest = &s[1..];
                while !rest.is_empty() {
                    let flag = if rest.starts_with('-') {
                        rest = "";
                        s.to_string()
                    } else {
                        let c = rest.chars().next().unwrap();
                        rest = &rest[c.len_utf8()..];
                        format!("-{c}")
                    };
                    if !spec.flags.split_whitespace().any(|f| f == flag) {
                        return Err(ParseDiag::new(w.span, format!("{}: unknown flag {flag}", spec.name)));
                    }
                    if flag == "-n" && matches!(spec.name, "head" | "tail") {
                        let count = if rest.is_empty() {
                            it.next().and_then(|v| v.bare()?.parse().ok())
                        } else { rest.parse().ok() };
                        self.count = Some(count.ok_or_else(|| error("-n requires an unsigned count"))?);
                        break;
                    }
                    self.flags.push(flag);
                }
            } else {
                self.args.push(w);
            }
        }
        let n = self.args.len();
        if !spec.arity.contains(&n) { return Err(error(spec.help)); }
        let first = self.args.first().and_then(Word::bare);
        if let Some(start) = spec.paths_from {
            for w in self.args.iter().skip(start).filter(|w| w.has_pattern()) {
                let mut pattern = String::new();
                for part in &w.parts {
                    match &part.kind {
                        PartKind::Literal(s) if part.quote == crate::Quote::Bare => pattern.push_str(s),
                        PartKind::Literal(s) => pattern.push_str(&crate::glob::escape(s)),
                        _ => pattern.push('_'),
                    }
                }
                crate::glob::validate(&pattern).map_err(|e| ParseDiag::new(w.span, e))?;
            }
        }
        if !spec.subcommands.is_empty() && !spec.subcommands.split_whitespace().any(|v| Some(v) == first) {
            return Err(error(spec.subcommands));
        }
        match spec.name {
            "trash" if (first == Some("restore")) != (n == 2) => return Err(error(spec.help)),
            "trash" if first == Some("empty") && !self.flag("--confirm") => return Err(error(spec.help)),
            "kill" if !self.flag("--confirm") => return Err(error(spec.help)),
            "kill" if self.args.iter().filter_map(Word::literal).any(|s| s.parse::<u32>().is_err()) =>
                return Err(error("expected a PID and optional signal number")),
            "find" if n == 2 => {
                if let Some(pattern) = self.args[1].literal() {
                    crate::glob::NamePattern::new(&pattern).map_err(|e| error(&e))?;
                }
            }
            "cancel" | "prefix" | "follow" if !matches!(self.args[0].value(), Some(PartKind::Ref(r)) if r.selectors.is_empty())
                && !first.is_some_and(|s| s.parse::<u64>().is_ok_and(|id| id > 0)) =>
                return Err(error("expected a block reference or ID")),
            "where" | "each" if !matches!(self.args[0].value(), Some(PartKind::Island(_))) => return Err(error(spec.help)),
            "sort" if n == 2 && !matches!(self.args[1].bare(), Some("asc" | "desc")) => return Err(error(spec.help)),
            "export" if first.is_some_and(|s| match s.split_once('=') {
                Some((key, _)) => n != 1 || !crate::lexer::name(key),
                None => n != 2 || !crate::lexer::name(s),
            }) => return Err(error(spec.help)),
            "grep" | "rg" => {
                if let Some(pattern) = self.args[0].literal() {
                    makepad_regex::Regex::new(&pattern).map_err(|e| error(&e.to_string()))?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl Word {
    pub fn literal(&self) -> Option<String> {
        self.parts.iter().map(|part| match &part.kind {
            PartKind::Literal(s) => Some(s.as_str()),
            _ => None,
        }).collect()
    }
}
