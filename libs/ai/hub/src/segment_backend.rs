//! The `segment` / `segment-native` backend: SEGMENT domain —
//! image + multiplex prompt -> mask PNG + RGBA cutout + detections JSON.
//!
//! Production (`segment-native`) runs the pinned Comfy-Org SAM 3.1 multiplex
//! checkpoint on Metal (macOS) or CUDA (Linux, Windows). There is no
//! Python, Torch, subprocess, or silent fallback. Facebook TOS weights are
//! never fetched.
//!
//! The SAM 3 model this backend drives lives in `libs/ai/models/vision` and
//! is implemented after the Apache-2.0 Hugging Face `transformers` SAM 3
//! implementation (`src/transformers/models/sam3/`, "Copyright 2025 The Meta
//! AI Authors and The HuggingFace Team"). Checkpoint weights stay
//! SAM-Licensed: the operator pulls them at runtime and this service never
//! redistributes them. See `libs/ai/models/vision/THIRD_PARTY_NOTICES.md`.
//!
//! Request: `{model: "sam3-1-multiplex", input_b64: <png>, prompt: "cat:1"}`
//! -> THREE artifacts:
//! 1. `image/png` grayscale soft mask at input resolution
//! 2. `image/png` RGBA cutout (input RGB + predicted alpha)
//! 3. `application/json` detections, best score first within each phrase:
//!    `{"width":W,"height":H,"prompt":"cat:1","detections":[{"label":"cat",
//!    "score":s,"bbox":[x0,y0,x1,y1],"centroid":[cx,cy],"area_px":n}]}`.
//!    `score` is the detector's probability. The rest measures the
//!    detection's own mask, not the union in the images: `bbox` holds pixel
//!    edges (x1 and y1 exclusive), `centroid` is a fraction of width and
//!    height. A detection without a mask pixel is left out.

use crate::backend::{
    ArtifactData, BackendCtx, CancelToken, ContentBackend, GenerateParams, ProgressSink,
};
use crate::error::AssetAiError;
use crate::subproc_img::png_header;
use makepad_micro_serde::*;
use makepad_zune_core::bit_depth::BitDepth;
use makepad_zune_core::colorspace::ColorSpace;
use makepad_zune_core::options::EncoderOptions;
use makepad_zune_png::PngEncoder;
#[cfg(feature = "segment-native")]
use makepad_ai_vision::sam3::{Sam3, Sam3Image, Sam3Mask, Sam3Weights};
#[cfg(feature = "segment-native")]
use makepad_ai_common::DiffusionError;
#[cfg(feature = "segment-native")]
use std::path::PathBuf;

/// One detection of the sidecar (see the module docs).
#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct DetectionJson {
    pub label: String,
    pub score: f32,
    pub bbox: [usize; 4],
    pub centroid: [f32; 2],
    pub area_px: usize,
}

/// The detections sidecar (the third artifact).
#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct DetectionsJson {
    pub width: usize,
    pub height: usize,
    pub prompt: String,
    pub detections: Vec<DetectionJson>,
}

/// The sidecar's detections: each instance's own mask, measured by the model before it merged
/// them. An instance without a mask pixel is left out.
#[cfg(feature = "segment-native")]
fn detections_of(mask: &Sam3Mask) -> Vec<DetectionJson> {
    mask.phrases
        .iter()
        .zip(&mask.scores)
        .zip(&mask.instances)
        .filter_map(|((label, &logit), instance)| {
            instance.map(|own| DetectionJson {
                label: label.clone(),
                score: 1.0 / (1.0 + (-logit).exp()),
                bbox: own.bbox,
                centroid: own.centroid,
                area_px: own.area_px,
            })
        })
        .collect()
}

/// What one run yields: the two images and the detections.
pub struct SegmentOutput {
    pub mask_png: Vec<u8>,
    pub rgba_png: Vec<u8>,
    pub detections: DetectionsJson,
}

/// Pluggable run for tests: input PNG + prompt -> output.
pub type SegmentFn =
    Box<dyn FnMut(&[u8], &str, ProgressSink) -> Result<SegmentOutput, AssetAiError> + Send>;

enum Gen {
    Stub(SegmentFn),
    #[cfg(feature = "segment-native")]
    Native,
}

pub struct SegmentBackend {
    model_id: String,
    gen: Gen,
    #[cfg(feature = "segment-native")]
    model_path: Option<PathBuf>,
    #[cfg(feature = "segment-native")]
    model: Option<Sam3>,
}

impl SegmentBackend {
    pub fn with_stub(model_id: &str, gen: SegmentFn) -> Self {
        Self {
            model_id: model_id.to_string(),
            gen: Gen::Stub(gen),
            #[cfg(feature = "segment-native")]
            model_path: None,
            #[cfg(feature = "segment-native")]
            model: None,
        }
    }

    #[cfg(feature = "segment-native")]
    pub fn new_native(model_id: &str) -> Self {
        Self {
            model_id: model_id.to_string(),
            gen: Gen::Native,
            model_path: None,
            model: None,
        }
    }
}

#[cfg(feature = "segment-native")]
fn diffusion_err(err: DiffusionError) -> AssetAiError {
    match err {
        DiffusionError::Cancelled => AssetAiError::Cancelled,
        other => AssetAiError::Backend(format!("segment: {other}")),
    }
}

pub fn encode_png_gray8(pixels: &[u8], width: usize, height: usize) -> Result<Vec<u8>, AssetAiError> {
    if pixels.len() != width * height {
        return Err(AssetAiError::Backend(format!(
            "gray8 png encode expected {} samples, got {}",
            width * height,
            pixels.len()
        )));
    }
    let options = EncoderOptions::default()
        .set_width(width)
        .set_height(height)
        .set_depth(BitDepth::Eight)
        .set_colorspace(ColorSpace::Luma);
    let mut encoder = PngEncoder::new(pixels, options);
    let mut out = Vec::new();
    encoder
        .encode(&mut out)
        .map_err(|err| AssetAiError::Backend(format!("gray8 png encode failed: {err:?}")))?;
    Ok(out)
}

pub fn check_mask_output(bytes: &[u8]) -> Result<(), AssetAiError> {
    let header = png_header(bytes).ok_or_else(|| {
        AssetAiError::Backend("segment mask output is not a png".to_string())
    })?;
    if header.color_type != 0 && header.color_type != 6 {
        return Err(AssetAiError::Backend(format!(
            "segment mask png has color type {} (expected 0 = gray or 6 = RGBA)",
            header.color_type
        )));
    }
    Ok(())
}

impl ContentBackend for SegmentBackend {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
        ctx.ensure_files()?;
        match &self.gen {
            Gen::Stub(_) => Ok(()),
            #[cfg(feature = "segment-native")]
            Gen::Native => {
                let path = ctx.path_by_role("native-segment")?;
                if self.model.is_some() && self.model_path.as_ref() == Some(&path) {
                    return Ok(());
                }
                if self.model.take().is_some() {
                    makepad_ai_common::backend::gpu_pool_clear();
                }
                let weights = Sam3Weights::load(&path).map_err(diffusion_err)?;
                let cancel = ctx.cancel.clone();
                let cancelled = || cancel.is_cancelled();
                let mut load_progress = |stage: &str, fraction: f64| {
                    if cancelled() {
                        return Err(DiffusionError::Cancelled);
                    }
                    (ctx.progress)(stage, fraction);
                    Ok(())
                };
                let model = Sam3::prepare_controlled(
                    &weights,
                    Some(&cancelled),
                    Some(&mut load_progress),
                )
                .map_err(diffusion_err)?;
                self.model_path = Some(path);
                self.model = Some(model);
                Ok(())
            }
        }
    }

    fn is_resident(&self) -> bool {
        #[cfg(feature = "segment-native")]
        {
            return self.model.is_some();
        }
        #[cfg(not(feature = "segment-native"))]
        false
    }

    fn unload(&mut self) -> Result<(), AssetAiError> {
        #[cfg(feature = "segment-native")]
        {
            self.model = None;
            self.model_path = None;
            makepad_ai_common::backend::gpu_pool_clear();
        }
        Ok(())
    }

    fn generate(
        &mut self,
        params: &GenerateParams,
        progress: ProgressSink,
        cancel: &CancelToken,
    ) -> Result<Vec<ArtifactData>, AssetAiError> {
        if params.input_bytes.is_empty() {
            return Err(AssetAiError::Params(format!(
                "{} needs an input image (input_b64 png)",
                self.model_id
            )));
        }
        if png_header(&params.input_bytes).is_none() {
            return Err(AssetAiError::Params(
                "input_b64 is not a png".to_string(),
            ));
        }
        if params.prompt.trim().is_empty() {
            return Err(AssetAiError::Params(format!(
                "{} needs a multiplex prompt (e.g. \"cat:1\")",
                self.model_id
            )));
        }
        cancel.check()?;
        progress("segment: sam3", 0.02);

        let SegmentOutput { mask_png, rgba_png, detections } = match &mut self.gen {
            Gen::Stub(gen) => gen(&params.input_bytes, &params.prompt, progress)?,
            #[cfg(feature = "segment-native")]
            Gen::Native => {
                let model = self.model.as_ref().ok_or_else(|| {
                    AssetAiError::Backend("native segment used before ensure_loaded".to_string())
                })?;
                let (mut rgba, width, height) =
                    crate::trellis_backend::decode_png_rgba8(&params.input_bytes)?;
                let cancelled = || cancel.yield_if_preempted().is_err();
                let mut infer_progress = |stage: &str, fraction: f64| {
                    if cancelled() {
                        return Err(DiffusionError::Cancelled);
                    }
                    progress(&format!("segment: {stage}"), 0.02 + 0.96 * fraction);
                    Ok(())
                };
                let input = Sam3Image::rgba8(&rgba, width, height).map_err(diffusion_err)?;
                let mask = model
                    .segment_controlled(
                        input,
                        &params.prompt,
                        Some(&cancelled),
                        Some(&mut infer_progress),
                    )
                    .map_err(diffusion_err)?;
                let alpha = mask.alpha_u8();
                for (pixel, a) in rgba.chunks_exact_mut(4).zip(alpha.iter().copied()) {
                    pixel[3] = a;
                }
                let mask_png = encode_png_gray8(&alpha, width, height)?;
                let rgba_png = crate::testpattern::encode_png_rgba(&rgba, width, height)?;
                let detections = DetectionsJson {
                    width,
                    height,
                    prompt: params.prompt.clone(),
                    detections: detections_of(&mask),
                };
                SegmentOutput { mask_png, rgba_png, detections }
            }
        };
        cancel.check()?;
        check_mask_output(&mask_png)?;
        progress("done", 1.0);
        Ok(vec![
            ArtifactData {
                content_type: "image/png",
                ext: "png",
                bytes: mask_png,
            },
            ArtifactData {
                content_type: "image/png",
                ext: "png",
                bytes: rgba_png,
            },
            ArtifactData {
                content_type: "application/json",
                ext: "json",
                bytes: detections.serialize_json().into_bytes(),
            },
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::GenerateRequestJson;
    use crate::subproc_img::fake_png;
    use crate::testpattern::encode_png_rgba;

    fn segment_params(request: GenerateRequestJson) -> GenerateParams {
        GenerateParams::from_request(&request).unwrap()
    }

    fn b64(bytes: &[u8]) -> String {
        String::from_utf8(makepad_base64::base64_encode(
            bytes,
            &makepad_base64::BASE64_STANDARD,
        ))
        .unwrap()
    }

    fn input_png() -> Vec<u8> {
        encode_png_rgba(&vec![128u8; 8 * 4 * 4], 8, 4).unwrap()
    }

    #[test]
    fn stub_segment_emits_mask_rgba_and_detections() {
        let mask = fake_png(8, 4, 8, 0);
        let rgba = fake_png(8, 4, 8, 6);
        let stub_mask = mask.clone();
        let stub_rgba = rgba.clone();
        let detections = DetectionsJson {
            width: 8,
            height: 4,
            prompt: "cat:1".to_string(),
            detections: vec![DetectionJson {
                label: "a \"cat\"".to_string(),
                score: 0.75,
                bbox: [0, 0, 8, 4],
                centroid: [0.5, 0.5],
                area_px: 32,
            }],
        };
        let stub_detections = detections.clone();
        let mut backend = SegmentBackend::with_stub(
            "sam3-1-multiplex",
            Box::new(move |input: &[u8], prompt: &str, progress: ProgressSink| {
                assert_eq!(&input[..8], b"\x89PNG\r\n\x1a\n");
                assert_eq!(prompt, "cat:1");
                progress("infer", 0.5);
                Ok(SegmentOutput {
                    mask_png: stub_mask.clone(),
                    rgba_png: stub_rgba.clone(),
                    detections: stub_detections.clone(),
                })
            }),
        );
        let params = segment_params(GenerateRequestJson {
            model: "sam3-1-multiplex".to_string(),
            prompt: Some("cat:1".to_string()),
            input_b64: Some(b64(&input_png())),
            ..GenerateRequestJson::default()
        });
        let mut sink = |_: &str, _: f64| {};
        let artifacts = backend
            .generate(&params, &mut sink, &CancelToken::new())
            .unwrap();
        assert_eq!(artifacts.len(), 3);
        assert_eq!(artifacts[0].bytes, mask);
        assert_eq!(artifacts[1].bytes, rgba);
        assert_eq!((artifacts[2].content_type, artifacts[2].ext), ("application/json", "json"));
        let json = std::str::from_utf8(&artifacts[2].bytes).unwrap();
        assert_eq!(DetectionsJson::deserialize_json(json).unwrap(), detections);
        assert!(json.contains(r#""bbox":[0,0,8,4]"#), "{json}");
    }

    #[cfg(feature = "segment-native")]
    #[test]
    fn detections_carry_each_instance_and_skip_empty_ones() {
        use makepad_ai_vision::sam3::Sam3InstanceStats;
        let ball = Sam3InstanceStats { area_px: 4, centroid: [0.5, 0.25], bbox: [3, 0, 5, 2] };
        let chair = Sam3InstanceStats { area_px: 12, centroid: [0.4, 0.5], bbox: [1, 0, 5, 4] };
        let phrases = ["ball", "ghost", "chair"].map(String::from).to_vec();
        // Detector boxes that overlap and cover the empty instance too.
        let boxes = vec![[0.0, 0.0, 8.0, 4.0]; 3];
        let mask = Sam3Mask::with_raw(8, 4, vec![1.0; 32], boxes, vec![0.0, 1.0, 2.0], phrases,
            vec![Some(ball), None, Some(chair)], Vec::new(), Vec::new()).unwrap();
        let got = detections_of(&mask);
        assert_eq!(got.len(), 2);
        for (got, label, own) in [(&got[0], "ball", ball), (&got[1], "chair", chair)] {
            assert_eq!((got.label.as_str(), got.bbox, got.centroid, got.area_px), (label, own.bbox, own.centroid, own.area_px));
        }
        assert_eq!(got[0].score, 0.5);
        assert!((got[1].score - 0.880797).abs() < 1e-6);
    }

    #[test]
    fn missing_prompt_is_a_params_error() {
        let mut backend = SegmentBackend::with_stub(
            "sam3-1-multiplex",
            Box::new(|_: &[u8], _: &str, _: ProgressSink| unreachable!()),
        );
        let params = segment_params(GenerateRequestJson {
            model: "sam3-1-multiplex".to_string(),
            input_b64: Some(b64(&input_png())),
            ..GenerateRequestJson::default()
        });
        let mut sink = |_: &str, _: f64| {};
        let err = backend
            .generate(&params, &mut sink, &CancelToken::new())
            .err()
            .expect("missing prompt must be an error");
        match err {
            AssetAiError::Params(msg) => assert!(msg.contains("prompt"), "{msg}"),
            other => panic!("expected Params error, got {other:?}"),
        }
    }

    #[test]
    fn missing_input_is_a_params_error() {
        let mut backend = SegmentBackend::with_stub(
            "sam3-1-multiplex",
            Box::new(|_: &[u8], _: &str, _: ProgressSink| unreachable!()),
        );
        let params = segment_params(GenerateRequestJson {
            model: "sam3-1-multiplex".to_string(),
            prompt: Some("cat:1".to_string()),
            ..GenerateRequestJson::default()
        });
        let mut sink = |_: &str, _: f64| {};
        assert!(matches!(
            backend.generate(&params, &mut sink, &CancelToken::new()),
            Err(AssetAiError::Params(_))
        ));
    }

    #[test]
    fn pre_raised_cancel_token_short_circuits() {
        let mut backend = SegmentBackend::with_stub(
            "sam3-1-multiplex",
            Box::new(|_: &[u8], _: &str, _: ProgressSink| {
                panic!("segment runtime must not run on a cancelled job")
            }),
        );
        let params = segment_params(GenerateRequestJson {
            model: "sam3-1-multiplex".to_string(),
            prompt: Some("cat:1".to_string()),
            input_b64: Some(b64(&input_png())),
            ..GenerateRequestJson::default()
        });
        let token = CancelToken::new();
        token.cancel();
        let mut sink = |_: &str, _: f64| {};
        assert!(matches!(
            backend.generate(&params, &mut sink, &token),
            Err(AssetAiError::Cancelled)
        ));
    }

    #[test]
    fn gray8_encoder_roundtrip_header() {
        let png = encode_png_gray8(&[0, 128, 255, 64], 2, 2).unwrap();
        assert!(check_mask_output(&png).is_ok());
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }
}
