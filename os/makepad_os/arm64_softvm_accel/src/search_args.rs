//! Command-line parsing for `rg` and `grep -r`. Everything is validated here,
//! before byte #1: an unknown flag, a value it cannot parse or a combination
//! whose output it does not reproduce returns a fallback.

use alloc::string::String;
use alloc::vec::Vec;

use crate::glob::{compile_glob, Glob, GlobOpts, GlobRun, GlobScratch, Overrides};
use crate::regex_nfa::{CaseMode, Dialect, Regex, RegexConfig, RegexSyntax};
use crate::{check_targets, AccelFallback, AccelRequest, AccelTool, MAX_CONTEXT_LINES, MAX_IGNORE_RULES, MAX_NFA_INSTS};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutMode {
    Lines,
    Only,
    Count,
    FilesWith,
    FilesWithout,
    Quiet,
    /// `rg --files`.
    ListFiles,
}

pub(crate) struct SearchConfig {
    pub rg: bool,
    pub mode: OutMode,
    /// `rg -c -o`: count matches rather than lines.
    pub count_only: bool,
    pub regex: Option<Regex>,
    pub invert: bool,
    pub line_number: bool,
    pub with_filename: Option<bool>,
    pub max_count: Option<u64>,
    pub before: usize,
    pub after: usize,
    /// GNU grep: a context flag was given, even `-C0`, so groups get `--` separators.
    pub context_set: bool,
    pub null: bool,
    pub hidden: bool,
    pub no_ignore: bool,
    pub max_depth: Option<usize>,
    pub overrides: Overrides,
    pub types: TypeFilter,
    /// `grep --include`/`--exclude`, in option order: `(glob, is_include)`.
    pub include: Vec<(Glob, bool)>,
    pub exclude_dir: Vec<Glob>,
    pub skip_binary: bool,
    pub dialect: Dialect,
}

fn fb(reason: &'static str) -> AccelFallback {
    AccelFallback::new(reason)
}

/// ripgrep 15.2 built-in file types (`rg --type-list`) the accelerator knows.
const TYPES: &[(&str, &str)] = &[
    ("asm", "*.S,*.asm,*.s"),
    ("bazel", "*.BUILD,*.bazel,*.bazelrc,*.bzl,BUILD,MODULE.bazel,WORKSPACE,WORKSPACE.bazel,WORKSPACE.bzlmod"),
    ("c", "*.[chH],*.[chH].in,*.cats"),
    ("cmake", "*.cmake,CMakeLists.txt"),
    ("config", "*.cfg,*.conf,*.config,*.ini"),
    ("cpp", "*.[ChH],*.[ChH].in,*.[ch]pp,*.[ch]pp.in,*.[ch]xx,*.[ch]xx.in,*.cc,*.cc.in,*.hh,*.hh.in,*.inl"),
    ("cs", "*.cs"),
    ("csharp", "*.cs"),
    ("css", "*.css,*.scss"),
    ("csv", "*.csv"),
    ("cuda", "*.cu,*.cuh"),
    ("dart", "*.dart"),
    ("docker", "*Dockerfile*"),
    ("elixir", "*.eex,*.ex,*.exs,*.heex,*.leex,*.livemd"),
    ("erlang", "*.erl,*.hrl"),
    ("go", "*.go"),
    ("graphql", "*.graphql,*.graphqls"),
    ("h", "*.h,*.hh,*.hpp"),
    ("haskell", "*.c2hs,*.cpphs,*.hs,*.hsc,*.lhs"),
    ("html", "*.ejs,*.htm,*.html"),
    ("java", "*.java,*.jsp,*.jspx,*.properties"),
    ("js", "*.cjs,*.js,*.jsx,*.mjs,*.vue"),
    ("json", "*.json,*.sarif,composer.lock"),
    ("jsonl", "*.jsonl"),
    ("julia", "*.jl"),
    ("kotlin", "*.kt,*.kts"),
    ("less", "*.less"),
    ("lock", "*.lock,package-lock.json"),
    ("log", "*.log"),
    ("lua", "*.lua"),
    ("make", "*.mak,*.mk,Makefile.*,[Gg][Nn][Uu]makefile,[Gg][Nn][Uu]makefile.am,[Gg][Nn][Uu]makefile.in,[Mm]akefile,[Mm]akefile.am,[Mm]akefile.in"),
    ("markdown", "*.markdown,*.md,*.mdown,*.mdwn,*.mdx,*.mkd,*.mkdn"),
    ("md", "*.markdown,*.md,*.mdown,*.mdwn,*.mdx,*.mkd,*.mkdn"),
    ("nix", "*.nix"),
    ("ocaml", "*.ml,*.mli,*.mll,*.mly"),
    ("perl", "*.PL,*.perl,*.pl,*.plh,*.plx,*.pm,*.t"),
    ("php", "*.php,*.php3,*.php4,*.php5,*.php7,*.php8,*.pht,*.phtml"),
    ("proto", "*.proto"),
    ("py", "*.py,*.pyi"),
    ("r", "*.R,*.Rmd,*.Rnw,*.r,*.rmd,*.rnw"),
    ("rst", "*.rst"),
    ("ruby", "*.gemspec,*.rake,*.rb,*.rbw,.irbrc,Gemfile,Rakefile,config.ru"),
    ("rust", "*.rs"),
    ("sass", "*.sass,*.scss"),
    ("scala", "*.sbt,*.scala"),
    ("sh", "*.bash,*.bashrc,*.csh,*.cshrc,*.env,*.ksh,*.kshrc,*.sh,*.tcsh,*.zsh,.bash_login,.bash_logout,.bash_profile,.bashrc,.cshrc,.env,.kshrc,.login,.logout,.profile,.tcshrc,.zlogin,.zlogout,.zprofile,.zshenv,.zshrc,bash_login,bash_logout,bash_profile,bashrc,profile,zlogin,zlogout,zprofile,zshenv,zshrc"),
    ("sql", "*.psql,*.sql"),
    ("svelte", "*.svelte,*.svelte.ts"),
    ("svg", "*.svg"),
    ("swift", "*.swift"),
    ("tex", "*.bib,*.cls,*.dtx,*.ins,*.ltx,*.sty,*.tex"),
    ("toml", "*.toml,Cargo.lock"),
    ("ts", "*.cts,*.mts,*.ts,*.tsx"),
    ("txt", "*.txt"),
    ("vue", "*.vue"),
    ("xml", "*.dtd,*.rng,*.sch,*.xhtml,*.xjb,*.xml,*.xml.dist,*.xsd,*.xsl,*.xslt"),
    ("yaml", "*.yaml,*.yml"),
    ("zig", "*.zig"),
];

/// `rg -t`/`-T` selections; the last matching selection decides. A type
/// selected again replaces its earlier selection (which could never decide
/// first), so at most one compiled glob set per built-in type is kept.
#[derive(Default)]
pub(crate) struct TypeFilter {
    selections: Vec<(&'static str, Vec<Glob>, bool)>,
    has_positive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TypeMatch {
    None,
    Ignore,
    Whitelist,
}

impl TypeFilter {
    fn select(&mut self, name: &str, negated: bool) -> Result<(), AccelFallback> {
        let Some(&(name, globs)) = TYPES.iter().find(|(n, _)| *n == name) else { return Err(fb("unknown rg file type")) };
        self.has_positive |= !negated;
        if let Some(pos) = self.selections.iter().position(|(n, _, _)| *n == name) {
            let (_, compiled, _) = self.selections.remove(pos);
            self.selections.push((name, compiled, negated));
            return Ok(());
        }
        let opts = GlobOpts { path_sep_aware: true, ascii_ci: false, utf8: true };
        let mut compiled = Vec::new();
        for g in globs.split(',') {
            compiled.push(compile_glob(g, opts)?);
        }
        self.selections.push((name, compiled, negated));
        Ok(())
    }

    /// Resumable: `None` once `fuel` ran out (call again with the same `st`
    /// and untouched `scratch`).
    pub fn matched_step(&self, name: &str, is_dir: bool, st: &mut TypeScan, scratch: &mut GlobScratch, fuel: &mut u64) -> Option<TypeMatch> {
        if is_dir || self.selections.is_empty() {
            return Some(TypeMatch::None);
        }
        loop {
            let at = self.selections.len().checked_sub(st.selection + 1).and_then(|i| self.selections.get(i));
            let Some((_, globs, negated)) = at else {
                *st = TypeScan::default();
                return Some(if self.has_positive { TypeMatch::Ignore } else { TypeMatch::None });
            };
            let Some(glob) = globs.get(st.glob) else {
                st.selection += 1;
                st.glob = 0;
                continue;
            };
            if glob.match_step(name, &mut st.run, scratch, fuel)? {
                *st = TypeScan::default();
                return Some(if *negated { TypeMatch::Ignore } else { TypeMatch::Whitelist });
            }
            st.glob += 1;
            if *fuel == 0 {
                return None;
            }
        }
    }
}

/// Where a resumable [`TypeFilter::matched_step`] stands.
#[derive(Default)]
pub(crate) struct TypeScan {
    selection: usize,
    glob: usize,
    run: GlobRun,
}

fn number(value: &str) -> Result<u64, AccelFallback> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(fb("invalid numeric flag value"));
    }
    let mut n: u64 = 0;
    for b in value.bytes() {
        n = n.checked_mul(10).and_then(|n| n.checked_add((b - b'0') as u64)).ok_or(fb("invalid numeric flag value"))?;
    }
    Ok(n)
}

fn context(value: &str) -> Result<usize, AccelFallback> {
    let n = number(value)?;
    if n > MAX_CONTEXT_LINES as u64 {
        return Err(fb("context exceeds MAX_CONTEXT_LINES"));
    }
    Ok(n as usize)
}

/// Raw flag state shared by both tools.
#[derive(Default)]
struct Flags {
    patterns: Vec<String>,
    pattern_given: bool,
    positionals: Vec<String>,
    case: Option<CaseMode>,
    syntax: Option<RegexSyntax>,
    word: bool,
    line: bool,
    invert: bool,
    files_with: bool,
    files_without: bool,
    count: bool,
    only: bool,
    quiet: bool,
    files: bool,
    line_number: Option<bool>,
    with_filename: Option<bool>,
    max_count: Option<u64>,
    after: Option<usize>,
    before: Option<usize>,
    both: Option<usize>,
    globs: Vec<String>,
    types: Vec<(String, bool)>,
    hidden: bool,
    no_ignore: bool,
    max_depth: Option<usize>,
    color: Option<String>,
    no_heading: bool,
    null: bool,
    recursive: bool,
    skip_binary: bool,
    include: Vec<(String, bool)>,
    exclude_dir: Vec<String>,
}

/// Whether a flag takes a value (short letter or long name).
fn rg_short_takes_value(c: char) -> bool {
    matches!(c, 'm' | 'A' | 'B' | 'C' | 'g' | 't' | 'T' | 'e')
}

fn grep_short_takes_value(c: char) -> bool {
    matches!(c, 'm' | 'A' | 'B' | 'C' | 'e')
}

impl Flags {
    /// GNU grep refuses two different matchers (`-E -F`); repeating one is fine.
    fn matcher(&mut self, syntax: RegexSyntax) -> Result<(), AccelFallback> {
        if self.syntax.is_some_and(|p| p != syntax) {
            return Err(fb("conflicting matchers"));
        }
        self.syntax = Some(syntax);
        Ok(())
    }

    fn short(&mut self, rg: bool, c: char) -> Result<(), AccelFallback> {
        match (c, rg) {
            ('n', _) => self.line_number = Some(true),
            ('N', true) => self.line_number = Some(false),
            ('i', _) => self.case = Some(CaseMode::Insensitive),
            ('s', true) => self.case = Some(CaseMode::Sensitive),
            ('S', true) => self.case = Some(CaseMode::Smart),
            ('F', _) => self.matcher(RegexSyntax::Fixed)?,
            ('E', false) => self.matcher(RegexSyntax::Extended)?,
            ('G', false) => self.matcher(RegexSyntax::Basic)?,
            // ripgrep 15.2: `-w` and `-x` override each other, the last one wins;
            // GNU grep ignores `-w` under `-x` (both kept, `-x` decides).
            ('w', true) => (self.word, self.line) = (true, false),
            ('x', true) => (self.line, self.word) = (true, false),
            ('w', false) => self.word = true,
            ('x', false) => self.line = true,
            ('v', _) => self.invert = true,
            ('l', _) => self.files_with = true,
            ('L', false) => self.files_without = true,
            ('c', _) => self.count = true,
            ('o', _) => self.only = true,
            ('q', false) => self.quiet = true,
            ('H', _) => self.with_filename = Some(true),
            ('h', false) | ('I', true) => self.with_filename = Some(false),
            ('h', true) => return Err(fb("rg -h prints help")),
            ('0', true) => self.null = true,
            ('.', true) => self.hidden = true,
            ('r', false) => self.recursive = true,
            ('I', false) => self.skip_binary = true,
            ('L', true) => return Err(fb("rg -L/--follow")),
            ('R', false) => return Err(fb("grep -R follows symlinks")),
            ('P', _) => return Err(fb("-P/--pcre2")),
            ('U', _) => return Err(fb("-U/--multiline")),
            ('z', _) => return Err(fb("-z/--search-zip")),
            ('V', _) => return Err(fb("--version")),
            _ => return Err(fb("unsupported flag")),
        }
        Ok(())
    }

    fn value(&mut self, rg: bool, name: &str, value: &str) -> Result<(), AccelFallback> {
        match name {
            "m" | "max-count" => self.max_count = Some(number(value)?),
            "A" | "after-context" => self.after = Some(context(value)?),
            "B" | "before-context" => self.before = Some(context(value)?),
            "C" | "context" => self.both = Some(context(value)?),
            "e" | "regexp" => {
                self.patterns.push(String::from(value));
                self.pattern_given = true;
            }
            "g" | "glob" if rg => self.globs.push(String::from(value)),
            "t" | "type" if rg => self.types.push((String::from(value), false)),
            "T" | "type-not" if rg => self.types.push((String::from(value), true)),
            "max-depth" if rg => self.max_depth = Some(usize::try_from(number(value)?).unwrap_or(usize::MAX)),
            // ripgrep 15.2 has no `--colour` spelling.
            "color" if rg => self.color = Some(String::from(value)),
            "include" if !rg => self.include.push((String::from(value), true)),
            "exclude" if !rg => self.include.push((String::from(value), false)),
            "exclude-dir" if !rg => self.exclude_dir.push(String::from(value)),
            _ => return Err(fb("unsupported flag")),
        }
        Ok(())
    }

    fn long(&mut self, rg: bool, name: &str) -> Result<(), AccelFallback> {
        let short = match (name, rg) {
            ("line-number", _) => 'n',
            ("no-line-number", true) => 'N',
            ("ignore-case", _) => 'i',
            ("case-sensitive", true) => 's',
            ("smart-case", true) => 'S',
            ("fixed-strings", _) => 'F',
            ("extended-regexp", false) => 'E',
            ("basic-regexp", false) => 'G',
            ("word-regexp", _) => 'w',
            ("line-regexp", _) => 'x',
            ("invert-match", _) => 'v',
            ("files-with-matches", _) => 'l',
            ("files-without-match", false) => 'L',
            ("count", _) => 'c',
            ("only-matching", _) => 'o',
            ("quiet", false) | ("silent", false) => 'q',
            ("with-filename", _) => 'H',
            ("no-filename", _) => {
                self.with_filename = Some(false);
                return Ok(());
            }
            ("null", true) => '0',
            ("hidden", true) => '.',
            ("recursive", false) => 'r',
            ("no-ignore", true) => {
                self.no_ignore = true;
                return Ok(());
            }
            ("files", true) => {
                self.files = true;
                return Ok(());
            }
            ("no-heading", true) => {
                self.no_heading = true;
                return Ok(());
            }
            ("color", false) | ("colour", false) => {
                self.color = Some(String::from("auto"));
                return Ok(());
            }
            ("follow", true) => return Err(fb("rg -L/--follow")),
            ("dereference-recursive", false) => return Err(fb("grep -R follows symlinks")),
            ("version", _) => return Err(fb("--version")),
            ("help", _) => return Err(fb("--help")),
            _ => return Err(fb("unsupported flag")),
        };
        self.short(rg, short)
    }
}

fn long_takes_value(rg: bool, name: &str) -> bool {
    let common = matches!(name, "max-count" | "after-context" | "before-context" | "context" | "regexp");
    let tool = if rg {
        matches!(name, "glob" | "type" | "type-not" | "max-depth" | "color")
    } else {
        matches!(name, "include" | "exclude" | "exclude-dir")
    };
    common || tool
}

fn parse_flags(req: &AccelRequest, rg: bool) -> Result<Flags, AccelFallback> {
    let mut f = Flags::default();
    let args = &req.args;
    let mut i = 0;
    let mut flags_done = false;
    while let Some(arg) = args.get(i) {
        i += 1;
        if flags_done || !arg.starts_with('-') || arg == "-" {
            if arg == "-" {
                return Err(fb("stdin operand"));
            }
            f.positionals.push(arg.clone());
            continue;
        }
        if arg == "--" {
            flags_done = true;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            if long_takes_value(rg, name) {
                let value = match inline {
                    Some(v) => v,
                    None => {
                        let v = args.get(i).ok_or(fb("flag missing its value"))?;
                        i += 1;
                        v.as_str()
                    }
                };
                f.value(rg, name, value)?;
            } else if (name == "color" || name == "colour") && !rg {
                match inline {
                    Some(v) => f.color = Some(String::from(v)),
                    None => f.long(rg, name)?,
                }
            } else {
                if inline.is_some() {
                    return Err(fb("unexpected flag value"));
                }
                f.long(rg, name)?;
            }
            continue;
        }
        for (at, c) in arg.char_indices().skip(1) {
            let takes = if rg { rg_short_takes_value(c) } else { grep_short_takes_value(c) };
            if takes {
                let rest = arg.get(at + c.len_utf8()..).unwrap_or("");
                let value = if rest.is_empty() {
                    let v = args.get(i).ok_or(fb("flag missing its value"))?;
                    i += 1;
                    v.as_str()
                } else {
                    rest
                };
                let mut buf = [0u8; 4];
                f.value(rg, c.encode_utf8(&mut buf), value)?;
                break;
            }
            f.short(rg, c)?;
        }
    }
    Ok(f)
}

/// Parses and validates a `rg` or `grep` request.
pub(crate) fn parse(req: &AccelRequest) -> Result<SearchConfig, AccelFallback> {
    let rg = req.tool == AccelTool::Ripgrep;
    let mut f = parse_flags(req, rg)?;
    if !rg && !f.recursive {
        return Err(fb("grep requires -r/--recursive"));
    }
    if rg && req.has_external_ignore_cfg {
        return Err(fb("ripgrep config or global git ignore present"));
    }
    if f.files && rg {
        if f.pattern_given {
            return Err(fb("rg --files with a pattern"));
        }
    } else if !f.pattern_given {
        if f.positionals.is_empty() {
            return Err(fb("no pattern"));
        }
        let p = f.positionals.remove(0);
        f.patterns.push(p);
    }
    let paths = core::mem::take(&mut f.positionals);
    check_targets(&paths, &req.targets)?;
    if f.patterns.iter().any(|p| p.contains('\n')) {
        return Err(fb("newline in pattern"));
    }
    // Bound the work before compiling anything.
    if f.patterns.len() > MAX_NFA_INSTS {
        return Err(fb("pattern count exceeds MAX_NFA_INSTS"));
    }
    if f.include.len() + f.exclude_dir.len() + f.globs.len() + f.types.len() > MAX_IGNORE_RULES {
        return Err(fb("glob rules exceed MAX_IGNORE_RULES"));
    }

    // Output mode and conflicting combinations.
    let summary = [f.files_with, f.files_without, f.count, f.files].iter().filter(|&&b| b).count();
    if summary > 1 && !f.quiet {
        return Err(fb("conflicting output modes"));
    }
    let mode = if f.quiet {
        OutMode::Quiet
    } else if f.files {
        OutMode::ListFiles
    } else if f.files_with {
        OutMode::FilesWith
    } else if f.files_without {
        OutMode::FilesWithout
    } else if f.count {
        OutMode::Count
    } else if f.only {
        OutMode::Only
    } else {
        OutMode::Lines
    };
    let after = f.after.or(f.both).unwrap_or(0);
    let before = f.before.or(f.both).unwrap_or(0);
    let context_given = f.after.is_some() || f.before.is_some() || f.both.is_some();
    if context_given && mode == OutMode::Only {
        return Err(fb("-o with context lines"));
    }
    if f.count && f.only && f.invert {
        return Err(fb("-c -o -v"));
    }
    if f.max_count == Some(0) && !matches!(mode, OutMode::Lines | OutMode::Only) {
        return Err(fb("-m 0 outside line output"));
    }

    // Color, headings and terminals.
    let color = f.color.clone().unwrap_or_else(|| String::from(if rg { "auto" } else { "never" }));
    if !matches!(color.as_str(), "never" | "auto" | "always" | "ansi") || (!rg && color == "ansi") {
        return Err(fb("invalid --color value"));
    }
    if color == "always" || color == "ansi" {
        return Err(fb("--color=always"));
    }
    if req.stdout_is_tty && color != "never" {
        return Err(fb("colored terminal output"));
    }
    if rg && req.stdout_is_tty && matches!(mode, OutMode::Lines | OutMode::Only) && !f.no_heading {
        return Err(fb("rg headings on a terminal"));
    }
    if rg && req.stdin_is_pipe_or_file && paths.is_empty() && mode != OutMode::ListFiles {
        return Err(fb("rg would search stdin"));
    }

    let dialect = if rg {
        Dialect::Rust
    } else if matches!(req.locale.as_str(), "" | "C" | "POSIX") {
        Dialect::GnuC
    } else {
        Dialect::GnuUtf8
    };
    let regex = if mode == OutMode::ListFiles {
        None
    } else {
        let syntax = f.syntax.unwrap_or(if rg { RegexSyntax::Extended } else { RegexSyntax::Basic });
        let cfg = RegexConfig { syntax, dialect, case: f.case.unwrap_or(CaseMode::Sensitive), word: f.word, line: f.line };
        Some(Regex::new(&f.patterns, &cfg)?)
    };

    let mut overrides = Overrides::default();
    for g in f.globs.iter() {
        overrides.add(g)?;
    }
    // ripgrep finds parent ignore files lexically; a `..` operand would need its lexical parents.
    if rg && !f.no_ignore && paths.iter().any(|p| p.split('/').any(|c| c == "..")) {
        return Err(fb("rg parent ignore files of a `..` operand"));
    }
    if overrides.any_anchored() && paths.iter().any(|p| p.starts_with('/') || p.split('/').any(|c| c == "..")) {
        return Err(fb("anchored -g glob with an absolute or parent path"));
    }
    let mut types = TypeFilter::default();
    for (name, negated) in f.types.iter() {
        types.select(name, *negated)?;
    }
    let glob_opts = GlobOpts { path_sep_aware: false, ascii_ci: false, utf8: dialect.utf8() };
    let mut include = Vec::new();
    for (g, inc) in f.include.iter() {
        include.push((compile_glob(g, glob_opts)?, *inc));
    }
    let mut exclude_dir = Vec::new();
    for g in f.exclude_dir.iter() {
        exclude_dir.push(compile_glob(g, glob_opts)?);
    }
    Ok(SearchConfig {
        rg,
        mode,
        count_only: rg && f.count && f.only,
        regex,
        invert: f.invert,
        line_number: f.line_number.unwrap_or(rg && req.stdout_is_tty),
        with_filename: f.with_filename,
        max_count: f.max_count,
        before: if matches!(mode, OutMode::Lines) { before } else { 0 },
        after: if matches!(mode, OutMode::Lines) { after } else { 0 },
        context_set: !rg && context_given && matches!(mode, OutMode::Lines),
        null: f.null,
        hidden: f.hidden,
        no_ignore: f.no_ignore,
        max_depth: f.max_depth,
        overrides,
        types,
        include,
        exclude_dir,
        skip_binary: f.skip_binary,
        dialect,
    })
}
