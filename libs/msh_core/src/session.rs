use crate::*;
use crate::{store::{redacted, sensitive}, stream::Job};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};

/// Single-owner session. Submit on a worker and schedule background advances
/// when it has capacity. Nothing changes the process cwd or environment.
pub struct Session {
    pub(crate) fs: Arc<dyn FsProvider>,
    pub(crate) splash: Option<Arc<dyn SplashFrontEnd>>,
    pub(crate) env: SplashEvalCtx,
    pub(crate) names: BTreeMap<String, u64>,
    pub(crate) undo: Vec<String>,
    pub(crate) home: PathBuf,
    pub(crate) cwd: PathBuf,
    pub(crate) previous: Option<PathBuf>,
    pub(crate) last: Option<u64>,
    pub(crate) status: i32,
    pub(crate) jobs: BTreeMap<u64, Job>,
    pub(crate) history: Vec<HistoryEntry>,
    pub store: BlockStore,
    pub credit: Credit,
    id: u64,
    next: u64,
}

impl Session {
    pub fn new(fs: Arc<dyn FsProvider>, cwd: impl Into<PathBuf>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let cwd = cwd.into();
        let mut s = Self {
            fs, splash: None, env: SplashEvalCtx::default(), names: BTreeMap::new(),
            undo: Vec::new(), home: cwd.clone(), cwd, previous: None, last: None,
            status: 0, jobs: BTreeMap::new(), history: Vec::new(), store: BlockStore::default(),
            credit: Credit::default(), id: NEXT.fetch_add(1, Ordering::Relaxed), next: 1,
        };
        s.set_home(s.cwd.clone());
        s
    }

    pub fn with_splash(mut self, engine: Arc<dyn SplashFrontEnd>) -> Self {
        self.splash = Some(engine);
        self
    }

    pub fn set_home(&mut self, home: impl Into<PathBuf>) {
        self.home = home.into();
        self.env.vars.remove("HOME");
        if let Ok(p) = self.fs.path_ref(&self.home) {
            self.env.vars.insert("HOME".into(), MshValue::Path(p));
        }
    }

    pub fn cwd(&self) -> &Path { &self.cwd }
    pub fn history(&self) -> &[HistoryEntry] { &self.history }
    pub fn pending(&self, id: u64) -> bool { self.jobs.contains_key(&id) }
    pub fn job_ids(&self) -> impl Iterator<Item = u64> + '_ { self.jobs.keys().copied() }

    pub(crate) fn engine(&self) -> Result<&dyn SplashFrontEnd, String> {
        self.splash.as_deref().ok_or_else(|| "Splash adapter required".into())
    }

    pub fn block(&self, id: u64) -> Result<Arc<Block>, String> {
        if let Some(job) = self.jobs.get(&id) { return Ok(Arc::new(job.block.clone())); }
        self.store.get(id).cloned().ok_or_else(|| format!("unknown or expired block {id}"))
    }

    /// Drive one demand cycle. A false result means this job is no longer runnable.
    pub fn advance(&mut self, id: u64) -> bool {
        let Some(mut job) = self.jobs.remove(&id) else { return false };
        if job.step(self) {
            self.jobs.insert(id, job);
            return true;
        }
        self.store.blocks.insert(id, Arc::new(job.block));
        false
    }

    pub fn run(&mut self, src: &str) -> Result<Arc<Block>, ParseDiag> {
        self.submit(src, &CancelToken::new())?.pop()
            .ok_or_else(|| ParseDiag::new(Span::default(), "empty submission"))
    }

    /// Static rejection is an Err. Runtime errors are recorded on the corresponding block.
    pub fn submit(&mut self, src: &str, cancel: &CancelToken) -> Result<Vec<Arc<Block>>, ParseDiag> {
        let parsed = parse(src, self.splash.as_deref())?;
        let mut results = Vec::new();
        if let Some(prog) = parsed.program {
            let run = self.allocate();
            let mut b = Block::new(run);
            let result = cancel.scoped(&self.splash, || {
                cancel.check()?;
                self.engine()?.eval_program(prog, &self.env, cancel.flag()).map_err(|e| e.0)
            });
            match result {
                Ok(value) => b.pages.push(value),
                Err(e) => { b.status = if cancel.cancelled() { 130 } else { 1 }; b.err = e; }
            }
            self.record(run, src, Vec::new());
            results.push(self.seal(b, None));
        }
        for pipeline in parsed.pipelines {
            if cancel.cancelled() && !results.is_empty() { break; }
            if (pipeline.condition == Condition::Success && self.status != 0) ||
                (pipeline.condition == Condition::Failure && self.status == 0) { continue; }
            let run = self.allocate();
            let mut block = Block::new(run);
            let mut resolved = Vec::new();
            let source = &src[pipeline.span.start..pipeline.span.end];
            let secret = pipeline.stages.iter().any(|s| s.args.iter().any(|w| {
                w.literal().is_some_and(|s| sensitive(&s))
            }));
            let binding = pipeline.binding.clone();
            let mut job = Job::new(run, cancel.clone(), self);
            let result = cancel.scoped(&self.splash.clone(), || {
                cancel.check()?;
                if pipeline.explain {
                    block.pages.push(MshValue::text(pipeline.explain()));
                    return Ok(false);
                }
                let commands = pipeline.stages.into_iter()
                    .map(|s| self.bind(s, cancel, &mut resolved)).collect::<Result<Vec<_>, _>>()?;
                job.start(self, commands, parsed.background)?;
                Ok(true)
            });
            self.record(run, if secret { "[redacted]" } else { source }, resolved);
            match result {
                Ok(true) if parsed.background => {
                    results.push(Arc::new(job.block.clone()));
                    self.jobs.insert(run.block.serial, job);
                    continue;
                }
                Ok(true) => {
                    while job.step(self) {}
                    block = job.block;
                }
                Ok(false) => {}
                Err(e) => {
                    job.fail(e);
                    block = job.block;
                }
            }
            results.push(self.seal(block, binding));
        }
        Ok(results)
    }

    fn allocate(&mut self) -> RunId {
        let block = BlockId { session: self.id, serial: self.next };
        self.next += 1;
        RunId { block, gen: 1 }
    }

    fn record(&mut self, run: RunId, src: &str, resolved: Vec<BlockId>) {
        self.history.push(HistoryEntry { id: run.block, source: redacted(src), resolved });
        self.last = Some(run.block.serial);
    }

    fn seal(&mut self, mut b: Block, binding: Option<String>) -> Arc<Block> {
        b.sealed = true;
        self.status = b.status;
        if b.succeeded() {
            if let Some(key) = binding { self.names.insert(key, b.run.block.serial); }
        }
        let block = Arc::new(b);
        self.store.blocks.insert(block.run.block.serial, block.clone());
        block
    }
}
