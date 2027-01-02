/// A set of bus IDs, one bit each.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdSet([u64; 4]);

const _: () = assert!(core::mem::size_of::<IdSet>() == 32);

impl IdSet {
    /// Returns whether `id` is new.
    pub fn insert(&mut self, id: u8) -> bool {
        let new = !self.contains(id);
        self.0[usize::from(id >> 6)] |= 1 << (id & 63);
        new
    }

    pub fn remove(&mut self, id: u8) {
        self.0[usize::from(id >> 6)] &= !(1 << (id & 63));
    }

    pub fn contains(&self, id: u8) -> bool {
        self.0[usize::from(id >> 6)] & (1 << (id & 63)) != 0
    }

    pub fn is_empty(&self) -> bool {
        self.0 == [0; 4]
    }

    pub fn iter(&self) -> impl Iterator<Item = u8> + '_ {
        (0..=u8::MAX).filter(|&id| self.contains(id))
    }
}
