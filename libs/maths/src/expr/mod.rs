//! Terms: values, canonical arithmetic, numeric evaluation and the reducer the algebra works with.

pub mod arith;
pub mod collections;
pub mod functions;
pub mod numeric;
pub mod reduce;
pub mod value;

pub use reduce::{Attributes, Builtin, Env, Registry};
pub use value::{Condition, Conditions, EvalResult, Evidence, Expr, SymId, TableData};
