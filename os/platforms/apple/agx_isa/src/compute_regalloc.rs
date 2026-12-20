// SPDX-License-Identifier: MIT OR Apache-2.0
//! Registers stay occupied while any local, expression or address refers to them.
//! Contiguous transfers require a free run, and compact logic only sees r0..r63.
use apple_agx::apple9::{compute_isa::Source, isa::APPLE9_GPR_COUNT};
use std::rc::Rc;

#[derive(Clone)]
pub(super) struct Reg(Rc<u8>);

impl Reg {
    pub fn id(&self) -> u8 { *self.0 }

    // The file retains one reference to recycle the allocation.
    fn in_use(&self) -> bool { Rc::strong_count(&self.0) > 1 }

    pub fn shared(&self) -> bool { Rc::strong_count(&self.0) > 2 }

    pub fn src(&self) -> Source {
        // A value can be used again after reconvergence, even on a different arm.
        Source { reg: self.id(), live: true }
    }
}

#[derive(Default)]
pub(super) struct Registers {
    slots: Vec<Reg>,
}

impl Registers {
    pub fn count(&self) -> u32 { self.slots.len() as u32 }

    pub fn one(&mut self) -> Result<Reg, String> {
        let i = self.start(1)?;
        Ok(self.take(i))
    }

    pub fn span(&mut self, n: u8) -> Result<Vec<Reg>, String> {
        let i = self.start(n)?;
        Ok((i..i + n).map(|j| self.take(j)).collect())
    }

    fn start(&mut self, n: u8) -> Result<u8, String> {
        let mut free = 0;
        for i in 0..APPLE9_GPR_COUNT {
            if self.slots.get(i as usize).is_some_and(Reg::in_use) {
                free = 0;
            } else {
                free += 1;
                if free == n { return Ok(i + 1 - n) }
            }
        }
        Err(format!("Apple9 needs {n} contiguous GPRs, compute spills are unverified"))
    }

    fn take(&mut self, i: u8) -> Reg {
        if i as usize == self.slots.len() { self.slots.push(Reg(Rc::new(i))); }
        self.slots[i as usize].clone()
    }
}

/// Last statement in the declaring block that touches each local. A use
/// inside a loop keeps the value alive up to the end of the entire loop.
pub(super) fn last_uses(f: &makepad_shader::shader_ir::IrFunction) -> Vec<usize> {
    use makepad_shader::shader_ir::*;
    struct Uses {
        depth: Vec<usize>,
        last: Vec<usize>,
        path: Vec<usize>,
        pending: Vec<ExprId>,
    }
    impl Uses {
        fn block(&mut self, f: &IrFunction, body: &[Stmt]) {
            for (i, stmt) in body.iter().enumerate() {
                self.path.push(i);
                match stmt {
                    Stmt::Local(l, e) => {
                        self.depth[*l as usize] = self.path.len() - 1;
                        self.last[*l as usize] = i;
                        self.pending.push(*e);
                    }
                    Stmt::Assign(a, b) | Stmt::CompoundAssign(a, _, b) | Stmt::For(_, a, b, _) =>
                        self.pending.extend([*a, *b]),
                    Stmt::Expr(e) | Stmt::Return(e) | Stmt::If(e, ..) => self.pending.push(*e),
                    _ => {}
                }
                while let Some(e) = self.pending.pop() {
                    if e == NO_EXPR { continue }
                    let kind = &f.exprs[e as usize].kind;
                    if let ExprKind::Local(l) = *kind {
                        self.last[l as usize] = self.path[self.depth[l as usize]];
                    }
                    expr_children(kind, &mut self.pending);
                }
                match stmt {
                    Stmt::For(_, _, _, inner) | Stmt::Loop(inner) => self.block(f, inner),
                    Stmt::If(_, yes, no) => {
                        self.block(f, yes);
                        self.block(f, no);
                    }
                    _ => {}
                }
                self.path.pop();
            }
        }
    }
    let mut uses = Uses {
        depth: vec![0; f.locals.len()], last: vec![0; f.locals.len()],
        path: Vec::new(), pending: Vec::new(),
    };
    uses.block(f, &f.body);
    uses.last
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_allocation_respects_aliases_and_the_hardware_limit() {
        let mut regs = Registers::default();
        let all = regs.span(APPLE9_GPR_COUNT).unwrap();
        let keep = all[1].clone();
        assert!(regs.one().is_err());
        drop(all);
        let four = regs.span(4).unwrap();
        assert_eq!(four[0].id(), 2);
        drop(keep);
        let pair = regs.span(2).unwrap();
        assert_eq!((pair[0].id(), pair[1].id()), (0, 1));
        assert_eq!(regs.count(), u32::from(APPLE9_GPR_COUNT));
    }
}
