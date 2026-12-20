use crate::*;
use crate::{bind::{Bound, fs_error}, filter::Filter, walk::Walk};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::num::NonZeroUsize;

#[derive(Default, Clone)]
pub struct CancelToken(Arc<CancelState>);

#[derive(Default)]
struct CancelState {
    cancelled: AtomicBool,
    active: Mutex<Option<Arc<dyn SplashFrontEnd>>>,
}

impl CancelToken {
    pub fn new() -> Self { Self::default() }
    pub fn flag(&self) -> &AtomicBool { &self.0.cancelled }
    pub fn cancelled(&self) -> bool { self.flag().load(Ordering::Acquire) }

    pub fn cancel(&self) {
        self.flag().store(true, Ordering::Release);
        if let Some(engine) = self.0.active.lock().unwrap().as_ref() { engine.interrupt(); }
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        if self.cancelled() { Err("interrupted".into()) } else { Ok(()) }
    }

    pub(crate) fn scoped<T>(&self, engine: &Option<Arc<dyn SplashFrontEnd>>, run: impl FnOnce() -> T) -> T {
        if engine.is_none() { return run(); }
        *self.0.active.lock().unwrap() = engine.clone();
        let value = run();
        self.0.active.lock().unwrap().take();
        value
    }
}

/// A pull edge grants one page at a time. No worker waits for another worker
/// to drain a queue. The page returns its credit before the next read.
#[derive(Clone, Copy, Debug)]
pub struct Credit {
    pub bytes: NonZeroUsize,
}

impl Default for Credit {
    fn default() -> Self { Self { bytes: NonZeroUsize::new(64 * 1024).unwrap() } }
}

#[derive(Clone, Debug, Default)]
pub struct StreamStats {
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub source_pages: u64,
    pub peak_slots: usize,
    pub peak_frame_bytes: usize,
    pub peak_batch_rows: usize,
    pub enough: bool,
}

enum Sink {
    Write(Box<dyn Write + Send>),
    Replace(Box<dyn ReplaceWriter>),
}

impl Sink {
    fn open(fs: &dyn FsProvider, mode: RedirectMode, path: &PathRef) -> Result<Self, String> {
        fs.validate(path, true).map_err(fs_error)?;
        Ok(match mode {
            RedirectMode::Read => return Err("invalid output mode".into()),
            RedirectMode::Exclusive => Self::Write(fs.open_write_exclusive(&path.path).map_err(fs_error)?),
            RedirectMode::Append => Self::Write(fs.open_append(&path.path).map_err(fs_error)?),
            RedirectMode::Replace => Self::Replace(fs.open_replace(&path.path).map_err(fs_error)?),
        })
    }

    fn send(&mut self, data: &[u8]) -> Result<(), String> {
        match self {
            Self::Write(w) => w.write_all(data),
            Self::Replace(w) => w.write_all(data),
        }.map_err(|e| e.to_string())
    }

    fn finish(self) -> Result<(), String> {
        match self {
            Self::Write(mut w) => w.flush().map_err(|e| e.to_string()),
            Self::Replace(w) => w.commit().map_err(fs_error),
        }
    }
}

enum Source {
    Pending(Box<Bound>),
    Pages(std::vec::IntoIter<MshValue>),
    Entries(Walk),
    Files {
        paths: std::vec::IntoIter<PathRef>,
        search: Option<Walk>,
        current: Option<(PathRef, Box<dyn Read + Send>)>,
    },
}

// A producer may yield a large result (e.g. tail, a replay or an encoder).
// Hold its unread suffix on that edge. Always drain the downstream edge first.
struct Remainder {
    edge: usize,
    offset: usize,
    page: MshValue,
}

pub(crate) struct Job {
    pub block: Block,
    pub cancel: CancelToken,
    fs: Arc<dyn FsProvider>,
    credit: Credit,
    splash: Option<Arc<dyn SplashFrontEnd>>,
    source: Source,
    remainders: Vec<Remainder>,
    flushing: Option<usize>,
    filters: Vec<(usize, Filter)>,
    out: Option<Sink>,
    errors: Vec<Option<Sink>>,
    at: usize,
}

impl Job {
    pub fn new(run: RunId, cancel: CancelToken, s: &Session) -> Self {
        Self {
            block: Block::new(run), cancel, fs: s.fs.clone(), credit: s.credit,
            splash: s.splash.clone(), source: Source::Pages(Vec::new().into_iter()),
            filters: Vec::new(), out: None, errors: Vec::new(), at: 0,
            remainders: Vec::new(), flushing: None,
        }
    }

    pub fn start(&mut self, s: &mut Session, mut commands: Vec<Bound>, background: bool) -> Result<(), String> {
        let run = self.block.run;
        let mut input = None;
        let mut files = Vec::new();
        let mut writes: Vec<&PathRef> = Vec::new();
        for cmd in &commands {
            files.extend(cmd.paths.iter());
            for (port, _, path) in &cmd.redirects {
                if *port == Port::In {
                    input = Some(path.clone());
                    files.push(path);
                } else { writes.push(path); }
            }
        }
        for (i, writer) in writes.iter().enumerate() {
            if files.iter().chain(&writes[..i]).any(|p| self.fs.same_file(&writer.path, &p.path)) {
                return Err("redirect aliases an input or another writer".into());
            }
        }
        for cmd in &commands {
            let mut err = None;
            for (port, mode, path) in &cmd.redirects {
                match port {
                    Port::In => {}
                    Port::Out => self.out = Some(Sink::open(self.fs.as_ref(), *mode, path)?),
                    Port::Err => err = Some(Sink::open(self.fs.as_ref(), *mode, path)?),
                }
            }
            self.errors.push(err);
            match cmd.name() {
                "ls" if cmd.flag("--grid") => self.block.view = View::Grid,
                "ls" if cmd.flag("-l") => self.block.view = View::Long,
                "tree" => self.block.view = View::Tree,
                "grid" => self.block.view = View::Grid,
                "table" => self.block.view = View::Table,
                _ => {}
            }
        }
        let writers = writes.into_iter().cloned().collect();
        let first = &mut commands[0];
        let name = first.name();
        let mut skip = 1;
        let immediate = if let Some(path) = input {
            skip = 0;
            Some(Source::Files { paths: vec![path].into_iter(), current: None, search: None })
        } else if let Some(pages) = first.replay.take() {
            Some(Source::Pages(pages.into_iter()))
        } else if matches!(name, "ls" | "find" | "tree" | "stat") {
            let pattern = first.args.first().map(MshValue::scalar_text).transpose()?;
            Some(Source::Entries(Walk::new(self.fs.clone(), &first.stage, std::mem::take(&mut first.paths),
                &s.cwd, pattern, run)?))
        } else if matches!(name, "cat" | "head" | "tail" | "wc" | "grep" | "rg" | "img") {
            skip = 0;
            let search = if matches!(name, "grep" | "rg") {
                let mut walk = Walk::new(self.fs.clone(), &first.stage, std::mem::take(&mut first.paths), &s.cwd, None, run)?;
                walk.exclude(writers);
                Some(walk)
            } else { None };
            Some(Source::Files { paths: first.paths.clone().into_iter(), search, current: None })
        } else { None };
        let mut iter = commands.into_iter();
        let source = if skip == 1 { iter.next() } else { None };
        for (i, cmd) in iter.enumerate() {
            self.at = i + skip;
            let filter = Filter::new(cmd, run, &s.env)?;
            if filter.enough() {
                self.flushing = Some(i + 1);
                self.block.stats.enough = true;
            }
            self.filters.push((self.at, filter));
        }
        self.at = 0;
        self.cancel.check()?;
        self.source = if let Some(source) = immediate { source } else {
            let cmd = source.unwrap();
            if background && (matches!(cmd.stage.spec.effect, Effect::Network | Effect::Write | Effect::Process | Effect::Trash)
                || cmd.name() == "diff") {
                Source::Pending(Box::new(cmd))
            } else {
                let v = s.execute(cmd, &self.cancel, &mut self.block)?;
                Source::Pages(vec![v].into_iter())
            }
        };
        Ok(())
    }

    fn pull(&mut self) -> Result<Option<(MshValue, Option<PathRef>)>, String> {
        self.at = 0;
        match &mut self.source {
            Source::Pending(_) => unreachable!(),
            Source::Pages(pages) => Ok(pages.next().map(|v| (v, None))),
            Source::Entries(walk) => Ok(walk.next_batch(self.cancel.flag())?.map(|v| (v, None))),
            Source::Files { paths, current, search } => loop {
                self.cancel.check()?;
                if current.is_none() {
                    let path = match search {
                        Some(walk) => walk.next_file(self.cancel.flag())?,
                        None => paths.next(),
                    };
                    let Some(path) = path else {
                        if self.block.stats.source_pages == 0 && search.is_none() {
                            return Ok(Some((MshValue::Bytes(Arc::from([])), None)));
                        }
                        return Ok(None);
                    };
                    self.fs.validate(&path, false).map_err(fs_error)?;
                    let file = self.fs.open_read(&path.path).map_err(fs_error)?;
                    *current = Some((path, file));
                }
                let (path, file) = current.as_mut().unwrap();
                let mut buf = vec![0; self.credit.bytes.get()];
                let n = file.read(&mut buf).map_err(|e| e.to_string())?;
                self.cancel.check()?;
                let origin = search.is_some().then(|| path.clone());
                if n == 0 {
                    *current = None;
                    if origin.is_none() { continue; }
                }
                buf.truncate(n);
                self.block.stats.bytes_read += n as u64;
                return Ok(Some((MshValue::Bytes(buf.into()), origin)));
            },
        }
    }

    fn emit(&mut self, v: MshValue) -> Result<(), String> {
        if let Some(sink) = &mut self.out {
            self.at = self.errors.len() - 1;
            let data;
            let bytes = match &v {
                MshValue::Bytes(b) => b.as_ref(),
                MshValue::Text(s) => s.as_bytes(),
                MshValue::Unit => &[],
                MshValue::Table(t) if t.columns == crate::walk::COLUMNS && self.block.view != View::Long => {
                    let idx = t.column("name")?;
                    let mut lines = String::new();
                    for row in &t.rows {
                        let name = row.values[idx].scalar_text()?;
                        for c in name.chars() {
                            if c.is_control() || c == '\\' { lines.extend(c.escape_default()); }
                            else { lines.push(c); }
                        }
                        lines.push('\n');
                    }
                    data = lines.into_bytes();
                    data.as_slice()
                }
                MshValue::Table(t) if self.block.stats.bytes_written != 0 => {
                    let mut lines = String::new();
                    for row in &t.rows { formats::write_row(&mut lines, row, '\t')?; }
                    data = lines.into_bytes();
                    data.as_slice()
                }
                _ => {
                    data = formats::to("text", &v)?;
                    data.as_slice()
                }
            };
            for chunk in bytes.chunks(self.credit.bytes.get()) {
                self.cancel.check()?;
                sink.send(chunk)?;
                self.block.stats.bytes_written += chunk.len() as u64;
            }
        } else if v != MshValue::Unit {
            self.block.pages.push(v);
        }
        Ok(())
    }

    fn grant(&mut self, edge: usize, page: MshValue, offset: usize) -> MshValue {
        let stats = &mut self.block.stats;
        stats.peak_slots = 1;
        let (end, len, chunk) = match &page {
            MshValue::Bytes(data) => {
                let end = data.len().min(offset.saturating_add(self.credit.bytes.get()));
                stats.peak_frame_bytes = stats.peak_frame_bytes.max(end - offset);
                if offset == 0 && end == data.len() { return page; }
                (end, data.len(), MshValue::Bytes(Arc::from(&data[offset..end])))
            }
            MshValue::Table(t) => {
                let end = t.rows.len().min(offset + crate::walk::PAGE_ROWS);
                stats.peak_batch_rows = stats.peak_batch_rows.max(end - offset);
                if offset == 0 && end == t.rows.len() { return page; }
                let batch = TableBatch { columns: t.columns.clone(), rows: t.rows[offset..end].to_vec() };
                (end, t.rows.len(), MshValue::Table(Arc::new(batch)))
            }
            _ => return page,
        };
        if end < len { self.remainders.push(Remainder { edge, offset: end, page }); }
        chunk
    }

    fn feed(&mut self, start: usize, mut page: Option<MshValue>, origin: Option<&PathRef>) -> Result<(), String> {
        for i in start..self.filters.len() {
            let (at, filter) = &mut self.filters[i];
            self.at = *at;
            self.cancel.check()?;
            let next = filter.feed(page, if i == 0 { origin } else { None }, self.splash.as_deref(), &self.cancel)?;
            if filter.enough() {
                self.block.stats.enough = true;
                self.flushing = Some(i + 1);
                self.remainders.clear();
            }
            let Some(next) = next else { return Ok(()) };
            page = Some(self.grant(i + 1, next, 0));
        }
        if let Some(v) = page { self.emit(v)?; }
        Ok(())
    }

    fn cycle(&mut self, session: &mut Session) -> Result<bool, String> {
        self.cancel.check()?;
        if matches!(self.source, Source::Pending(_)) {
            let empty = Source::Pages(Vec::new().into_iter());
            if let Source::Pending(cmd) = std::mem::replace(&mut self.source, empty) {
                for p in &cmd.paths { self.fs.validate(p, false).map_err(fs_error)?; }
                let v = session.execute(*cmd, &self.cancel, &mut self.block)?;
                self.source = Source::Pages(vec![v].into_iter());
            }
        }
        if let Some(Remainder { edge, offset, page }) = self.remainders.pop() {
            let chunk = self.grant(edge, page, offset);
            self.feed(edge, Some(chunk), None)?;
            return Ok(true);
        }
        if self.flushing.is_none() {
            if let Some((page, origin)) = self.pull()? {
                self.block.stats.source_pages += 1;
                let page = self.grant(0, page, 0);
                self.feed(0, Some(page), origin.as_ref())?;
                return Ok(true);
            }
            self.flushing = Some(0);
        }
        // A stage's final frame also observes credit. Do not send EOF to its
        // consumer until that frame's last chunk has been consumed.
        while let Some(i) = self.flushing.filter(|&i| i < self.filters.len()) {
            self.flushing = Some(i + 1);
            self.feed(i, None, None)?;
            if self.filters[i].1.no_match() {
                self.block.status = 1;
                self.block.no_match = true;
            }
            if !self.remainders.is_empty() { return Ok(true); }
        }
        self.cancel.check()?;
        for sink in &mut self.errors {
            if let Some(w) = sink.take() { w.finish()?; }
        }
        if let Some(sink) = self.out.take() { sink.finish()?; }
        self.block.sealed = true;
        Ok(false)
    }

    pub fn step(&mut self, session: &mut Session) -> bool {
        let token = self.cancel.clone();
        let engine = self.splash.clone();
        match token.scoped(&engine, || self.cycle(session)) {
            Ok(more) => more,
            Err(e) => { self.fail(e); false }
        }
    }

    pub fn fail(&mut self, msg: String) {
        self.block.no_match = false;
        self.block.status = if self.cancel.cancelled() { 130 } else { 1 };
        self.block.sealed = true;
        let mut error = format!("{msg}\n");
        if let Some(Some(sink)) = self.errors.get_mut(self.at) {
            match sink.send(error.as_bytes()) {
                Ok(()) => error.clear(),
                Err(e) => error.push_str(&e),
            }
        }
        for w in self.errors.iter_mut().filter_map(Option::take) {
            if let Err(e) = w.finish() { error.push_str(&e); }
        }
        self.block.err = error;
    }
}
