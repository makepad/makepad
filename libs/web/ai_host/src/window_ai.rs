#![forbid(unsafe_code)]
//! Local generation with a separate token ledger for each browser principal.
use makepad_ai_accel::CancelToken;
use makepad_web_types::ai::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Principal = (u64, String);
type Generate = dyn Fn(&WindowAiSessionSpec, &str, &mut dyn FnMut() -> Result<(), WindowAiError>,
    &mut dyn FnMut(&str) -> bool) -> Result<WindowAiUsage, WindowAiError> + Send + Sync;

struct Session {
    spec: WindowAiSessionSpec,
    cancel: CancelToken,
    busy: Mutex<()>,
}

struct Spend {
    epoch: Instant,
    tokens: u64,
    wall: Duration,
}

#[derive(Default)]
struct Pool {
    next: u64,
    sessions: HashMap<u64, Arc<Session>>,
    spent: HashMap<Principal, Spend>,
}

pub struct HostWindowAiBackend {
    pool: Mutex<Pool>,
    generate: Option<Arc<Generate>>,
    tokens_per_minute: u64,
    wall_per_minute: Duration,
}

impl Default for HostWindowAiBackend {
    fn default() -> Self {
        Self { pool: Mutex::default(), generate: None, tokens_per_minute: 32768, wall_per_minute: Duration::from_secs(60) }
    }
}

impl HostWindowAiBackend {
    pub fn live_sessions(&self) -> usize { self.pool.lock().unwrap().sessions.len() }

    pub fn with_token_budget(mut self, tokens_per_minute: u64) -> Self {
        self.tokens_per_minute = tokens_per_minute;
        self
    }

    pub fn with_time_budget(mut self, wall_per_minute: Duration) -> Self {
        self.wall_per_minute = wall_per_minute;
        self
    }

    /// The caller supplies already installed weights. Each generation opens a fresh
    /// context and cannot reference a personal conversation, prefix cache or tools.
    #[cfg(feature = "llm")]
    pub fn from_local_model(path: std::path::PathBuf, ui_reserve_bytes: u64) -> Result<Self, WindowAiError> {
        use makepad_ai_llm::{LlamaSession, LlamaSessionConfig};
        makepad_ai_llm::set_ui_reserve_bytes(ui_reserve_bytes.max(makepad_ai_llm::ui_reserve_bytes()));
        LlamaSession::plan_memory(&path, LlamaSessionConfig::default()).map_err(|_| WindowAiError::Unavailable)?;
        Ok(Self { generate: Some(Arc::new(move |spec, text, check, emit| {
            let config = LlamaSessionConfig {
                max_context: Some(spec.max_input_tokens.saturating_add(spec.max_output_tokens)),
                ..Default::default()
            };
            let mut model = LlamaSession::load(&path, config).map_err(|_| WindowAiError::Unavailable)?;
            check()?;
            let instruction = match spec.kind {
                WindowAiTaskKind::Prompt => String::new(),
                WindowAiTaskKind::Summarizer => "Summarize the following text.".into(),
                WindowAiTaskKind::Translator => format!("Translate from {} into {}.",
                    spec.source_language.as_deref().unwrap_or("auto"), spec.target_language.as_deref().unwrap_or("en")),
                WindowAiTaskKind::LanguageDetector => "Respond with only the language code of this text.".into(),
            };
            let prompt = format!("{}\n{instruction}\n{text}", spec.system_prompt.as_deref().unwrap_or_default());
            let tokens = model.vocab().tokenize(&prompt, true, false).map_err(|_| WindowAiError::InvalidInput)?;
            if tokens.len() > spec.max_input_tokens as usize { return Err(WindowAiError::QuotaExceeded); }
            let mut usage = WindowAiUsage { input_tokens: tokens.len() as u32, output_tokens: 0 };
            let failure = |_| WindowAiError::ExecutionFailed("Local generation failed".into());
            for chunk in tokens.chunks(model.config().prefill_batch_size.max(1)) {
                check()?;
                model.append_tokens(chunk).map_err(failure)?;
            }
            let mut decoder = model.vocab().text_decoder();
            for _ in 0..spec.max_output_tokens {
                check()?;
                let Some(id) = model.next_greedy_token().map_err(failure)? else { break };
                let piece = decoder.push_token(model.vocab(), id).ok_or(WindowAiError::InvalidInput)?;
                usage.output_tokens += 1;
                check()?;
                if !piece.is_empty() && !emit(&piece) { return Err(WindowAiError::Aborted); }
            }
            let tail = decoder.finish();
            if !tail.is_empty() && !emit(&tail) { return Err(WindowAiError::Aborted); }
            Ok(usage)
        })), ..Self::default() })
    }
}

/// Opt-in deterministic provider. Never selected by the browser.
pub struct StubWindowAiBackend(HostWindowAiBackend);

impl Default for StubWindowAiBackend {
    fn default() -> Self {
        Self(HostWindowAiBackend { generate: Some(Arc::new(|spec, text, check, emit| {
            let input_tokens = text.chars().count() + spec.system_prompt.as_deref().unwrap_or_default().chars().count();
            if input_tokens > spec.max_input_tokens as usize { return Err(WindowAiError::QuotaExceeded); }
            let response = match spec.kind {
                WindowAiTaskKind::Prompt => format!("Local ✓ {text}"),
                WindowAiTaskKind::Summarizer => text.split('.').next().unwrap_or_default().to_owned(),
                WindowAiTaskKind::Translator => format!("[{}] {text}", spec.target_language.as_deref().unwrap_or("en")),
                WindowAiTaskKind::LanguageDetector => "en".to_owned(),
            };
            let mut output_tokens = 0;
            for ch in response.chars().take(spec.max_output_tokens as usize) {
                check()?;
                if !emit(ch.encode_utf8(&mut [0; 4])) { return Err(WindowAiError::Aborted); }
                output_tokens += 1;
            }
            Ok(WindowAiUsage { input_tokens: input_tokens as u32, output_tokens })
        })), ..HostWindowAiBackend::default() })
    }
}

impl StubWindowAiBackend {
    pub fn live_sessions(&self) -> usize { self.0.live_sessions() }
    pub fn with_token_budget(self, tokens: u64) -> Self { Self(self.0.with_token_budget(tokens)) }
    pub fn with_time_budget(self, wall: Duration) -> Self { Self(self.0.with_time_budget(wall)) }
}

impl WindowAiBackend for StubWindowAiBackend {
    fn availability(&self, k: WindowAiTaskKind, o: &str) -> WindowAiAvailability { self.0.availability(k, o) }
    fn create_session(&self, spec: WindowAiSessionSpec) -> Result<u64, WindowAiError> { self.0.create_session(spec) }
    fn prompt_stream(&self, id: u64, text: &str, send: &mut dyn FnMut(&str) -> bool)
        -> Result<WindowAiUsage, WindowAiError> { self.0.prompt_stream(id, text, send) }
    fn cancel_session(&self, id: u64) { self.0.cancel_session(id) }
    fn destroy_session(&self, id: u64) { self.0.destroy_session(id) }
}

impl WindowAiBackend for HostWindowAiBackend {
    fn availability(&self, _: WindowAiTaskKind, origin: &str) -> WindowAiAvailability {
        if self.generate.is_some() && !origin.is_empty() && origin != "null" { WindowAiAvailability::Available }
        else { WindowAiAvailability::Unavailable }
    }

    fn create_session(&self, spec: WindowAiSessionSpec) -> Result<u64, WindowAiError> {
        if self.availability(spec.kind, &spec.origin) != WindowAiAvailability::Available {
            return Err(WindowAiError::Unavailable);
        }
        if spec.timeout_ms == 0 || spec.max_input_tokens == 0 || spec.max_output_tokens == 0 {
            return Err(WindowAiError::InvalidInput);
        }
        if u64::from(spec.max_input_tokens) + u64::from(spec.max_output_tokens) > self.tokens_per_minute {
            return Err(WindowAiError::QuotaExceeded);
        }
        let mut pool = self.pool.lock().unwrap();
        let id = pool.next.checked_add(1).ok_or(WindowAiError::QuotaExceeded)?;
        pool.next = id;
        pool.sessions.insert(id, Arc::new(Session { spec, cancel: CancelToken::default(), busy: Mutex::new(()) }));
        Ok(id)
    }

    fn prompt_stream(&self, id: u64, input: &str, emit: &mut dyn FnMut(&str) -> bool)
        -> Result<WindowAiUsage, WindowAiError> {
        let start = Instant::now();
        let generate = self.generate.as_ref().ok_or(WindowAiError::Unavailable)?;
        let session = self.pool.lock().unwrap().sessions.get(&id).cloned().ok_or(WindowAiError::InvalidSession)?;
        let _busy = session.busy.try_lock().map_err(|_| WindowAiError::QuotaExceeded)?;
        let spec = &session.spec;
        session.cancel.check().map_err(|_| WindowAiError::Aborted)?;
        let key = (spec.context_id, spec.origin.clone());
        let reservation = u64::from(spec.max_input_tokens) + u64::from(spec.max_output_tokens);
        let (epoch, timeout) = {
            let mut pool = self.pool.lock().unwrap();
            pool.spent.retain(|_, spend| spend.epoch.elapsed() < Duration::from_secs(60));
            let used = pool.spent.entry(key.clone()).or_insert(Spend { epoch: start, tokens: 0, wall: Duration::ZERO });
            let timeout = Duration::from_millis(spec.timeout_ms).min(self.wall_per_minute.saturating_sub(used.wall));
            if timeout.is_zero() || reservation > self.tokens_per_minute.saturating_sub(used.tokens) {
                return Err(WindowAiError::QuotaExceeded);
            }
            used.tokens += reservation;
            used.wall += timeout;
            (used.epoch, timeout)
        };
        let mut check = || {
            session.cancel.check().map_err(|_| WindowAiError::Aborted)?;
            if start.elapsed() >= timeout { return Err(WindowAiError::Timeout); }
            Ok(())
        };
        let result = check().and_then(|_| generate(spec, input, &mut check, emit));
        if let Some(used) = self.pool.lock().unwrap().spent.get_mut(&key) {
            if used.epoch == epoch {
                used.wall = (used.wall - timeout).saturating_add(start.elapsed());
                // Charge the reservation on interruption so repeated cancels cannot bypass the quota.
                if let Ok(usage) = &result {
                    used.tokens -= reservation - u64::from(usage.input_tokens) - u64::from(usage.output_tokens);
                }
            }
        }
        check()?;
        result
    }

    fn cancel_session(&self, id: u64) {
        if let Some(s) = self.pool.lock().unwrap().sessions.get(&id) { s.cancel.cancel(); }
    }

    fn destroy_session(&self, id: u64) {
        if let Some(s) = self.pool.lock().unwrap().sessions.remove(&id) { s.cancel.cancel(); }
    }
}
