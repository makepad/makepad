//! Register leaves carried between lowering operations. RIR owns its operand vectors separately.
use super::VReg;
use std::ops::{Deref, DerefMut};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SmallVRegs(Storage);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Storage {
    #[default]
    Empty,
    One([VReg; 1]),
    Two([VReg; 2]),
    Three([VReg; 3]),
    // A thin pointer leaves room for three inline registers beside the discriminant.
    Many(Box<Vec<VReg>>),
}

const _: () = assert!(std::mem::size_of::<SmallVRegs>() <= 16);

impl SmallVRegs {
    pub fn single(v: VReg) -> Self {
        Self(Storage::One([v]))
    }

    pub fn pair(a: VReg, b: VReg) -> Self {
        Self(Storage::Two([a, b]))
    }

    pub fn from_vec(regs: Vec<VReg>) -> Self {
        match regs.as_slice() {
            [] => Self::default(),
            &[a] => Self::single(a),
            &[a, b] => Self::pair(a, b),
            &[a, b, c] => Self(Storage::Three([a, b, c])),
            _ => Self(Storage::Many(Box::new(regs))),
        }
    }

    pub fn into_vec(self) -> Vec<VReg> {
        match self.0 {
            Storage::Many(v) => *v,
            _ => self.as_slice().to_vec(),
        }
    }

    pub fn as_slice(&self) -> &[VReg] {
        match &self.0 {
            Storage::Empty => &[],
            Storage::One(v) => v,
            Storage::Two(v) => v,
            Storage::Three(v) => v,
            Storage::Many(v) => v,
        }
    }

    pub fn push(&mut self, v: VReg) {
        self.0 = match &mut self.0 {
            Storage::Empty => Storage::One([v]),
            Storage::One([a]) => Storage::Two([*a, v]),
            Storage::Two([a, b]) => Storage::Three([*a, *b, v]),
            Storage::Three([a, b, c]) => Storage::Many(Box::new(vec![*a, *b, *c, v])),
            Storage::Many(regs) => return regs.push(v),
        };
    }

    pub(super) fn truncate(&mut self, len: usize) {
        if len >= self.len() { return }
        self.0 = match self.as_slice()[..len] {
            [] => Storage::Empty,
            [a] => Storage::One([a]),
            [a, b] => Storage::Two([a, b]),
            [a, b, c] => Storage::Three([a, b, c]),
            _ => {
                if let Storage::Many(v) = &mut self.0 { v.truncate(len); }
                return;
            }
        };
    }

    pub fn pop(&mut self) -> Option<VReg> {
        let v = *self.last()?;
        self.truncate(self.len() - 1);
        Some(v)
    }

    pub(super) fn insert(&mut self, i: usize, v: VReg) {
        assert!(i <= self.len());
        self.push(v);
        self[i..].rotate_right(1);
    }
}

impl Deref for SmallVRegs {
    type Target = [VReg];
    fn deref(&self) -> &[VReg] { self.as_slice() }
}

impl DerefMut for SmallVRegs {
    fn deref_mut(&mut self) -> &mut [VReg] {
        match &mut self.0 {
            Storage::Empty => &mut [],
            Storage::One(v) => v,
            Storage::Two(v) => v,
            Storage::Three(v) => v,
            Storage::Many(v) => v,
        }
    }
}

impl Extend<VReg> for SmallVRegs {
    fn extend<I: IntoIterator<Item = VReg>>(&mut self, regs: I) {
        for v in regs { self.push(v); }
    }
}

impl FromIterator<VReg> for SmallVRegs {
    fn from_iter<I: IntoIterator<Item = VReg>>(regs: I) -> Self {
        let mut v = Self::default();
        v.extend(regs);
        v
    }
}

impl<'a> IntoIterator for &'a SmallVRegs {
    type Item = &'a VReg;
    type IntoIter = std::slice::Iter<'a, VReg>;
    fn into_iter(self) -> Self::IntoIter { self.iter() }
}

#[test]
fn lower_val_small_vregs_zero_alloc_for_3_leaves() {
    assert!(std::mem::size_of::<SmallVRegs>() <= 16);
    let input = [VReg(7), VReg(9), VReg(1), VReg(4), VReg(0)];
    let mut regs = SmallVRegs::default();
    for n in 0..=input.len() {
        let copy = regs.clone();
        assert_eq!(copy, SmallVRegs::from_vec(input[..n].to_vec()));
        assert_eq!(copy.as_slice(), &input[..n]);
        assert_eq!(matches!(copy.0, Storage::Many(_)), n > 3);
        assert_eq!(copy.into_vec(), input[..n]);
        if let Some(&v) = input.get(n) { regs.push(v); }
    }

    for &v in input[2..].iter().rev() {
        assert_eq!(regs.pop(), Some(v));
        assert_eq!(matches!(regs.0, Storage::Many(_)), regs.len() > 3);
    }
    regs[1] = VReg(3);
    assert_eq!(regs, SmallVRegs::pair(input[0], VReg(3)));
    regs.extend([input[2]]);
    assert!(matches!(regs.0, Storage::Three(_)));
    regs.insert(1, input[3]);
    assert_eq!(&regs[..], &[input[0], input[3], VReg(3), input[2]]);
    regs.truncate(1);
    assert_eq!(regs, SmallVRegs::single(input[0]));
    assert_eq!(regs.pop(), Some(input[0]));
    assert_eq!(regs.pop(), None);
}
