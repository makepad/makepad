//! The mathematics core: exact numbers and units, computer algebra, compiled numeric kernels, pictures as data, typesetting, and
//! the reactive `.maths` document. Its language is Splash. No user interface.
//!
//! ```
//! use makepad_maths_core::Runtime;
//! let mut maths = Runtime::new();
//! let result = maths.run("cancel((x**2 - a**2)/(x - a))").unwrap();
//! assert_eq!(result.expr.to_string(), "a + x");
//! assert_eq!(result.conditions.0[0].to_string(), "x ≠ a");
//! ```
#![forbid(unsafe_code)]

pub mod cas;
pub mod doc;
pub mod error;
pub mod exec;
pub mod expr;
pub mod graphics;
pub mod num;
pub mod splash;
pub mod stdlib;
pub mod syntax;

pub use error::{MathsError, Result};
pub use expr::{Condition, Conditions, Env, EvalResult, Evidence, Expr, Registry, SymId};
pub use num::{BigRat, Interval, Quantity};
pub use splash::{Runtime, Stop};
