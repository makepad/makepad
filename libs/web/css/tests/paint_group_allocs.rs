//! Heap allocations of the paint group. The bounds are for cargo runs: under the JIT the
//! counting allocator sees nothing and only the values are checked.

#[path = "../../../../platform/src/test_alloc.rs"]
mod test_alloc;

use makepad_web_css::{BackgroundClip, BoxStyle, PaintGroup};
use makepad_web_types::Color;
use std::hint::black_box;
use test_alloc::measured;

#[test]
fn a_box_without_background_layers_allocates_no_layer_list() {
    black_box(BoxStyle::default());
    let group = measured(|| { black_box(PaintGroup::default()); });
    let mut style = BoxStyle::default();
    let painted = measured(|| {
        style.paint_mut().background_color = Color::BLACK;
        style.paint_mut().border_color = [Color::BLACK; 4];
    });
    assert!(group == 0 && painted <= 1, "default: {group}, first write, which copies the shared group: {painted}");

    let group = style.paint_mut();
    assert_eq!((group.background_sizes.len(), *group.background_origins.at(3), *group.background_clips.at(3)),
        (1, BackgroundClip::PaddingBox, BackgroundClip::BorderBox), "an unset list reads as its initial value");
    group.background_clips = vec![BackgroundClip::ContentBox, BackgroundClip::BorderBox].into();
    assert_eq!([0, 1, 2].map(|i| *group.background_clips.at(i)),
        [BackgroundClip::ContentBox, BackgroundClip::BorderBox, BackgroundClip::ContentBox], "a shorter list repeats");
}
