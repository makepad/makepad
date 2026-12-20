use crate::GpuError;

/// An opaque wire value. Every lookup checks the object kind, generation and index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handle(pub u64);

impl Handle {
    fn index(self) -> usize {
        self.0 as u32 as usize
    }

    fn generation(self) -> u32 {
        (self.0 >> 32) as u32
    }
}

#[repr(u8)]
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Memory = 1,
    Buffer,
    Shader,
    SetLayout,
    PipelineLayout,
    Set,
    Pipeline,
    Commands,
    Fence,
}

struct Slot<T> {
    generation: u32,
    value: Option<T>,
    next_free: Option<u32>,
}

pub(super) struct Slab<T> {
    kind: Kind,
    slots: Vec<Slot<T>>,
    free: Option<u32>,
}

impl<T> Slab<T> {
    pub fn new(kind: Kind) -> Self {
        Self { kind, slots: Vec::new(), free: None }
    }

    pub fn insert(&mut self, value: T) -> Result<Handle, GpuError> {
        let (index, generation) = if let Some(index) = self.free {
            let slot = self.slots.get_mut(index as usize).ok_or(GpuError::InvalidHandle)?;
            self.free = slot.next_free.take();
            slot.value = Some(value);
            (index, slot.generation)
        } else {
            let index = u32::try_from(self.slots.len()).map_err(|_| GpuError::OutOfMemory)?;
            let generation = self.kind as u32;
            self.slots.try_reserve(1).map_err(|_| GpuError::OutOfMemory)?;
            self.slots.push(Slot { generation, value: Some(value), next_free: None });
            (index, generation)
        };
        Ok(Handle((u64::from(generation) << 32) | u64::from(index)))
    }

    pub fn get(&self, id: Handle) -> Result<&T, GpuError> {
        self.slots.get(id.index()).filter(|s| s.generation == id.generation())
            .and_then(|s| s.value.as_ref()).ok_or(GpuError::InvalidHandle)
    }

    fn slot_mut(&mut self, id: Handle) -> Result<&mut Slot<T>, GpuError> {
        self.slots.get_mut(id.index()).filter(|s| s.generation == id.generation())
            .ok_or(GpuError::InvalidHandle)
    }

    pub fn get_mut(&mut self, id: Handle) -> Result<&mut T, GpuError> {
        self.slot_mut(id)?.value.as_mut().ok_or(GpuError::InvalidHandle)
    }

    pub fn remove(&mut self, id: Handle) -> Result<T, GpuError> {
        let free = self.free;
        let slot = self.slot_mut(id)?;
        let value = slot.value.take().ok_or(GpuError::InvalidHandle)?;
        // Keep the low byte for the kind. Retire a slot before its generation wraps.
        if let Some(next) = slot.generation.checked_add(1 << 8) {
            slot.generation = next;
            slot.next_free = free;
            self.free = Some(id.0 as u32);
        }
        Ok(value)
    }

    pub fn into_values(self) -> impl Iterator<Item = T> {
        self.slots.into_iter().filter_map(|s| s.value)
    }
}
