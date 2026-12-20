#![forbid(unsafe_code)]

//! Binary and compound operators share the same spelling, precedence and IR
//! across the two frontends. Only GLSL has logical XOR, at precedence 2.

use makepad_shader::shader_ir::BinOp;

use crate::glsl_ast::{GlslAssignOp, GlslBinOp};
use crate::glsl_lex::GlslTokKind;
use crate::wgsl_ast::{WgslAssignOp, WgslBinOp};
use crate::wgsl_lex::WgslTokKind;

pub(super) const ADDITIVE: u8 = 10;

macro_rules! shader_operators {
    ($token:ident, $bin:ident, $assign:ident $(, $xor:ident)?) => {
        shader_operators!(@table $token, $bin, $assign $(, $xor)?;
            Pipe, PipeAssign => BitOr, 4;
            Caret, CaretAssign => BitXor, 5;
            Amp, AmpAssign => BitAnd, 6;
            Shl, ShlAssign => Shl, 9;
            Shr, ShrAssign => Shr, 9;
            Plus, PlusAssign => Add, ADDITIVE;
            Minus, MinusAssign => Sub, ADDITIVE;
            Star, StarAssign => Mul, 11;
            Slash, SlashAssign => Div, 11;
            Percent, PercentAssign => Rem, 11;
        );
    };
    (@table $token:ident, $bin:ident, $assign:ident $(, $xor:ident)?;
        $($plain:ident, $compound:ident => $op:ident, $prec:expr;)+
    ) => {
        impl $token {
            pub(super) fn binary_operator(&self) -> Option<(u8, $bin)> {
                Some(match self {
                    Self::OrOr => (1, $bin::Or),
                    $(Self::CaretCaret => (2, $bin::$xor),)?
                    Self::AndAnd => (3, $bin::And),
                    Self::EqEq => (7, $bin::Eq),
                    Self::BangEq => (7, $bin::Ne),
                    Self::Lt => (8, $bin::Lt),
                    Self::Le => (8, $bin::Le),
                    Self::Gt => (8, $bin::Gt),
                    Self::Ge => (8, $bin::Ge),
                    $(Self::$plain => ($prec, $bin::$op),)+
                    _ => return None,
                })
            }

            pub(super) fn assignment_operator(&self) -> Option<$assign> {
                match self {
                    Self::Assign => Some($assign::Assign),
                    $(Self::$compound => Some($assign::$op),)+
                    _ => None,
                }
            }
        }

        impl $assign {
            pub(super) fn compound(self) -> Option<$bin> {
                match self {
                    Self::Assign => None,
                    $(Self::$op => Some($bin::$op),)+
                }
            }
        }

        impl $bin {
            /// Scalar integer folding where wraparound is allowed. Each language
            /// applies its own shift and overflow rules.
            pub(super) fn wrapping_i64(self, a: i64, b: i64) -> Option<i64> {
                Some(match self {
                    Self::Add => a.wrapping_add(b),
                    Self::Sub => a.wrapping_sub(b),
                    Self::Mul => a.wrapping_mul(b),
                    Self::Div if b != 0 => a.wrapping_div(b),
                    Self::Rem if b != 0 => a.wrapping_rem(b),
                    Self::BitAnd => a & b,
                    Self::BitOr => a | b,
                    Self::BitXor => a ^ b,
                    _ => return None,
                })
            }

            pub(super) fn compare<T: PartialOrd>(self, a: T, b: T) -> Option<bool> {
                Some(match self {
                    Self::Lt => a < b,
                    Self::Le => a <= b,
                    Self::Gt => a > b,
                    Self::Ge => a >= b,
                    Self::Eq => a == b,
                    Self::Ne => a != b,
                    _ => return None,
                })
            }

            pub(super) fn ir(self) -> BinOp {
                match self {
                    Self::Or => BinOp::LogicOr,
                    $(Self::$xor => BinOp::Ne,)?
                    Self::And => BinOp::LogicAnd,
                    Self::Eq => BinOp::Eq,
                    Self::Ne => BinOp::Ne,
                    Self::Lt => BinOp::Lt,
                    Self::Le => BinOp::Le,
                    Self::Gt => BinOp::Gt,
                    Self::Ge => BinOp::Ge,
                    $(Self::$op => BinOp::$op,)+
                }
            }
        }
    };
}

shader_operators!(GlslTokKind, GlslBinOp, GlslAssignOp, Xor);
shader_operators!(WgslTokKind, WgslBinOp, WgslAssignOp);

/// Unary functions with the same spelling and f64 evaluation in both languages.
pub(super) fn const_unary(name: &str) -> Option<fn(f64) -> f64> {
    Some(match name {
        "abs" => f64::abs,
        "acos" => f64::acos,
        "asin" => f64::asin,
        "atan" => f64::atan,
        "ceil" => f64::ceil,
        "cos" => f64::cos,
        "exp" => f64::exp,
        "exp2" => f64::exp2,
        "floor" => f64::floor,
        "fract" => |x| x - x.floor(),
        "log" => f64::ln,
        "log2" => f64::log2,
        "sign" => |x| if x > 0.0 { 1.0 } else if x < 0.0 { -1.0 } else { 0.0 },
        "sin" => f64::sin,
        "sqrt" => f64::sqrt,
        "tan" => f64::tan,
        _ => return None,
    })
}
