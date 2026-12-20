//! The audio thread's way out for heap owners: what a change displaces goes back to the control
//! thread, which frees it.

use crate::buffer::AudioBufferData;
use crate::engine::SpentQueue;
use crate::graph_node::GraphNode;
use crate::nodes_convolver::ConvolverIr;
use crate::nodes_source::PeriodicWaveData;
use crate::param::{CurveSink, EventStore};
use crate::spsc::SpscProducer;
use std::sync::Arc;

/// A heap owner the audio thread is done with.
pub enum RetiredResource {
    Node(Box<GraphNode>),
    Buffer(Arc<AudioBufferData>),
    Curve(Arc<[f32]>),
    Wave(Arc<PeriodicWaveData>),
    ConvolverIr(Box<ConvolverIr>),
    /// Event storage a timeline outgrew.
    Events(EventStore),
    /// A command ring that went on in a larger one.
    Commands(SpentQueue),
}

/// The ring to the control thread. An offline graph has none: it renders on the thread that owns
/// it, and frees in place.
pub(crate) struct Retirement(Option<SpscProducer<RetiredResource>>);

impl Retirement {
    pub(crate) fn new(tx: Option<SpscProducer<RetiredResource>>) -> Self {
        Self(tx)
    }

    /// How many owners can be handed over now. Only this side fills the ring, so the room found
    /// here stays until it is used.
    pub(crate) fn room(&self) -> usize {
        self.0.as_ref().map_or(usize::MAX, SpscProducer::free)
    }

    /// Hand `owner` over. The caller has found [`Self::room`] for it before displacing it.
    pub(crate) fn retire(&mut self, owner: RetiredResource) {
        let Some(tx) = &mut self.0 else { return };
        if let Err(owner) = tx.push(owner) {
            debug_assert!(false, "retired an owner without room for it");
            // A leak is bounded; the allocator's lock on the audio thread is not.
            std::mem::forget(owner);
        }
    }
}

impl CurveSink for Retirement {
    fn room(&self) -> usize {
        Retirement::room(self)
    }

    fn take(&mut self, curve: Arc<[f32]>) {
        self.retire(RetiredResource::Curve(curve));
    }
}
