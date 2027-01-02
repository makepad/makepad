//! Once a model is read, no picture and no step allocates.
#[path = "../../../../../platform/src/test_alloc.rs"]
mod test_alloc;
#[path = "../src/test_onnx.rs"]
mod test_onnx;

use face_reflex::{ActiveSpeakerReflex, LipSyncTracker, ReflexConfig, UltraFace};
use test_onnx::{draw, installed, nv12, red_finder, INSTALLED};

#[test]
fn a_picture_and_a_step_allocate_nothing() {
    let (width, height) = (320, 240);
    let mut rgb = vec![127; width * height * 3];
    draw(&mut rgb, width, [200., 100., 100.], 0.);
    // For the made-up network.
    for y in 64..72 { rgb[(y * width + 64) * 3..][..24].copy_from_slice(&[255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0]) }
    let (y, uv) = nv12(&rgb, width);
    let files = INSTALLED.iter().filter_map(|name| installed(name)).chain([red_finder()]);
    for file in files {
        let finder = UltraFace::from_onnx(&file).unwrap();
        let mut scratch = finder.scratch().unwrap();
        let (mut tracker, mut reflex) = (LipSyncTracker::default(), ActiveSpeakerReflex::new(ReflexConfig::default()));
        let mut found = 0;
        let allocs = test_alloc::measured(|| {
            for picture in 0..3u32 {
                let at_ms = 1000 + picture * 100;
                let faces = finder.detect_nv12(&y, &uv, width, height, &mut scratch);
                found += faces.len() + finder.detect_rgb(&rgb, width, height, &mut scratch).len();
                let seen = tracker.update(at_ms, (&y, width, height), &faces, Some(0.1), 0.);
                reflex.observe(&seen);
                if picture == 1 { reflex.on_wake_word(at_ms) }
                for step in 0..5 { reflex.step(at_ms + step * 20, [0.; 2]); }
                reflex.status();
            }
        });
        assert_eq!(allocs, 0);
        assert!(found >= 6, "{found}");
    }
}
