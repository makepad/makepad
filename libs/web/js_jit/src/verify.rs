//! Operand-stack dataflow. An instruction has one input height even if reached
//! from an exception handler or an OSR edge. All slot offsets are proved here.
use makepad_js::bytecode::{ConstEntry, FuncKind, FunctionBytecode, Op};
use makepad_js::JsValue;

pub(crate) const UNREACHABLE: u16 = u16::MAX;

pub(crate) struct Layout {
    pub ops: Box<[Op]>,
    pub heights: Box<[u16]>,
    pub entries: Box<[bool]>,
    pub locals: u16,
    pub slots: usize,
    pub ic_count: usize,
    constants: Vec<(u32, JsValue)>,
}

pub(crate) fn constant(code: &FunctionBytecode, i: u32) -> Option<JsValue> {
    Some(match code.consts.get(i as usize)? {
        ConstEntry::Num(x) => JsValue::from_f64(*x),
        ConstEntry::Str(x) => JsValue::from_str_id(*x),
        ConstEntry::BigInt(x) => JsValue::from_bigint(*x),
        ConstEntry::RegExp(_) => return None,
    })
}

pub(crate) fn branch(op: Op) -> Option<u32> {
    use Op::*;
    match op {
        Jump(t)
        | JumpBack(t)
        | JumpIfFalse(t)
        | JumpIfTrue(t)
        | JumpIfNullish(t)
        | JumpIfNotNullish(t)
        | JumpIfNotUndefined(t)
        | LtJumpIfFalse(t)
        | LeJumpIfFalse(t)
        | GtJumpIfFalse(t)
        | GeJumpIfFalse(t)
        | StrictEqJumpIfFalse(t)
        | StrictNeqJumpIfFalse(t)
        | ForInNext(t) => Some(t),
        _ => None,
    }
}

// (operands required, operands produced), including peeks and results left in place.
fn effect(op: Op) -> Option<(usize, usize)> {
    use Op::*;
    Some(match op {
        PushConst(_) | PushI32(_) | PushUndefined | PushNull | PushTrue | PushFalse | PushHole | PushThis
        | PushThisRaw | PushNewTarget | PushClosure | GetLocal(_) | GetLocalCheckTdz(_) | GetUpvalue(_)
        | GetUpvalueRaw(_) | GetGlobal(_) | GetGlobalIC(_) | NewObject | MakeClosure(_) | GetLocalPropIC(..)
        | GetLocalElem(..) | ResolveGlobal(_) | DeleteGlobal(_) | TypeofGlobal(_) | BuildArguments(_) | RestArgs(_)
        | PushKey(_) | NewRegExp(_) | TaggedTemplate(_) => (0, 1),
        GetLocal2(..) => (0, 2),
        Pop
        | SetLocalPop(_)
        | JumpIfFalse(_)
        | JumpIfTrue(_)
        | JumpIfNullish(_)
        | JumpIfNotNullish(_)
        | JumpIfNotUndefined(_)
        | Return
        | Throw => (1, 0),
        Dup | GetMethodIC(_) | GetIterator => (1, 2),
        Dup2 | IteratorNext => (2, 4),
        Swap | ToElemKey | SetHome => (2, 2),
        Nop
        | CloseUpvalue(_)
        | IncLocal(_)
        | DecLocal(_)
        | CheckFuel
        | Jump(_)
        | JumpBack(_)
        | PushCatch(_)
        | PushFinally(_)
        | PopTry
        | ThrowInvalidLhs
        | ThrowConstAssign(_)
        | DeclareGlobal(..)
        | DeclareGlobalVar(..)
        | DeclareGlobalAnnexB(_) => (0, 0),
        SetLocal(_) | SetLocalCheckTdz(_) | SetUpvalue(_) | InitUpvalue(_) | SetGlobal(_) | SetGlobalIC(_)
        | CheckThis | GetProp(_) | GetPropIC(_) | DeleteProp(_) | Neg | Pos | Inc | Dec | BitNot | Not | ToNumeric
        | Typeof | AddI32(_) | SubI32(_) | AddLocal(_) | SubLocal(_) | CheckDefined | CheckIteratorObject
        | ToString | ToPropertyKey | ToObject | BigIntFromStr | ForInInit | InitGlobal(_) | ArrayPushHole
        | StoreAnnexBGlobal(_) => (1, 1),
        Add | Sub | Mul | Div | Rem | Pow | BitAnd | BitOr | BitXor | Shl | Shr | UShr | Eq | Neq | StrictEq
        | StrictNeq | Lt | Le | Gt | Ge | In | Instanceof | DefineProp(..) | DefinePropIC(..) | DefineGetter(_)
        | DefineSetter(_) | DefineMethod(..) | SetProp(_) | SetPropIC(_) | SetGlobalResolved(_) | GetElem
        | DeleteElem | SetPrototype | ArrayPush | ArraySpread | IteratorRest => (2, 1),
        SetElem | DefineComputedMethod(_) | DefineComputedProp(_) => (3, 1),
        NewArray(n) => (n as usize, 1),
        Call(n) | TailCall(n) | Construct(n) => (n as usize + 2, 1),
        AddLocalPop(_)
        | LtJumpIfFalse(_)
        | LeJumpIfFalse(_)
        | GtJumpIfFalse(_)
        | GeJumpIfFalse(_)
        | StrictEqJumpIfFalse(_)
        | StrictNeqJumpIfFalse(_) => (2, 0),
        ForInNext(_) => (3, 2),
        _ => return None,
    })
}

fn eligible(code: &FunctionBytecode) -> bool {
    !code.ops.is_empty()
        && code.ops.len() <= 4096
        && code.local_count >= code.param_count
        && code.local_count <= 1024
        && !code.is_generator()
        && !code.is_async()
        && code.kind != FuncKind::DerivedConstructor
        && code.eval_sites().is_empty()
        && code.dynamic_vars().is_empty()
        && code.strict_ranges().is_empty()
}

impl Layout {
    pub(crate) fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.ops)
            + std::mem::size_of_val(&*self.heights)
            + std::mem::size_of_val(&*self.entries)
            + self.constants.capacity() * std::mem::size_of::<(u32, JsValue)>()
    }

    pub fn matches(&self, code: &FunctionBytecode) -> bool {
        eligible(code)
            && self.locals == code.local_count
            && self.ic_count == code.ic_atoms.len()
            && self.ops == code.ops
            && self.constants.iter().all(|&(i, v)| constant(code, i) == Some(v))
    }

    pub fn verify(code: &FunctionBytecode) -> Option<Self> {
        use Op::*;
        if !eligible(code) {
            return None;
        }
        let n = code.ops.len();
        let mut constants = Vec::new();
        let mut entries = vec![false; n];
        entries[0] = true;
        for &op in &code.ops {
            effect(op)?;
            let local = |i| i < code.local_count;
            let ic = |i: u16| (i as usize) < code.ic_atoms.len();
            match op {
                GetLocal(i) | SetLocal(i) | SetLocalPop(i) | IncLocal(i) | DecLocal(i) | GetLocalCheckTdz(i)
                | SetLocalCheckTdz(i) | AddLocal(i) | SubLocal(i) | AddLocalPop(i)
                    if !local(i) =>
                {
                    return None
                }
                GetLocal2(a, b) | GetLocalElem(a, b) if !local(a) || !local(b) => return None,
                GetLocalPropIC(s, i) if !local(s) || !ic(i) => return None,
                GetPropIC(i) | GetMethodIC(i) | SetPropIC(i) | DefinePropIC(i, _) | GetGlobalIC(i) | SetGlobalIC(i)
                    if !ic(i) =>
                {
                    return None
                }
                GetUpvalue(i) | GetUpvalueRaw(i) | SetUpvalue(i) | InitUpvalue(i)
                    if i as usize >= code.upvalue_descs.len() =>
                {
                    return None
                }
                PushConst(i) => constants.push((i, constant(code, i)?)),
                JumpBack(t) => *entries.get_mut(t as usize)? = true,
                _ => {}
            }
        }
        let (heights, slots) = stack_heights(&code.ops, code.local_count)?;
        Some(Self {
            ops: code.ops.clone(),
            heights: heights.into(),
            entries: entries.into(),
            locals: code.local_count,
            slots,
            ic_count: code.ic_atoms.len(),
            constants,
        })
    }
}

fn stack_heights(ops: &[Op], locals: u16) -> Option<(Vec<u16>, usize)> {
    use Op::*;
    if ops.is_empty() {
        return None;
    }
    let mut heights = vec![UNREACHABLE; ops.len()];
    // A handler stack is a linked list of push PCs. heights[push] is the saved
    // height and handlers[push] is its parent. Edges share immutable prefixes,
    // keeping even deeply nested regions linear in the number of instructions.
    let mut handlers = vec![UNREACHABLE; ops.len()];
    let mut work = vec![0];
    heights[0] = 0;
    let mut slots = locals as usize;
    while let Some(pc) = work.pop() {
        let op = ops[pc];
        let h = heights[pc] as usize;
        let (take, put) = effect(op)?;
        let prefix = h.checked_sub(take)?;
        let after = prefix.checked_add(put)?;
        let mut handler = handlers[pc];
        if handler != UNREACHABLE && prefix < usize::from(heights[handler as usize]) {
            return None;
        }
        let parent = handlers.get(handler as usize).copied();
        let mut edge = |dest: usize, height: usize, top: u16| {
            slots = slots.max(locals as usize + height);
            if slots > 1024 {
                return None;
            }
            let old = heights.get_mut(dest)?;
            if *old == UNREACHABLE {
                *old = height as u16;
                handlers[dest] = top;
                work.push(dest);
            }
            (*old as usize == height && handlers[dest] == top).then_some(())
        };
        if let Some(t) = branch(op) {
            edge(t as usize, if matches!(op, ForInNext(_)) { prefix } else { after }, handler)?;
        }
        match op {
            PushCatch(t) | PushFinally(t) => {
                let extra = if matches!(op, PushCatch(_)) { 1 } else { 2 };
                edge(t as usize, h + extra, handler)?;
                handler = u16::try_from(pc).ok()?;
            }
            PopTry => handler = parent?,

            Return | Throw | ThrowInvalidLhs | ThrowConstAssign(_) | Jump(_) | JumpBack(_) => continue,
            _ => {}
        }
        edge(pc + 1, after, handler)?;
    }
    Some((heights, slots))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Op::*;

    #[test]
    fn verify_handler_and_for_in_edges_and_reject_inconsistent_frames() {
        let ops = [PushFinally(4), PushCatch(6), PushUndefined, Return, Pop, Return, Return];
        let (heights, slots) = stack_heights(&ops, 2).unwrap();
        assert_eq!(heights, [0, 0, 0, 1, 2, 1, 1]);
        assert_eq!(slots, 4);

        let ops = [PushNull, PushNull, PushI32(0), ForInNext(6), Pop, Return, PushNull, Return];
        assert_eq!(stack_heights(&ops, 0).unwrap().0, [0, 1, 2, 3, 2, 1, 0, 1]);
        assert!(stack_heights(&[PushTrue, JumpIfTrue(3), PushTrue, PushTrue, Return], 0).is_none());
        assert!(stack_heights(&[JumpBack(1)], 0).is_none());
        assert!(stack_heights(&[Dup2, Return], 0).is_none());
        assert!(stack_heights(&[PushTrue, Return], 1024).is_none());
        assert!(stack_heights(&[PopTry, PushTrue, Return], 0).is_none(), "unmatched PopTry");
        let protected = [PushTrue, PushCatch(5), Pop, PopTry, ThrowInvalidLhs, Return];
        assert!(stack_heights(&protected, 0).is_none(), "consumed the handler's saved prefix");
        let merge = [PushTrue, JumpIfTrue(3), PushCatch(5), PushTrue, Return, Return];
        assert!(stack_heights(&merge, 0).is_none(), "equal operand heights with different handlers");
    }
}
