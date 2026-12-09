//! Exceptions: the Rust-side carrier and the script-side error objects.

use crate::atom::Atom;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::Vm;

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
    #[inline]
    pub fn tick(&mut self) -> JsResult<()> {
        self.charge_atoms();
        let total = self.heap.total_allocated_bytes();
        if self.fuel == 0 || self.resident_jit_over_budget(total) || total / 2 > self.budget.max_heap_bytes {
            return Err(JsException::BudgetExceeded);
        }
        self.fuel -= 1;
        Ok(())
    }

    /// `units` loop steps at once: the cost of an operation whose work is
    /// known before it starts.
    pub fn charge_fuel(&mut self, units: u64) -> JsResult<()> {
        if self.fuel < units {
            self.fuel = 0;
            return Err(JsException::BudgetExceeded);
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
    /// script can catch (`CreateByteDataBlock`); `check_alloc` then ends a
    /// script whose block the heap budget cannot hold.
    pub fn check_block_len(&mut self, bytes: usize) -> JsResult<()> {
        if bytes > MAX_BUFFER_BYTES {
            return Err(self.range_error("Array buffer allocation failed"));
        }
        Ok(())
    }

    pub fn check_alloc(&mut self, bytes: usize) -> JsResult<()> {
        self.charge_atoms();
        let limit = self.budget.max_heap_bytes;
        let total = self.heap.total_allocated_bytes();
        if bytes > limit || self.resident_jit_over_budget(total) || total.saturating_add(bytes) > limit.saturating_mul(2) {
            return Err(JsException::BudgetExceeded);
        }
        Ok(())
    }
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

/// Frames a captured stack trace lists at most.
const STACK_TRACE_LIMIT: usize = 16;

impl Vm {
    /// The running call stack, innermost first, one `    at name (file:line)`
    /// line per frame.
    pub fn capture_stack(&self) -> String {
        let mut out = String::new();
        for frame in self.frames.iter().rev().take(STACK_TRACE_LIMIT) {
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
        let key = self.realm.error_stack_key;
        self.define_value(obj, key, stack, PropFlags::HIDDEN);
    }

    /// The stack trace error `obj` was made with.
    pub fn error_stack(&mut self, obj: ObjId) -> Option<JsValue> {
        let key = self.realm.error_stack_key;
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

    /// A TypeError whose message ends with where script was running:
    /// `message [file:line]`. For the errors a page hits most (a call of a
    /// non-function, a property of `null` or `undefined`), where the
    /// message is all a console line shows.
    pub fn located_type_error(&mut self, message: &str) -> JsException {
        if self.safari_compat { return self.type_error(message); }
        match self.script_location() {
            Some(at) => self.type_error(&format!("{message} [{at}]")),
            None => self.type_error(message),
        }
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
