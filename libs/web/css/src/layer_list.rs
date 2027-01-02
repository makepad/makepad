//! [`LayerList`]: one of the lists that repeat over a box's background layers.

use crate::layout_props::BackgroundClip;
use crate::style::{BackgroundPosition, BackgroundRepeat, BackgroundSize, RepeatAxis};
use crate::values::LengthPercentage;
use std::{fmt, ops::Deref};

/// A background longhand that takes a list.
pub trait LayerProperty: 'static {
    type Value: Clone + PartialEq + fmt::Debug + 'static;
    /// The initial value: a list of one.
    const INITIAL: &'static [Self::Value];
}

macro_rules! layer_properties {
    ($($name:ident: $value:ty = $initial:expr;)*) => {
        $(
            #[doc = concat!("The property of a [`LayerList`]: `", stringify!($name), "`.")]
            pub enum $name {}

            impl LayerProperty for $name {
                type Value = $value;
                const INITIAL: &'static [$value] = &[$initial];
            }
        )*
    };
}

layer_properties! {
    SizeLayers: BackgroundSize = BackgroundSize::Auto;
    PositionLayers: BackgroundPosition = BackgroundPosition { x: LengthPercentage::Percent(0.0), y: LengthPercentage::Percent(0.0) };
    RepeatLayers: BackgroundRepeat = BackgroundRepeat { x: RepeatAxis::Repeat, y: RepeatAxis::Repeat };
    OriginLayers: BackgroundClip = BackgroundClip::PaddingBox;
    ClipLayers: BackgroundClip = BackgroundClip::BorderBox;
}

/// The computed list of one background longhand. It reads as a slice that is never empty. The
/// initial value takes no allocation, and is the same list however it came to be set.
pub struct LayerList<P: LayerProperty>(
    /// Empty for the initial value.
    Vec<P::Value>,
);

impl<P: LayerProperty> LayerList<P> {
    /// The value of layer `i`: a shorter list repeats (CSS Backgrounds 3 §2.3).
    pub fn at(&self, i: usize) -> &P::Value {
        &self[i % self.len()]
    }

    /// The values for writing, or none for the initial value.
    pub(crate) fn set_values_mut(&mut self) -> &mut [P::Value] {
        &mut self.0
    }
}

impl<P: LayerProperty> Deref for LayerList<P> {
    type Target = [P::Value];
    fn deref(&self) -> &[P::Value] {
        if self.0.is_empty() { P::INITIAL } else { &self.0 }
    }
}

/// An empty `values` is the initial value too.
impl<P: LayerProperty> From<Vec<P::Value>> for LayerList<P> {
    fn from(values: Vec<P::Value>) -> Self {
        Self(if values.is_empty() || values == P::INITIAL { Vec::new() } else { values })
    }
}

impl<P: LayerProperty> Default for LayerList<P> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<P: LayerProperty> Clone for LayerList<P> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
    fn clone_from(&mut self, from: &Self) {
        self.0.clone_from(&from.0);
    }
}

impl<P: LayerProperty> PartialEq for LayerList<P> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<P: LayerProperty> fmt::Debug for LayerList<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}
