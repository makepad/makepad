#![cfg_attr(relax, relax(hot))]

//! Opcode arithmetic and comparison operations
//!
//! This module contains handle functions for arithmetic operations (+, -, *, /, etc.),
//! comparison operations (==, !=, <, >, etc.), and logical operations (&&, ||).

use crate::numeric::NumericValue;
use crate::opcode::*;
use crate::parser::ConstScalar;
use crate::pod::{ScriptPodTy, ScriptPodVec};
use crate::value::*;
use crate::trap::ScriptTrapOn;
use crate::vm::ScriptVm;
use crate::*;

/// The type of exact 64-bit integer arithmetic: a `u64` or `i64` scalar pod
/// (`0xffff_ffff_ffff_ffffu64`), whose value no f64 holds exactly.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wide {
    U64,
    I64,
}

impl<'a> ScriptVm<'a> {
    /// `Opcode::PUSH_CONST`: the body's literal the argument indexes, all of
    /// its bits in a scalar pod (an unsuffixed integer that f64 holds exactly
    /// stays a plain number).
    pub(crate) fn handle_push_const(&mut self, opargs: OpcodeArgs) {
        let ip = self.bx.threads.cur_ref().trap.ip;
        let c = {
            let bodies = self.bx.code.bodies.borrow();
            bodies.get(ip.body as usize).and_then(|body| body.parser.const_scalar(opargs.to_u32()))
        };
        let Some(c) = c else {
            return self.bail("PUSH_CONST: no such constant in this body");
        };
        let pods = &self.bx.code.builtins.pod;
        let (ty, bits) = match c {
            ConstScalar::U8(v) => (pods.pod_u8, v as u64),
            ConstScalar::I8(v) => (pods.pod_i8, v as u64),
            ConstScalar::U16(v) => (pods.pod_u16, v as u64),
            ConstScalar::I16(v) => (pods.pod_i16, v as u64),
            ConstScalar::U64(v) => (pods.pod_u64, v),
            ConstScalar::I64(v) => (pods.pod_i64, v as u64),
            ConstScalar::AbstractU64(v) if v <= 1 << 53 => {
                self.bx.threads.cur().push_stack_unchecked(ScriptValue::from_f64(v as f64));
                self.bx.threads.cur().trap.goto_next();
                return;
            }
            ConstScalar::AbstractU64(v) => (pods.pod_u64, v),
        };
        let pod = self.bx.heap.new_scalar_pod(ty, bits);
        self.bx.threads.cur().push_stack_unchecked(pod.into());
        self.bx.threads.cur().trap.goto_next();
    }

    /// The bits and type of a `u64` or `i64` scalar pod.
    fn wide_pod(&self, v: ScriptValue) -> Option<(u64, Wide)> {
        if let Some(u) = self.bx.heap.pod_scalar_u64(v) {
            return Some((u, Wide::U64));
        }
        self.bx.heap.pod_scalar_i64(v).map(|i| (i as u64, Wide::I64))
    }

    /// A whole number exactly: a wide pod, an inline integer, a whole f64 or
    /// a smaller scalar pod.
    fn exact_int(&self, v: ScriptValue) -> Option<i128> {
        if let Some((bits, ty)) = self.wide_pod(v) {
            return Some(if ty == Wide::U64 { bits as i128 } else { bits as i64 as i128 });
        }
        let f = v.as_number().or_else(|| self.bx.heap.pod_scalar_number(v))?;
        (f.fract() == 0.0 && f.abs() < 1.0e38).then_some(f as i128)
    }

    /// Both operands the same wide type: their bits and that type.
    fn wide_same(&self, a: ScriptValue, b: ScriptValue) -> Option<(u64, u64, Wide)> {
        let ((x, tx), (y, ty)) = (self.wide_pod(a)?, self.wide_pod(b)?);
        (tx == ty).then_some((x, y, tx))
    }

    fn push_wide(&mut self, bits: u64, ty: Wide) {
        let pods = &self.bx.code.builtins.pod;
        let pod_ty = if ty == Wide::U64 { pods.pod_u64 } else { pods.pod_i64 };
        let pod = self.bx.heap.new_scalar_pod(pod_ty, bits);
        self.bx.threads.cur().push_stack_unchecked(pod.into());
        self.bx.threads.cur().trap.goto_next();
    }

    /// `a op b` exactly when both are `u64` pods or both `i64` pods
    /// (wrapping, as the GPU does); false leaves the other paths to it.
    fn wide_arith(&mut self, a: ScriptValue, b: ScriptValue, f: impl FnOnce(u64, u64, Wide) -> u64) -> bool {
        let Some((x, y, ty)) = self.wide_same(a, b) else { return false };
        self.push_wide(f(x, y, ty), ty);
        true
    }

    /// Exact integer `/` (`rem` false) or `%`: a zero divisor gives 0 and
    /// `i64::MIN / -1` wraps, as `int_div_rem` does for 32 bits.
    fn wide_div_rem(x: u64, y: u64, ty: Wide, rem: bool) -> u64 {
        if y == 0 {
            return 0;
        }
        match (ty, rem) {
            (Wide::U64, false) => x / y,
            (Wide::U64, true) => x % y,
            (Wide::I64, false) => (x as i64).wrapping_div(y as i64) as u64,
            (Wide::I64, true) => (x as i64).wrapping_rem(y as i64) as u64,
        }
    }

    /// Exact integer `**`, wrapping. A negative `i64` exponent truncates the
    /// quotient toward zero as `/` does (0 but for a base of 1 or -1).
    fn wide_pow(x: u64, y: u64, ty: Wide) -> u64 {
        if ty == Wide::I64 && (y as i64) < 0 {
            return match x as i64 {
                1 => 1,
                -1 if y & 1 == 0 => 1,
                -1 => x,
                _ => 0,
            };
        }
        let (mut base, mut n, mut out) = (x, y, 1u64);
        while n != 0 {
            if n & 1 == 1 {
                out = out.wrapping_mul(base);
            }
            base = base.wrapping_mul(base);
            n >>= 1;
        }
        out
    }

    // ARITHMETIC handlers

    /// The operands of a binary operator, whose right one can be a number in the opcode itself.
    #[inline]
    fn pop_operands(&mut self, args: OpcodeArgs) -> (ScriptValue, ScriptValue) {
        let thread = self.bx.threads.cur();
        let b = if args.is_u32() {
            ScriptValue::from_f64(args.to_u32() as f64)
        } else {
            thread.pop_stack_resolved(&self.bx.heap)
        };
        (thread.pop_stack_resolved(&self.bx.heap), b)
    }

    /// Ends an operator whose result is the number `value`. The operators handle numbers inline
    /// and everything else in their `_other` half, so numbers do not pay for its frame.
    #[inline]
    fn push_number(&mut self, value: f64) {
        let thread = self.bx.threads.cur();
        thread.push_stack_unchecked(ScriptValue::from_f64_traced_nan(value, thread.trap.ip));
        thread.trap.goto_next();
    }

    pub(crate) fn handle_not(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        // `!` always negates truth conversion. The old f64 path did a bitwise
        // NOT (`!1` was 18446744073709551614, not false), so the result
        // depended on whether a number was stored as f64 or as u40.
        let v = self.bx.heap.cast_to_bool(value);
        self.bx
            .threads
            .cur()
            .push_stack_unchecked(ScriptValue::from_bool(!v));
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_neg(&mut self) {
        let value = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        if let Some(f) = value.as_number() {
            self.bx
                .threads
                .cur()
                .push_stack_unchecked(ScriptValue::from_f64(-f));
            self.bx.threads.cur().trap.goto_next();
            return;
        }
        if let Some(i) = self.bx.heap.pod_scalar_i64(value) {
            return self.push_wide(i.wrapping_neg() as u64, Wide::I64);
        }
        if let Some(v) = self.object_op(crate::vm::ScriptBinOp::Neg, value, NIL) {
            self.bx.threads.cur().push_stack_unchecked(v);
            self.bx.threads.cur().trap.goto_next();
            return;
        }
        let ip = self.bx.threads.cur_ref().trap.ip;
        let num = NumericValue::from_script_value_heap(&self.bx.heap, value, ip);
        let result = num.zip_f32(NumericValue::F64(-1.0), |a, b| a * b);
        self.bx
            .threads
            .cur()
            .push_stack_unchecked(result.to_script_value_heap(&mut self.bx.heap, &self.bx.code));
        self.bx.threads.cur().trap.goto_next();
    }

    /// A host's meaning for `a op b` (or `-a`, `b` nil) on its objects and on
    /// arrays (see `ScriptVmBase::object_op_hook`); `None` when no hook, no such
    /// operand, or the host declines.
    fn object_op(&mut self, op: crate::vm::ScriptBinOp, a: ScriptValue, b: ScriptValue) -> Option<ScriptValue> {
        let hook = self.bx.object_op_hook?;
        let is_hosted = |v: ScriptValue| v.as_object().is_some() || v.as_array().is_some();
        if !is_hosted(a) && !is_hosted(b) {
            return None;
        }
        let ip = self.bx.threads.cur_ref().trap.ip;
        let mut out = NIL;
        unsafe { (hook.call)(hook.data, &mut self.bx.heap, &op, a, b, ip, &mut out) }.then_some(out)
    }

    pub(crate) fn handle_add(&mut self, opargs: OpcodeArgs) {
        let (a, b) = self.pop_operands(opargs);
        // number + number is the hot case; string-like and number type tags
        // are disjoint so checking numbers first is order-neutral
        if let (Some(fa), Some(fb)) = (a.as_number(), b.as_number()) {
            return self.push_number(fa + fb);
        }
        self.add_other(a, b);
    }

    #[inline(never)]
    fn add_other(&mut self, a: ScriptValue, b: ScriptValue) {
        if self.wide_arith(a, b, |x, y, _| x.wrapping_add(y)) {
            return;
        }

        if a.is_string_like() || b.is_string_like() {
            let ptr = self.bx.heap.new_string_concat(a, b);
            if self.bx.heap.allocation_error_pending { return; }
            self.bx.threads.cur().push_stack_unchecked(ptr.into());
            self.bx.threads.cur().trap.goto_next();
            return;
        }

        if let Some(v) = self.object_op(crate::vm::ScriptBinOp::Add, a, b) {
            self.bx.threads.cur().push_stack_unchecked(v);
            self.bx.threads.cur().trap.goto_next();
            return;
        }

        let ip = self.bx.threads.cur_ref().trap.ip;
        let na = NumericValue::from_script_value_heap(&self.bx.heap, a, ip);
        let nb = NumericValue::from_script_value_heap(&self.bx.heap, b, ip);
        let result = na.zip_f32(nb, |x, y| x + y);
        self.bx
            .threads
            .cur()
            .push_stack_unchecked(result.to_script_value_heap(&mut self.bx.heap, &self.bx.code));
        self.bx.threads.cur().trap.goto_next();
    }

    // CONCAT handler

    pub(crate) fn handle_concat(&mut self) {
        let op1 = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let op2 = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let ptr = self.bx.heap.new_string_concat(op1, op2);
        if self.bx.heap.allocation_error_pending { return; }
        self.bx.threads.cur().push_stack_unchecked(ptr.into());
        self.bx.threads.cur().trap.goto_next();
    }

    // EQUALITY handlers

    pub(crate) fn handle_eq(&mut self) {
        self.handle_structural_equality(false);
    }

    pub(crate) fn handle_neq(&mut self) {
        self.handle_structural_equality(true);
    }

    /// Structural `==` / `!=`. Every unit of native comparison work charges
    /// one instruction of VM fuel, the hard deadline is sampled while the
    /// comparison runs, and `MAX_EQUALITY_WORK` caps a single comparison of a
    /// bounded evaluation.
    /// Exhaustion is an uncatchable bail, exactly like the instruction limit.
    fn handle_structural_equality(&mut self, negate: bool) {
        /// Work units between clock reads. A trivial comparison never
        /// touches the clock; a long one checks the hard deadline often.
        const DEADLINE_SAMPLE_UNITS: u32 = 256;
        let b = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let a = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let hard_deadline = self.bx.run_budget.as_ref()
            .map(|budget| budget.hard_deadline)
            .filter(|deadline| deadline.is_finite());
        let thread = self.bx.threads.cur();
        // A soft slice paces execution between opcodes. Only a hard bound caps comparison work.
        let real_limit = thread.instruction_limit_depth != 0;
        let maximum_work = if real_limit
            || hard_deadline.is_some()
            || self.bx.heap.has_allocation_budget()
        {
            crate::equality::MAX_EQUALITY_WORK
        } else {
            usize::MAX
        };
        let mut limit = crate::Limit::EqualityWork;
        let mut units_until_clock = DEADLINE_SAMPLE_UNITS;
        let result = self
            .bx
            .heap
            .deep_eq_bounded(a, b, maximum_work, || {
                if let Some(remaining) = thread.instruction_limit_remaining.as_mut() {
                    if *remaining == 0 && real_limit {
                        limit = crate::Limit::Fuel;
                        return false;
                    }
                    *remaining = remaining.wrapping_sub(1);
                }
                let Some(deadline) = hard_deadline else {
                    return true;
                };
                units_until_clock -= 1;
                if units_until_clock > 0 {
                    return true;
                }
                units_until_clock = DEADLINE_SAMPLE_UNITS;
                if crate::clock::monotonic_now() >= deadline {
                    limit = crate::Limit::Time;
                    return false;
                }
                true
            });
        match result {
            Some(equal) => {
                self.bx
                    .threads
                    .cur()
                    .push_stack_unchecked((equal != negate).into());
                self.bx.threads.cur().trap.goto_next();
            }
            None => {
                self.bx.poison_limit(limit);
                let error = script_err_limit!(
                    self.bx.threads.cur_ref().trap,
                    "script equality work, instruction, or time limit exceeded"
                );
                // Native work exhaustion is uncatchable just like VM fuel.
                self.drain_errors();
                self.bx
                    .threads
                    .cur()
                    .trap
                    .set_on(Some(ScriptTrapOn::Bail(error)));
            }
        }
    }

    pub(crate) fn handle_shallow_eq(&mut self) {
        let b = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let a = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        self.bx.threads.cur().push_stack_value((a == b).into());
        self.bx.threads.cur().trap.goto_next();
    }

    pub(crate) fn handle_shallow_neq(&mut self) {
        let b = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let a = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        self.bx.threads.cur().push_stack_unchecked((a != b).into());
        self.bx.threads.cur().trap.goto_next();
    }

    pub fn handle_f64_op<F>(&mut self, args: OpcodeArgs, f: F)
    where
        F: FnOnce(f64, f64) -> f64,
    {
        let ip = self.bx.threads.cur_ref().trap.ip;
        let fb = if args.is_u32() {
            args.to_u32() as f64
        } else {
            let b = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
            self.bx.heap.cast_to_f64(b, ip)
        };
        let a = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let fa = self.bx.heap.cast_to_f64(a, ip);
        self.bx
            .threads
            .cur()
            .push_stack_unchecked(ScriptValue::from_f64_traced_nan(f(fa, fb), ip));
        self.bx.threads.cur().trap.goto_next();
    }

    pub fn handle_fu64_op<F>(&mut self, args: OpcodeArgs, f: F)
    where
        F: FnOnce(u64, u64) -> u64,
    {
        self.handle_bits_op(args, f, None);
    }

    /// `>>`: arithmetic on an `i64` pod left operand (`-8i64 >> 1u64` is
    /// `-4`), logical on everything else.
    pub(crate) fn handle_shr(&mut self, args: OpcodeArgs) {
        let shr = |a: u64, b: u64| u32::try_from(b).ok().and_then(|b| a.checked_shr(b)).unwrap_or(0);
        let sar = |a: i64, b: u64| u32::try_from(b).ok().and_then(|b| a.checked_shr(b)).unwrap_or(a >> 63);
        self.handle_bits_op(args, shr, Some(sar));
    }

    /// `&`, `|`, `^`, `<<`, `>>`. With a `u64` or `i64` pod operand the
    /// operation is exact on all 64 bits and its result a pod of that type
    /// (`u64` wins over `i64`); otherwise the plain f64 path.
    fn handle_bits_op<F>(&mut self, args: OpcodeArgs, f: F, signed: Option<fn(i64, u64) -> i64>)
    where
        F: FnOnce(u64, u64) -> u64,
    {
        let ip = self.bx.threads.cur_ref().trap.ip;
        let b = if args.is_u32() {
            ScriptValue::from_f64(args.to_u32() as f64)
        } else {
            self.bx.threads.cur().pop_stack_resolved(&self.bx.heap)
        };
        let a = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let (wa, wb) = (self.wide_pod(a).map(|w| w.1), self.wide_pod(b).map(|w| w.1));
        if wa.is_some() || wb.is_some() {
            let ty = if wa == Some(Wide::U64) || wb == Some(Wide::U64) { Wide::U64 } else { Wide::I64 };
            // `>>` takes its signedness from the left operand: `(-8i64) >> 1u64` is `-4i64`.
            let ty = if signed.is_some() { wa.unwrap_or(ty) } else { ty };
            let bits = |vm: &Self, v: ScriptValue| match vm.exact_int(v) {
                Some(i) => i as u64,
                None => vm.bx.heap.cast_to_f64(v, ip) as u64,
            };
            let (ua, ub) = (bits(self, a), bits(self, b));
            let out = match (signed, ty) {
                (Some(sf), Wide::I64) => sf(ua as i64, ub) as u64,
                _ => f(ua, ub),
            };
            return self.push_wide(out, ty);
        }
        let ub = self.bx.heap.cast_to_f64(b, ip) as u64;
        let ua = self.bx.heap.cast_to_f64(a, ip) as u64;
        self.bx
            .threads
            .cur()
            .push_stack_unchecked(ScriptValue::from_f64_traced_nan(f(ua, ub) as f64, ip));
        self.bx.threads.cur().trap.goto_next();
    }

    pub fn handle_f64_cmp_op<F>(&mut self, args: OpcodeArgs, f: F)
    where
        F: FnOnce(f64, f64) -> bool,
    {
        let (a, b) = self.pop_operands(args);
        let result = match (a.as_number(), b.as_number()) {
            (Some(fa), Some(fb)) => f(fa, fb),
            _ => self.compare_other(a, b, f),
        };
        let thread = self.bx.threads.cur();
        thread.push_stack_unchecked(ScriptValue::from_bool(result));
        thread.trap.goto_next();
    }

    #[inline(never)]
    fn compare_other<F>(&mut self, a: ScriptValue, b: ScriptValue, f: F) -> bool
    where
        F: FnOnce(f64, f64) -> bool,
    {
        let ip = self.bx.threads.cur_ref().trap.ip;
        // A wide pod against a whole number compares exactly: the ordering,
        // as -1, 0 or 1 against 0, decides `<`, `>`, `<=` and `>=` alike.
        if self.wide_pod(a).is_some() || self.wide_pod(b).is_some() {
            if let (Some(x), Some(y)) = (self.exact_int(a), self.exact_int(b)) {
                let order = x.cmp(&y) as i8 as f64;
                return f(order, 0.0);
            }
        }
        let fb = self.bx.heap.cast_to_f64(b, ip);
        let fa = self.bx.heap.cast_to_f64(a, ip);
        f(fa, fb)
    }

    pub fn handle_mul(&mut self, args: OpcodeArgs) {
        let (a, b) = self.pop_operands(args);
        if let (Some(fa), Some(fb)) = (a.as_number(), b.as_number()) {
            return self.push_number(fa * fb);
        }
        self.mul_other(a, b);
    }

    #[inline(never)]
    fn mul_other(&mut self, a: ScriptValue, b: ScriptValue) {
        if self.wide_arith(a, b, |x, y, _| x.wrapping_mul(y)) {
            return;
        }

        if let Some(v) = self.object_op(crate::vm::ScriptBinOp::Mul, a, b) {
            self.bx.threads.cur().push_stack_unchecked(v);
            self.bx.threads.cur().trap.goto_next();
            return;
        }

        let ip = self.bx.threads.cur_ref().trap.ip;
        let na = NumericValue::from_script_value_heap(&self.bx.heap, a, ip);
        let nb = NumericValue::from_script_value_heap(&self.bx.heap, b, ip);
        let result = na.multiply(nb);
        self.bx
            .threads
            .cur()
            .push_stack_unchecked(result.to_script_value_heap(&mut self.bx.heap, &self.bx.code));
        self.bx.threads.cur().trap.goto_next();
    }

    /// `a ** b`, the value of `pow(a, b)`: the same on every platform.
    pub(crate) fn handle_pow(&mut self, args: OpcodeArgs) {
        let b = if args.is_u32() {
            ScriptValue::from_f64(args.to_u32() as f64)
        } else {
            self.bx.threads.cur().pop_stack_resolved(&self.bx.heap)
        };
        let a = self.bx.threads.cur().pop_stack_resolved(&self.bx.heap);
        let ip = self.bx.threads.cur_ref().trap.ip;

        if let (Some(fa), Some(fb)) = (a.as_number(), b.as_number()) {
            let v = makepad_math::deterministic_f64::pow(fa, fb);
            self.bx.threads.cur().push_stack_unchecked(ScriptValue::from_f64_traced_nan(v, ip));
            self.bx.threads.cur().trap.goto_next();
            return;
        }

        if self.wide_arith(a, b, Self::wide_pow) {
            return;
        }

        if let Some(v) = self.object_op(crate::vm::ScriptBinOp::Pow, a, b) {
            self.bx.threads.cur().push_stack_unchecked(v);
            self.bx.threads.cur().trap.goto_next();
            return;
        }

        let na = NumericValue::from_script_value_heap(&self.bx.heap, a, ip);
        let nb = NumericValue::from_script_value_heap(&self.bx.heap, b, ip);
        let result = na.zip_num(nb, makepad_math::deterministic::pow, makepad_math::deterministic_f64::pow);
        self.bx
            .threads
            .cur()
            .push_stack_unchecked(result.to_script_value_heap(&mut self.bx.heap, &self.bx.code));
        self.bx.threads.cur().trap.goto_next();
    }

    /// Integer `/` and `%` on typed integer scalars and `ivec`/`uvec` pods,
    /// truncating toward zero like GLSL, HLSL, MSL and WGSL. `None` when the
    /// operands are not integer-typed, so the float path handles them. A zero
    /// divisor gives 0 (the GPU result is undefined; the VM must not panic),
    /// as the float path's `zip_f32` division does.
    pub(crate) fn int_div_rem(&mut self, a: ScriptValue, b: ScriptValue, rem: bool) -> Option<ScriptValue> {
        struct Op { lanes: [u32; 4], signed: bool, vec: Option<ScriptPodVec>, typed: bool }
        let read = |heap: &ScriptHeap, v: ScriptValue| -> Option<Op> {
            if let Some(i) = v.as_i32() {
                return Some(Op { lanes: [i as u32, 0, 0, 0], signed: true, vec: None, typed: true });
            }
            if let Some(u) = v.as_u32() {
                return Some(Op { lanes: [u, 0, 0, 0], signed: false, vec: None, typed: true });
            }
            if let Some(pod) = v.as_pod() {
                let data = &heap.pods[pod];
                if let ScriptPodTy::Vec(vt) = &heap.pod_types[data.ty.index as usize].ty {
                    let signed = match vt {
                        ScriptPodVec::Vec2i | ScriptPodVec::Vec3i | ScriptPodVec::Vec4i => true,
                        ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => false,
                        _ => return None,
                    };
                    let mut lanes = [0u32; 4];
                    lanes[..vt.dims()].copy_from_slice(&data.data[..vt.dims()]);
                    return Some(Op { lanes, signed, vec: Some(*vt), typed: true });
                }
                return None;
            }
            // An untyped whole number counts as an integer beside a typed one.
            let f = v.as_number()?;
            if f.fract() != 0.0 || f.abs() > 2147483647.0 {
                return None;
            }
            Some(Op { lanes: [f as i32 as u32, 0, 0, 0], signed: true, vec: None, typed: false })
        };
        let (oa, ob) = (read(&self.bx.heap, a)?, read(&self.bx.heap, b)?);
        if !oa.typed && !ob.typed {
            return None;
        }
        let n = match (oa.vec, ob.vec) {
            (Some(x), Some(y)) => {
                if x.dims() != y.dims() || oa.signed != ob.signed {
                    return None;
                }
                x.dims()
            }
            (Some(x), None) => x.dims(),
            (None, Some(y)) => y.dims(),
            (None, None) => 1,
        };
        // A bare number takes the signedness of the typed operand.
        let signed = if oa.typed { oa.signed } else { ob.signed };
        let lane = |o: &Op, i: usize| if o.vec.is_some() { o.lanes[i] } else { o.lanes[0] };
        let calc = |x: u32, y: u32| -> u32 {
            if y == 0 {
                0
            } else if signed {
                let (x, y) = (x as i32, y as i32);
                (if rem { x.wrapping_rem(y) } else { x.wrapping_div(y) }) as u32
            } else if rem {
                x % y
            } else {
                x / y
            }
        };
        let mut out = [0u32; 4];
        for i in 0..n {
            out[i] = calc(lane(&oa, i), lane(&ob, i));
        }
        match oa.vec.or(ob.vec) {
            None => Some(if signed { ScriptValue::from_i32(out[0] as i32) } else { ScriptValue::from_u32(out[0]) }),
            Some(vt) => {
                let pod = self.bx.heap.new_pod(vt.builtin(&self.bx.code.builtins.pod));
                self.bx.heap.pods[pod].data[..n].copy_from_slice(&out[..n]);
                Some(pod.into())
            }
        }
    }

    pub(crate) fn handle_mod(&mut self, args: OpcodeArgs) {
        let (a, b) = self.pop_operands(args);
        // Two f64s are never typed integers, which divide as such below.
        if let (Some(fa), Some(fb)) = (a.as_f64(), b.as_f64()) {
            return self.push_number(fa % fb);
        }
        self.mod_other(a, b);
    }

    #[inline(never)]
    fn mod_other(&mut self, a: ScriptValue, b: ScriptValue) {
        if self.wide_arith(a, b, |x, y, ty| Self::wide_div_rem(x, y, ty, true)) {
            return;
        }
        if let Some(v) = self.int_div_rem(a, b, true) {
            self.bx.threads.cur().push_stack_unchecked(v);
            self.bx.threads.cur().trap.goto_next();
            return;
        }
        if let Some(v) = self.object_op(crate::vm::ScriptBinOp::Mod, a, b) {
            self.bx.threads.cur().push_stack_unchecked(v);
            self.bx.threads.cur().trap.goto_next();
            return;
        }
        let ip = self.bx.threads.cur_ref().trap.ip;
        let (fa, fb) = (self.bx.heap.cast_to_f64(a, ip), self.bx.heap.cast_to_f64(b, ip));
        self.bx.threads.cur().push_stack_unchecked(ScriptValue::from_f64_traced_nan(fa % fb, ip));
        self.bx.threads.cur().trap.goto_next();
    }

    pub fn handle_div(&mut self, args: OpcodeArgs) {
        let (a, b) = self.pop_operands(args);
        // Two f64s are never typed integers, which divide as such below.
        if let (Some(fa), Some(fb)) = (a.as_f64(), b.as_f64()) {
            return self.push_number(fa / fb);
        }
        self.div_other(a, b);
    }

    #[inline(never)]
    fn div_other(&mut self, a: ScriptValue, b: ScriptValue) {
        if self.wide_arith(a, b, |x, y, ty| Self::wide_div_rem(x, y, ty, false)) {
            return;
        }

        if let Some(v) = self.int_div_rem(a, b, false) {
            self.bx.threads.cur().push_stack_unchecked(v);
            self.bx.threads.cur().trap.goto_next();
            return;
        }

        if let (Some(fa), Some(fb)) = (a.as_number(), b.as_number()) {
            let ip = self.bx.threads.cur_ref().trap.ip;
            self.bx
                .threads
                .cur()
                .push_stack_unchecked(ScriptValue::from_f64_traced_nan(fa / fb, ip));
            self.bx.threads.cur().trap.goto_next();
            return;
        }

        if let Some(v) = self.object_op(crate::vm::ScriptBinOp::Div, a, b) {
            self.bx.threads.cur().push_stack_unchecked(v);
            self.bx.threads.cur().trap.goto_next();
            return;
        }

        let ip = self.bx.threads.cur_ref().trap.ip;
        let na = NumericValue::from_script_value_heap(&self.bx.heap, a, ip);
        let nb = NumericValue::from_script_value_heap(&self.bx.heap, b, ip);
        let result = na.zip_f32(nb, |x, y| if y != 0.0 { x / y } else { 0.0 });
        self.bx
            .threads
            .cur()
            .push_stack_unchecked(result.to_script_value_heap(&mut self.bx.heap, &self.bx.code));
        self.bx.threads.cur().trap.goto_next();
    }

    pub fn handle_sub(&mut self, args: OpcodeArgs) {
        let (a, b) = self.pop_operands(args);
        if let (Some(fa), Some(fb)) = (a.as_number(), b.as_number()) {
            return self.push_number(fa - fb);
        }
        self.sub_other(a, b);
    }

    #[inline(never)]
    fn sub_other(&mut self, a: ScriptValue, b: ScriptValue) {
        if self.wide_arith(a, b, |x, y, _| x.wrapping_sub(y)) {
            return;
        }

        if let Some(v) = self.object_op(crate::vm::ScriptBinOp::Sub, a, b) {
            self.bx.threads.cur().push_stack_unchecked(v);
            self.bx.threads.cur().trap.goto_next();
            return;
        }

        let ip = self.bx.threads.cur_ref().trap.ip;
        let na = NumericValue::from_script_value_heap(&self.bx.heap, a, ip);
        let nb = NumericValue::from_script_value_heap(&self.bx.heap, b, ip);
        let result = na.zip_f32(nb, |x, y| x - y);
        self.bx
            .threads
            .cur()
            .push_stack_unchecked(result.to_script_value_heap(&mut self.bx.heap, &self.bx.code));
        self.bx.threads.cur().trap.goto_next();
    }
}
