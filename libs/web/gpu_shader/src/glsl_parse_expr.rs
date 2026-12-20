#![forbid(unsafe_code)]

//! Expression half of the GLSL ES parser: precedence climbing with balanced
//! folding of associative chains so long expressions stay shallow.

use makepad_web_types::GpuError;

use crate::glsl_ast::*;
use crate::glsl_lex::{GlslTokKind, Span};
use crate::glsl_parse::Parser;

impl Parser<'_> {
    fn fold_balanced(mut items: Vec<GlslExpr>, combine: &mut impl FnMut(GlslExpr, GlslExpr) -> GlslExpr) -> GlslExpr {
        while items.len() > 1 {
            let mut next = Vec::with_capacity(items.len().div_ceil(2));
            let mut it = items.into_iter();
            while let Some(a) = it.next() {
                if let Some(b) = it.next() {
                    next.push(combine(a, b));
                } else {
                    next.push(a);
                }
            }
            items = next;
        }
        items.pop().unwrap()
    }

    pub(crate) fn parse_expr(&mut self) -> Result<GlslExpr, GpuError> {
        let mut items = vec![self.parse_assign_expr()?];
        while self.eat(&GlslTokKind::Comma) {
            self.budget.node()?;
            items.push(self.parse_assign_expr()?);
        }
        Ok(Self::fold_balanced(items, &mut |a, b| {
            let sp = a.span;
            GlslExpr { kind: GlslExprKind::Comma(Box::new(a), Box::new(b)), span: sp }
        }))
    }

    pub(crate) fn parse_assign_expr(&mut self) -> Result<GlslExpr, GpuError> {
        let mut chain: Vec<(GlslExpr, GlslAssignOp)> = Vec::new();
        let mut rhs = loop {
            let lhs = self.parse_ternary()?;
            if let Some(op) = self.peek().kind.assignment_operator() {
                if chain.len() >= self.budget.max_depth {
                    return Err(self.err("assignment chain exceeds maximum depth"));
                }
                self.bump();
                self.budget.node()?;
                chain.push((lhs, op));
            } else {
                break lhs;
            }
        };
        while let Some((lhs, op)) = chain.pop() {
            let sp = lhs.span;
            rhs = GlslExpr { kind: GlslExprKind::Assign(op, Box::new(lhs), Box::new(rhs)), span: sp };
        }
        Ok(rhs)
    }

    fn parse_ternary(&mut self) -> Result<GlslExpr, GpuError> {
        let cond = self.parse_binary(1)?;
        if self.eat(&GlslTokKind::Question) {
            self.budget.enter()?;
            self.budget.node()?;
            let sp = cond.span;
            let then_e = self.parse_expr()?;
            self.expect(&GlslTokKind::Colon, "':'")?;
            let else_e = self.parse_assign_expr()?;
            self.budget.leave();
            Ok(GlslExpr {
                kind: GlslExprKind::Ternary(Box::new(cond), Box::new(then_e), Box::new(else_e)),
                span: sp,
            })
        } else {
            Ok(cond)
        }
    }

    fn is_associative_binop(op: GlslBinOp) -> bool {
        matches!(
            op,
            GlslBinOp::Add | GlslBinOp::BitAnd | GlslBinOp::BitOr
            | GlslBinOp::BitXor | GlslBinOp::And | GlslBinOp::Or | GlslBinOp::Xor
        )
    }

    fn parse_binary(&mut self, min_prec: u8) -> Result<GlslExpr, GpuError> {
        let first = self.parse_unary()?;
        let mut run_op: Option<GlslBinOp> = None;
        let mut run_terms: Vec<GlslExpr> = vec![first];
        let mut non_assoc_len = 0usize;
        while let Some((prec, op)) = self.peek().kind.binary_operator() {
            if prec < min_prec {
                break;
            }
            self.bump();
            self.budget.node()?;
            let rhs = self.parse_binary(prec + 1)?;
            // `a - b - c` continues as `(a - b) + (-c)`, so long subtraction chains fold like sums.
            let sub_in_chain = op == GlslBinOp::Sub
                && matches!(run_op, None | Some(GlslBinOp::Add))
                && (non_assoc_len > 0 || run_terms.len() > 1);
            if sub_in_chain {
                run_op = Some(GlslBinOp::Add);
                let sp = rhs.span;
                run_terms.push(GlslExpr { kind: GlslExprKind::Unary(GlslUnaryOp::Neg, Box::new(rhs)), span: sp });
            } else if Self::is_associative_binop(op) && (run_op.is_none() || run_op == Some(op)) {
                run_op = Some(op);
                run_terms.push(rhs);
            } else {
                non_assoc_len += 1;
                if non_assoc_len >= self.budget.max_depth {
                    return Err(self.err("expression chain exceeds maximum depth"));
                }
                let mut lhs = match run_op.take() {
                    Some(prev) => Self::fold_balanced(std::mem::take(&mut run_terms), &mut |a, b| {
                        let sp = a.span;
                        GlslExpr { kind: GlslExprKind::Binary(prev, Box::new(a), Box::new(b)), span: sp }
                    }),
                    None => run_terms.pop().unwrap(),
                };
                let sp = lhs.span;
                lhs = GlslExpr { kind: GlslExprKind::Binary(op, Box::new(lhs), Box::new(rhs)), span: sp };
                run_terms.push(lhs);
            }
        }
        Ok(match run_op {
            Some(op) => Self::fold_balanced(run_terms, &mut |a, b| {
                let sp = a.span;
                GlslExpr { kind: GlslExprKind::Binary(op, Box::new(a), Box::new(b)), span: sp }
            }),
            None => run_terms.pop().unwrap(),
        })
    }

    fn parse_unary(&mut self) -> Result<GlslExpr, GpuError> {
        let mut ops: Vec<(GlslUnaryOp, Span)> = Vec::new();
        loop {
            let sp = self.span();
            let op = match self.peek().kind {
                GlslTokKind::Plus => Some(GlslUnaryOp::Pos),
                GlslTokKind::Minus => Some(GlslUnaryOp::Neg),
                GlslTokKind::Bang => Some(GlslUnaryOp::Not),
                GlslTokKind::Tilde => Some(GlslUnaryOp::BitNot),
                GlslTokKind::PlusPlus => Some(GlslUnaryOp::PreInc),
                GlslTokKind::MinusMinus => Some(GlslUnaryOp::PreDec),
                _ => None,
            };
            let Some(op) = op else { break };
            self.bump();
            self.budget.node()?;
            if ops.len() >= self.budget.max_depth {
                return Err(self.err("unary operator nesting exceeds limit"));
            }
            ops.push((op, sp));
        }
        let mut expr = self.parse_postfix()?;
        while let Some((op, sp)) = ops.pop() {
            expr = GlslExpr { kind: GlslExprKind::Unary(op, Box::new(expr)), span: sp };
        }
        Ok(expr)
    }

    fn parse_postfix(&mut self) -> Result<GlslExpr, GpuError> {
        let mut expr = self.parse_primary()?;
        let mut chain_len = 0usize;
        loop {
            let sp = expr.span;
            if self.eat(&GlslTokKind::LBracket) {
                chain_len += 1;
                if chain_len > self.budget.max_depth { return Err(self.err("postfix chain exceeds maximum depth")); }
                self.budget.node()?;
                self.budget.enter()?;
                let idx = self.parse_expr()?;
                self.budget.leave();
                self.expect(&GlslTokKind::RBracket, "']'")?;
                expr = GlslExpr { kind: GlslExprKind::Index(Box::new(expr), Box::new(idx)), span: sp };
            } else if self.eat(&GlslTokKind::Dot) {
                chain_len += 1;
                if chain_len > self.budget.max_depth { return Err(self.err("postfix chain exceeds maximum depth")); }
                self.budget.node()?;
                let field = self.expect_ident("field or method name")?;
                if self.eat(&GlslTokKind::LParen) {
                    let args = self.parse_arg_list()?;
                    expr = GlslExpr {
                        kind: GlslExprKind::MethodCall { receiver: Box::new(expr), method: field, args },
                        span: sp,
                    };
                } else {
                    expr = GlslExpr { kind: GlslExprKind::Field(Box::new(expr), field), span: sp };
                }
            } else if self.eat(&GlslTokKind::PlusPlus) {
                chain_len += 1;
                if chain_len > self.budget.max_depth { return Err(self.err("postfix chain exceeds maximum depth")); }
                self.budget.node()?;
                expr = GlslExpr { kind: GlslExprKind::Unary(GlslUnaryOp::PostInc, Box::new(expr)), span: sp };
            } else if self.eat(&GlslTokKind::MinusMinus) {
                chain_len += 1;
                if chain_len > self.budget.max_depth { return Err(self.err("postfix chain exceeds maximum depth")); }
                self.budget.node()?;
                expr = GlslExpr { kind: GlslExprKind::Unary(GlslUnaryOp::PostDec, Box::new(expr)), span: sp };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<GlslExpr, GpuError> {
        self.budget.node()?;
        let sp = self.span();
        match self.peek().kind.clone() {
            GlslTokKind::BoolLit(b) => { self.bump(); Ok(GlslExpr { kind: GlslExprKind::BoolLit(b), span: sp }) }
            GlslTokKind::IntLit(v) => { self.bump(); Ok(GlslExpr { kind: GlslExprKind::IntLit(v), span: sp }) }
            GlslTokKind::UintLit(v) => { self.bump(); Ok(GlslExpr { kind: GlslExprKind::UintLit(v), span: sp }) }
            GlslTokKind::FloatLit(v) => { self.bump(); Ok(GlslExpr { kind: GlslExprKind::FloatLit(v), span: sp }) }
            GlslTokKind::LParen => {
                self.budget.enter()?;
                self.bump();
                let inner = self.parse_expr()?;
                self.expect(&GlslTokKind::RParen, "')'")?;
                self.budget.leave();
                Ok(inner)
            }
            GlslTokKind::TypeName(name) => {
                self.bump();
                let elem = GlslBaseType::from_builtin_name(&name).ok_or_else(|| self.err("unknown type"))?;
                if let Some(ctor) = self.parse_array_ctor(elem, sp)? {
                    return Ok(ctor);
                }
                self.expect(&GlslTokKind::LParen, "'(' after type name")?;
                let args = self.parse_arg_list()?;
                Ok(GlslExpr { kind: GlslExprKind::Call { callee: name, args }, span: sp })
            }
            GlslTokKind::Ident(name) => {
                self.bump();
                if let Some(unique) = self.lookup_struct(&name).map(str::to_string) {
                    if let Some(ctor) = self.parse_array_ctor(GlslBaseType::Struct(unique.clone()), sp)? {
                        return Ok(ctor);
                    }
                    self.expect(&GlslTokKind::LParen, "'(' after struct name")?;
                    let args = self.parse_arg_list()?;
                    return Ok(GlslExpr { kind: GlslExprKind::Call { callee: unique, args }, span: sp });
                }
                if self.eat(&GlslTokKind::LParen) {
                    let args = self.parse_arg_list()?;
                    Ok(GlslExpr { kind: GlslExprKind::Call { callee: name, args }, span: sp })
                } else {
                    Ok(GlslExpr { kind: GlslExprKind::Ident(name), span: sp })
                }
            }
            _ => Err(self.err("expected expression")),
        }
    }

    /// ES 3.00 array constructor after a type name: `float[4](...)` or `float[](...)`.
    fn parse_array_ctor(&mut self, elem: GlslBaseType, sp: Span) -> Result<Option<GlslExpr>, GpuError> {
        if !matches!(self.peek().kind, GlslTokKind::LBracket) {
            return Ok(None);
        }
        let (len, _) = self.parse_opt_array_dim()?;
        self.expect(&GlslTokKind::LParen, "'(' after array type")?;
        let args = self.parse_arg_list()?;
        Ok(Some(GlslExpr { kind: GlslExprKind::ArrayCtor { elem, len, args }, span: sp }))
    }

    fn parse_arg_list(&mut self) -> Result<Vec<GlslExpr>, GpuError> {
        self.budget.enter()?;
        let mut args = Vec::new();
        if !self.eat(&GlslTokKind::RParen) {
            loop {
                args.push(self.parse_assign_expr()?);
                if !self.eat(&GlslTokKind::Comma) {
                    break;
                }
            }
            if let Err(e) = self.expect(&GlslTokKind::RParen, "')'") {
                self.budget.leave();
                return Err(e);
            }
        }
        self.budget.leave();
        Ok(args)
    }
}
