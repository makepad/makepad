//! Exceptions: the Rust-side carrier and the script-side error objects.

use crate::atom::Atom;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

/// Why a call into the engine stopped early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsException {
    /// A script `throw` nobody caught. The runtime keeps the value alive
    /// until the next entry from the host.
    Thrown(JsValue),
    /// The fuel or heap budget ran out. Script cannot catch this.
    BudgetExceeded,
}

pub type JsResult<T> = Result<T, JsException>;

/// The limit that ended a script with `JsException::BudgetExceeded`
/// (`JsRuntime::last_budget_limit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetLimit {
    /// `JsBudget::ops_remaining` safepoints in one entry from the host.
    Operations,
    /// `JsBudget::max_run_time` in one entry from the host.
    RunTime,
    /// `JsBudget::max_heap_bytes`.
    Heap,
    /// The host's abort flag (`JsRuntime::set_abort_flag`).
    Stopped,
    /// `JsBudget::max_regex_steps` in one RegExp execution.
    RegExpSteps,
    /// The host's microtask allowance for one checkpoint.
    Microtasks,
}

/// The longest string a script can build, in UTF-8 bytes.
pub const MAX_STRING_BYTES: usize = 1 << 30;

/// The longest `ArrayBuffer` a script can ask for, in bytes: the largest
/// array length.
pub const MAX_BUFFER_BYTES: usize = u32::MAX as usize;

impl Vm {
    /// Built-ins cannot collect their Rust locals. Keep the interpreter's
    /// transient allocation and post-abort recovery allowance when no JIT
    /// storage is resident. JIT mappings and tables count at the nominal limit.
    #[inline]
    fn resident_jit_over_budget(&self, total: usize) -> bool {
        self.heap.jit_bytes != 0 && total > self.budget.max_heap_bytes
    }

    /// One step of a built-in's loop over data the script sized. It counts
    /// against the fuel like a loop back-edge. A built-in cannot collect (its
    /// locals are not roots), so what it allocates stays until it returns:
    /// the loop also bounds heap growth between safepoints.
    /// Ends the script, remembering which limit ran out.
    #[cold]
    pub(crate) fn budget_exceeded(&mut self, limit: BudgetLimit) -> JsException {
        self.budget_limit = Some(limit);
        JsException::BudgetExceeded
    }

    #[inline]
    pub(crate) fn tick_heap_exceeded(&self) -> bool {
        let total = self.heap.total_allocated_bytes();
        self.resident_jit_over_budget(total) || total / 2 > self.budget.max_heap_bytes
    }

    #[inline]
    pub fn tick(&mut self) -> JsResult<()> {
        self.charge_atoms();
        if self.fuel == 0 {
            return Err(self.budget_exceeded(BudgetLimit::Operations));
        }
        if self.tick_heap_exceeded() {
            return Err(self.budget_exceeded(BudgetLimit::Heap));
        }
        self.fuel -= 1;
        Ok(())
    }

    /// `units` loop steps at once: the cost of an operation whose work is
    /// known before it starts.
    pub fn charge_fuel(&mut self, units: u64) -> JsResult<()> {
        if self.fuel < units {
            self.fuel = 0;
            return Err(self.budget_exceeded(BudgetLimit::Operations));
        }
        self.fuel -= units;
        Ok(())
    }

    /// Checks a string of `bytes` before it is built: past
    /// `MAX_STRING_BYTES` is a RangeError the script can catch, and one the
    /// heap budget cannot hold ends the script.
    pub fn check_string_len(&mut self, bytes: usize) -> JsResult<()> {
        if bytes > MAX_STRING_BYTES {
            return Err(self.range_error("Invalid string length"));
        }
        self.check_alloc(bytes.saturating_add(crate::gc::STRING_BYTES))
    }

    /// A data block longer than `MAX_BUFFER_BYTES` is a RangeError the
    /// script can catch (`CreateByteDataBlock`).
    pub fn check_block_len(&mut self, bytes: usize) -> JsResult<()> {
        if bytes > MAX_BUFFER_BYTES {
            return Err(self.range_error(BLOCK_FAILED));
        }
        Ok(())
    }

    pub fn check_alloc(&mut self, bytes: usize) -> JsResult<()> {
        self.charge_atoms();
        let limit = self.budget.max_heap_bytes;
        let total = self.heap.total_allocated_bytes();
        if bytes > limit || self.resident_jit_over_budget(total) || total.saturating_add(bytes) > limit.saturating_mul(2) {
            return Err(self.budget_exceeded(BudgetLimit::Heap));
        }
        Ok(())
    }
}

impl JsContext<'_> {
    /// Makes room for one block of `bytes` before it is allocated. When the
    /// heap budget lacks it, garbage goes first: a minor collection, then a
    /// full one. A block the live heap still leaves no room for is a
    /// RangeError (`message`) the script can catch, and so is one the system
    /// has no memory for. Nothing is charged yet (`note_alloc` counts a block
    /// that exists), so a failure leaves nothing to release. Only at a
    /// safepoint, like `collect_garbage`.
    pub fn reserve_alloc(&mut self, bytes: usize, message: &str) -> JsResult<()> {
        /// Shorter blocks are paced like every other allocation: safepoints
        /// collect for them, and end a script that keeps too many.
        const RESERVED: usize = 1 << 16;
        /// Asking the system first costs little next to a block this long.
        const PROBED: usize = 1 << 20;
        if bytes < RESERVED {
            return Ok(());
        }
        self.vm.charge_atoms();
        let fits = |vm: &Vm| vm.heap.total_allocated_bytes().saturating_add(bytes) <= vm.budget.max_heap_bytes;
        if bytes <= self.vm.budget.max_heap_bytes {
            for _ in 0..2 {
                if fits(self.vm) {
                    break;
                }
                // Loops of failing allocations pay for their collections.
                self.vm.charge_fuel(self.vm.heap.total_allocated_bytes() as u64 / 1024 + 1)?;
                self.collect_garbage();
            }
        }
        if !fits(self.vm) || (bytes >= PROBED && Vec::<u8>::new().try_reserve_exact(bytes).is_err()) {
            return Err(self.vm.range_error(message));
        }
        Ok(())
    }

    /// `reserve_alloc` for a string of `bytes`.
    pub fn reserve_string(&mut self, bytes: usize) -> JsResult<()> {
        if bytes > MAX_STRING_BYTES {
            return Err(self.vm.range_error("Invalid string length"));
        }
        self.reserve_alloc(bytes.saturating_add(crate::gc::STRING_BYTES), "Invalid string length")
    }

    /// `reserve_alloc` for a data block (`CreateByteDataBlock`) and the
    /// object that holds it.
    pub(crate) fn reserve_block(&mut self, bytes: usize) -> JsResult<()> {
        self.vm.check_block_len(bytes)?;
        self.reserve_alloc(bytes.saturating_add(crate::gc::OBJECT_BYTES), BLOCK_FAILED)
    }
}

pub(crate) const BLOCK_FAILED: &str = "Array buffer allocation failed";

/// Grows or cuts `data` to `len` bytes, new ones zero; false where the
/// system has no memory for it, which leaves `data` as it was.
pub(crate) fn try_resize(data: &mut Vec<u8>, len: usize) -> bool {
    let growth = len.saturating_sub(data.len());
    // The spare room that makes steady growth cheap is optional.
    if data.try_reserve(growth).is_err() && data.try_reserve_exact(growth).is_err() {
        return false;
    }
    data.resize(len, 0);
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Error,
    TypeError,
    RangeError,
    ReferenceError,
    SyntaxError,
    EvalError,
    UriError,
    AggregateError,
    SuppressedError,
}

impl ErrorKind {
    pub const ALL: [ErrorKind; 9] = [
        ErrorKind::Error,
        ErrorKind::TypeError,
        ErrorKind::RangeError,
        ErrorKind::ReferenceError,
        ErrorKind::SyntaxError,
        ErrorKind::EvalError,
        ErrorKind::UriError,
        ErrorKind::AggregateError,
        ErrorKind::SuppressedError,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ErrorKind::Error => "Error",
            ErrorKind::TypeError => "TypeError",
            ErrorKind::RangeError => "RangeError",
            ErrorKind::ReferenceError => "ReferenceError",
            ErrorKind::SyntaxError => "SyntaxError",
            ErrorKind::EvalError => "EvalError",
            ErrorKind::AggregateError => "AggregateError",
            ErrorKind::SuppressedError => "SuppressedError",
            ErrorKind::UriError => "URIError",
        }
    }
}

/// `Error.stackTraceLimit` of a new realm, and the most frames a trace lists
/// however high a script sets it.
pub(crate) const DEFAULT_STACK_TRACE_LIMIT: i32 = 10;
const MAX_STACK_TRACE_LIMIT: usize = 1024;

impl Vm {
    /// The running call stack, innermost first, one `    at name (file:line)`
    /// line per frame.
    pub fn capture_stack(&mut self) -> String {
        self.capture_stack_above(None)
    }

    /// `Error.stackTraceLimit` of the current realm, read without running
    /// script: a value that is no number lists no frames.
    fn stack_trace_limit(&mut self) -> usize {
        let key = self.atoms.intern("stackTraceLimit");
        match self.get_own(self.realm.error_ctor, key) {
            // The cast saturates: NaN and negatives are 0.
            Some((crate::object::SlotValue::Data(v), _)) => v.as_number().map_or(0, |n| (n as usize).min(MAX_STACK_TRACE_LIMIT)),
            _ => 0,
        }
    }

    /// `capture_stack` starting at the caller of the innermost frame running
    /// `above`; empty when `above` is not running.
    pub(crate) fn capture_stack_above(&mut self, above: Option<ObjId>) -> String {
        let mut out = String::new();
        let limit = self.stack_trace_limit();
        let end = match above {
            Some(f) => self.frames.iter().rposition(|frame| frame.closure == f).unwrap_or(0),
            None => self.frames.len(),
        };
        for frame in self.frames[..end].iter().rev().take(limit) {
            let code = self.heap.func(frame.func);
            let name = self.atoms.to_rc(code.name);
            let name = if !name.is_empty() { &*name } else if self.safari_compat { "global code" } else { "<anonymous>" };
            let file = self.heap.str(code.source_name);
            let line = code.line_at(frame.pc.saturating_sub(1) as usize);
            if !out.is_empty() {
                out.push('\n');
            }
            if self.safari_compat { out.push_str(&format!("{name}@{file}:{line}:1")); }
            else { out.push_str(&format!("    at {name} ({file}:{line})")); }
        }
        out
    }

    /// Keeps `text` as the stack trace of error `obj`.
    pub fn set_error_stack(&mut self, obj: ObjId, text: &str) {
        let stack = self.new_string(text);
        let key = self.error_stack_key;
        self.define_value(obj, key, stack, PropFlags::HIDDEN);
    }

    /// The stack trace error `obj` was made with.
    pub fn error_stack(&mut self, obj: ObjId) -> Option<JsValue> {
        let key = self.error_stack_key;
        match self.get_own(obj, key) {
            Some((crate::object::SlotValue::Data(v), _)) => Some(v),
            _ => None,
        }
    }

    /// A new error object with an own `message` and its stack trace.
    pub fn new_error_with_proto(&mut self, proto: ObjId, name: &str, message: &str) -> ObjId {
        let trace = self.capture_stack();
        let stack = if self.safari_compat { trace } else if message.is_empty() {
            format!("{name}\n{trace}")
        } else {
            format!("{name}: {message}\n{trace}")
        };
        let obj = self.alloc_object(Some(proto), ObjectKind::Error);
        let message = self.new_string(message);
        self.define_value(obj, Atom::MESSAGE, message, PropFlags::HIDDEN);
        self.set_error_stack(obj, &stack);
        obj
    }

    pub fn new_error(&mut self, kind: ErrorKind, message: &str) -> ObjId {
        let proto = self.realm.error_protos[kind as usize];
        self.new_error_with_proto(proto, kind.name(), message)
    }

    /// One-based UTF-16 column immediately after the callee expression.
    /// The compiler retains callee spans only for source-backed calls.
    pub fn call_column(&self) -> Option<u32> {
        let frame = self.frames.last()?;
        let code = self.heap.func(frame.func);
        let cold = code.cold.as_deref()?;
        let pc = frame.pc.checked_sub(1)?;
        let index = cold.callee_spans.binary_search_by_key(&pc, |span| span.0).ok()?;
        let end = cold.callee_spans[index].2 as usize;
        let prefix = self.heap.str(cold.callee_src?).get(..end)?;
        let line = prefix.rsplit(['\n', '\r', '\u{2028}', '\u{2029}']).next()?;
        Some((line.encode_utf16().count() as u32).saturating_add(1))
    }

    /// The exception that throws a fresh error of `kind`.
    pub fn throw_error(&mut self, kind: ErrorKind, message: &str) -> JsException {
        JsException::Thrown(JsValue::from_obj(self.new_error(kind, message)))
    }

    pub fn type_error(&mut self, message: &str) -> JsException {
        self.throw_error(ErrorKind::TypeError, message)
    }

    /// `file:line` of the instruction the innermost script frame is running.
    pub fn script_location(&self) -> Option<String> {
        let frame = self.frames.last()?;
        let code = self.heap.func(frame.func);
        let file = self.heap.str(code.source_name);
        Some(format!("{file}:{}", code.line_at(frame.pc.saturating_sub(1) as usize)))
    }

    /// `new_error_with_proto` captures the script location in `stack`.
    /// Keep the message passed by the call or property operation intact.
    pub fn located_type_error(&mut self, message: &str) -> JsException {
        self.type_error(message)
    }

    /// `Cannot <verb> properties of <null|undefined> (<ing> '<name>')`.
    pub fn nullish_prop_error(&mut self, base: JsValue, verb: &str, ing: &str, name: Option<&str>) -> JsException {
        let what = if base.is_null() { "null" } else { "undefined" };
        match name {
            Some(n) => self.located_type_error(&format!("Cannot {verb} properties of {what} ({ing} '{n}')")),
            None => self.located_type_error(&format!("Cannot {verb} properties of {what}")),
        }
    }

    pub fn range_error(&mut self, message: &str) -> JsException {
        self.throw_error(ErrorKind::RangeError, message)
    }

    pub fn reference_error(&mut self, message: &str) -> JsException {
        self.throw_error(ErrorKind::ReferenceError, message)
    }
}
