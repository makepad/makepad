//! An integer match reaches the shared IR as a chain of equality branches.
use super::*;

fn label(f: &IrFunction, condition: ExprId) -> Option<(LocalId, u32)> {
    let ExprKind::Binary(BinOp::Eq,a,b) = f.exprs[condition as usize].kind else { return None };
    let ExprKind::Local(l) = f.exprs[a as usize].kind else { return None };
    let value = match f.exprs[b as usize].kind {
        ExprKind::Lit(IrLit::I32(i)) if f.ty_of(a) == TY_I32 => i as u32,
        ExprKind::Lit(IrLit::U32(u)) if f.ty_of(a) == TY_U32 => u,
        _ => return None,
    };
    Some((l,value))
}

impl Emitter<'_> {
    pub(super) fn emit_switch(&mut self, stmt: &Stmt) -> Result<bool> {
        // A break in an arm must keep targeting its original loop.
        if !self.loops.is_empty() { return Ok(false); }
        let Stmt::If(c,yes,no) = stmt else { return Ok(false); };
        let Some((l,first)) = label(self.f,*c) else { return Ok(false); };
        let mut arms = vec![(first,yes)];
        let mut seen = std::collections::HashSet::from([first]);
        let mut other = no;
        while let [Stmt::If(c,yes,no)] = other.as_slice() {
            let Some((next,val)) = label(self.f,*c) else { break; };
            if next != l || !seen.insert(val) { break; }
            arms.push((val,yes));
            other = no;
        }
        if arms.len() < 2 { return Ok(false); }
        let selector = self.locals[l as usize].rows(self.m,self.f.locals[l as usize].ty)?[0];
        self.op(op::SWITCH,&[selector.src()]);
        for (val,body) in arms {
            self.op(op::CASE,&[Operand::literal(val)]);
            self.stmts(body)?;
            self.op(op::BREAK,&[]);
        }
        if !other.is_empty() {
            self.op(op::DEFAULT,&[]);
            self.stmts(other)?;
            self.op(op::BREAK,&[]);
        }
        self.op(op::ENDSWITCH,&[]);
        Ok(true)
    }
}
