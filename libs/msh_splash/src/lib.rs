#![forbid(unsafe_code)]

//! Worker-side Splash bridge for msh. The host supplies only data and an
//! interrupt handle. No script object or VM reference crosses into msh.

mod convert;
mod island;
mod units;
mod worker;

pub use units::shell_units;
use island::Mode;
use makepad_msh_core::{
    EvalErr, ExprHandle, MshValue, ParseDiag, ProgramHandle, Span, SplashEvalCtx, SplashFrontEnd,
};
use makepad_script::{
    policy::ScriptVmPolicy, syntax::{self, Kind}, AdmissionLimits, EvalLimits, ScriptInterrupt, UnitTable,
};
use std::sync::{Arc, Mutex, atomic::AtomicBool};

const SHELL_ADMISSION: AdmissionLimits = AdmissionLimits {
    source_bytes: 1 << 20,
    tokens: 1 << 17,
    parser_states: 4096,
    parse_work: 1 << 24,
};

/// One engine per session worker. Cancellation can arrive on another thread.
pub struct SplashEngine {
    units: UnitTable,
    limits: EvalLimits,
    active: Mutex<Option<ScriptInterrupt>>,
    identity: Arc<()>,
}

impl Default for SplashEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SplashEngine {
    pub fn new() -> Self {
        Self::with_limits(EvalLimits {
            instructions: ScriptVmPolicy::CALLBACK_FUEL,
            admission: SHELL_ADMISSION,
            native_depth: 64,
            ..EvalLimits::DOC_FRAME
        })
    }

    /// The untrusted VM policy also governs retained heap and string sizes.
    /// A finite parser budget is mandatory even with custom execution limits.
    pub fn with_limits(mut limits: EvalLimits) -> Self {
        let admission = &mut limits.admission;
        for (limit, default) in [
            (&mut admission.source_bytes, SHELL_ADMISSION.source_bytes),
            (&mut admission.tokens, SHELL_ADMISSION.tokens),
            (&mut admission.parser_states, SHELL_ADMISSION.parser_states),
            (&mut admission.parse_work, SHELL_ADMISSION.parse_work),
        ] {
            if *limit == usize::MAX { *limit = default; }
        }
        Self {
            units: shell_units(),
            limits,
            active: Mutex::new(None),
            identity: Arc::new(()),
        }
    }
}

impl SplashFrontEnd for SplashEngine {
    fn scan_island(&self, src: &str, open_paren_byte: usize) -> Result<usize, ParseDiag> {
        let Some(text) = src.get(open_paren_byte..) else {
            return Err(ParseDiag::new(Span::new(src.len(), src.len()), "invalid Splash island offset"));
        };
        let island = island::read(text, open_paren_byte, Mode::Scan, &self.units, self.limits.admission)?;
        Ok(open_paren_byte + island.len())
    }

    fn check_expression(&self, src: &str, span: Span) -> Result<ExprHandle, ParseDiag> {
        let raw = src.get(span.start..span.end)
            .ok_or_else(|| ParseDiag::new(span, "invalid Splash expression span"))?;
        let expr = island::read(raw, span.start, Mode::Expression, &self.units, self.limits.admission)?;
        self.admit(&expr, span, true)?;
        let node = syntax::parse_value_with(&expr, &self.units)
            .map_err(|e| ParseDiag::new(Span::new(span.start + e.at.min(raw.len()), span.end), e.message))?;
        if matches!(node.kind, Kind::Let { .. } | Kind::Use { .. } | Kind::Entry { .. }
            | Kind::Assign { .. } | Kind::Jump { .. } | Kind::Fn { name: Some(_), .. }) {
            return Err(ParseDiag::new(span, "expected one Splash expression"));
        }
        Ok(ExprHandle(Arc::from(expr.as_ref())))
    }

    fn check_program(&self, src: &str) -> Result<ProgramHandle, ParseDiag> {
        let span = Span::new(0, src.len());
        let code = island::read(src, 0, Mode::Program, &self.units, self.limits.admission)?;
        self.admit(&code, span, false)?;
        Ok(ProgramHandle(Arc::from(code.as_ref())))
    }

    fn eval_program(&self, prog: ProgramHandle, env: &SplashEvalCtx, cancel: &AtomicBool)
        -> Result<MshValue, EvalErr>
    {
        self.run(&prog.0, None, env, cancel)
    }

    fn eval_map(&self, expr: ExprHandle, row: &MshValue, env: &SplashEvalCtx, cancel: &AtomicBool)
        -> Result<MshValue, EvalErr>
    {
        self.run(&expr.0, Some(row), env, cancel)
    }

    fn eval_predicate(&self, expr: ExprHandle, row: &MshValue, env: &SplashEvalCtx, cancel: &AtomicBool)
        -> Result<bool, EvalErr>
    {
        match self.eval_map(expr, row, env, cancel)? {
            MshValue::Bool(b) => Ok(b),
            _ => Err(EvalErr("where expects a boolean Splash result".into())),
        }
    }

    fn interrupt(&self) {
        if let Some(active) = self.active.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            active.interrupt();
        }
    }
}
