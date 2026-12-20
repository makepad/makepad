//! Exercise the real OpenXR records on a host without loading an XR runtime.
#[path = "sys.rs"]
mod sys;
use sys::*;
use std::ptr;

fn log(message: &str) { eprintln!("{message}"); }

#[test]
#[cfg(target_pointer_width = "64")]
fn space_warp_abi() {
    use std::mem::{offset_of, size_of};
    assert_eq!(size_of::<XrSystemSpaceWarpPropertiesFB>(), 24);
    assert_eq!(offset_of!(XrSystemSpaceWarpPropertiesFB, recommended_motion_vector_image_rect_width), 16);
    assert_eq!(size_of::<XrSwapchainSubImage>(), 32);
    assert_eq!(size_of::<XrCompositionLayerSpaceWarpInfoFB>(), 136);
    assert_eq!(offset_of!(XrCompositionLayerSpaceWarpInfoFB, motion_vector_sub_image), 24);
    assert_eq!(offset_of!(XrCompositionLayerSpaceWarpInfoFB, app_space_delta_pose), 56);
    assert_eq!(offset_of!(XrCompositionLayerSpaceWarpInfoFB, depth_sub_image), 88);
    assert_eq!(offset_of!(XrCompositionLayerSpaceWarpInfoFB, near_z), 128);
}

#[test]
fn views_chain_only_their_own_released_images() {
    let sub = |swapchain, eye| XrSwapchainSubImage {
        swapchain: XrSwapchain(swapchain), image_array_index: eye, image_rect: Default::default(),
    };
    let mut depth = [0, 1].map(|eye| XrCompositionLayerDepthInfoKHR {
        ty: XrStructureType::COMPOSITION_LAYER_DEPTH_INFO_KHR, next: ptr::null(), sub_image: sub(1, eye),
        min_depth: 0., max_depth: 1., near_z: 0.1, far_z: 100.,
    });
    let warp = [0, 1].map(|eye| XrCompositionLayerSpaceWarpInfoFB {
        ty: XrStructureType::COMPOSITION_LAYER_SPACE_WARP_INFO_FB, next: ptr::null(), layer_flags: 0,
        motion_vector_sub_image: sub(2, eye), app_space_delta_pose: Default::default(), depth_sub_image: sub(3, eye),
        min_depth: 0., max_depth: 1., near_z: 0.1, far_z: 100.,
    });
    let empty = [ptr::null(); 2];
    let d = [0, 1].map(|i| ptr::from_ref(&depth[i]).cast());
    let w = [0, 1].map(|i| ptr::from_ref(&warp[i]).cast());
    assert_eq!(projection_next(None, None), empty);
    assert_eq!(projection_next(None, Some(&warp)), w);
    assert_eq!(projection_next(Some(&mut depth), Some(&warp)), d);
    assert_eq!(depth.map(|eye| eye.next), w);
    assert_eq!(projection_next(Some(&mut depth), None), d);
    assert_eq!(depth.map(|eye| eye.next), empty);
}
