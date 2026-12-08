//! Porter-Duff operators on scalar mask coverage, with the first CSS layer on top.

use makepad_web_css::MaskStyle;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MaskComposite {
    #[default]
    Add,
    Subtract,
    Intersect,
    Exclude,
}

impl MaskComposite {
    pub(crate) fn for_layer(mask: &MaskStyle, operators: Option<&[&str]>, index: usize) -> Self {
        match operators.filter(|list| !list.is_empty()).map(|list| list[index % list.len()]) {
            Some("subtract") => Self::Subtract,
            Some("intersect") => Self::Intersect,
            Some("exclude") => Self::Exclude,
            None if mask.intersects(index) => Self::Intersect,
            _ => Self::Add,
        }
    }
}

pub(crate) fn composite_mask_layer(dst: &mut [f32], src: &[f32], op: MaskComposite) {
    debug_assert_eq!(src.len(), dst.len());
    for (d, &s) in dst.iter_mut().zip(src) {
        *d = match op {
            MaskComposite::Add => s + *d * (1.0 - s),
            MaskComposite::Subtract => s * (1.0 - *d),
            MaskComposite::Intersect => s * *d,
            MaskComposite::Exclude => s * (1.0 - *d) + *d * (1.0 - s),
        };
    }
}
