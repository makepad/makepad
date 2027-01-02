//! `face` domain: a picture with one face -> its identity embedding (FaceNet) as JSON.
//!
//! The answer is numbers, not a name: the faces a device knows stay in its own
//! [`FaceMemory`]. An app that runs this backend in-process can share its memory
//! ([`FaceBackend::with_memory`]) and gets the name along.
//!
//! The prompt says where the face is, in pixels: `box=x0,y0,x1,y1` around the face, or
//! `person=x0,y0,x1,y1` around an upright person (a guess at the head). Without either the
//! picture itself is the face crop.
//!
//! The hub serves this domain to apps on this machine only and keeps its results in memory
//! ([`crate::registry::Domain::stays_on_this_machine`]).

use crate::backend::{ArtifactData, BackendCtx, CancelToken, ContentBackend, GenerateParams, ProgressSink};
use crate::control_image::{check_image_dimensions, image_kind, ImageKind, MAX_INPUT_BYTES};
use crate::error::AssetAiError;
use makepad_ai_vision::face_memory::{FaceMemory, DEFAULT_THRESHOLD};
use makepad_ai_vision::facenet::{FaceBox, FaceEmbedding, FaceNet};
use makepad_ai_vision::DiffusionError;
use makepad_micro_serde::*;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

/// Where the face is in the picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FaceArea {
    /// The picture is a face crop.
    Picture,
    Face(FaceBox),
    /// The head is guessed from a whole person: fine to look up a name, not to learn one.
    Person(FaceBox),
}

impl FaceArea {
    pub fn parse(prompt: &str) -> Result<Self, AssetAiError> {
        let mut area = Self::Picture;
        for word in prompt.split_whitespace() {
            let parsed = word.split_once('=').and_then(|(key, value)| {
                let mut numbers = value.split(',').map(|number| number.parse::<f32>().ok().filter(|v| v.is_finite()));
                let mut next = || numbers.next().flatten();
                let found = FaceBox::new(next()?, next()?, next()?, next()?);
                match (key, numbers.next()) {
                    ("box", None) => Some(Self::Face(found)),
                    ("person", None) => Some(Self::Person(found)),
                    _ => None,
                }
            });
            match parsed {
                Some(parsed) if area == Self::Picture => area = parsed,
                Some(_) => return Err(AssetAiError::Params("face: one box per request".to_string())),
                None => return Err(AssetAiError::Params(format!(
                    "face: {word:?} is not box=x0,y0,x1,y1 or person=x0,y0,x1,y1"
                ))),
            }
        }
        Ok(area)
    }

    fn source(self) -> &'static str {
        match self {
            Self::Picture => "picture",
            Self::Face(_) => "box",
            Self::Person(_) => "person",
        }
    }

    /// The face in a picture of this size. A place that shows none is the caller's error.
    fn face_in(self, width: usize, height: usize) -> Result<FaceBox, AssetAiError> {
        let face = match self {
            Self::Picture => FaceBox::new(0.0, 0.0, width as f32, height as f32),
            Self::Face(face) => face,
            Self::Person(person) => FaceBox::head_of_person(person),
        };
        face.check(width, height).map_err(|error| AssetAiError::Params(error.to_string()))?;
        Ok(face)
    }
}

/// The checks that need no pixels, only the PNG's header, for the 400 at `POST /generate`.
pub fn validate_face_params(params: &GenerateParams) -> Result<(), AssetAiError> {
    if params.pull_only { return Ok(()) }
    if params.input_bytes.is_empty() {
        return Err(AssetAiError::Params(format!("{} needs an input image (input_b64 png)", params.model)));
    }
    if params.input_bytes.len() > MAX_INPUT_BYTES {
        return Err(AssetAiError::Params(format!(
            "face: input image is {} bytes, over the {MAX_INPUT_BYTES} byte limit", params.input_bytes.len()
        )));
    }
    if image_kind(&params.input_bytes)? != ImageKind::Png {
        return Err(AssetAiError::Params("face: input_b64 is not a PNG image".to_string()));
    }
    let header = crate::subproc_img::png_header(&params.input_bytes)
        .ok_or_else(|| AssetAiError::Params("face: the png has no header".to_string()))?;
    let (width, height) = (header.width as usize, header.height as usize);
    check_image_dimensions(width, height)?;
    FaceArea::parse(&params.prompt)?.face_in(width, height).map(|_| ())
}

/// The result of one face.
#[derive(Clone, Debug, SerJson, DeJson)]
pub struct FaceResultJson {
    pub model: String,
    /// 512 floats of length 1; compare two by their dot product.
    pub embedding: Vec<f32>,
    /// What the face was cut from: "picture", "box" or "person".
    pub source: String,
    /// Only from a backend with a memory, when it recognises the face.
    #[rename(match)]
    pub matched: Option<FaceMatchJson>,
    pub ms: f32,
}

#[derive(Clone, Debug, SerJson, DeJson)]
pub struct FaceMatchJson {
    pub name: String,
    pub confidence: f32,
    pub second_best_margin: Option<f32>,
}

/// Pluggable inference for tests without the weights: RGB8, width, height, area.
pub type FaceFn = Box<dyn FnMut(&[u8], usize, usize, FaceArea) -> Result<FaceEmbedding, AssetAiError> + Send>;

enum Gen {
    Stub(FaceFn),
    Native(Option<FaceNet>),
}

pub struct FaceBackend {
    model_id: String,
    gen: Gen,
    memory: Option<Arc<Mutex<FaceMemory>>>,
}

impl FaceBackend {
    pub fn new_native(model_id: &str) -> Self {
        Self { model_id: model_id.to_string(), gen: Gen::Native(None), memory: None }
    }

    pub fn with_stub(model_id: &str, gen: FaceFn) -> Self {
        Self { model_id: model_id.to_string(), gen: Gen::Stub(gen), memory: None }
    }

    /// Names the faces `memory` knows. The caller keeps enrolling into the same store.
    pub fn with_memory(mut self, memory: Arc<Mutex<FaceMemory>>) -> Self {
        self.memory = Some(memory);
        self
    }
}

fn face_error(error: DiffusionError) -> AssetAiError {
    match error {
        DiffusionError::Cancelled => AssetAiError::Cancelled,
        other => AssetAiError::Backend(other.to_string()),
    }
}

impl ContentBackend for FaceBackend {
    fn model_id(&self) -> &str { &self.model_id }

    fn ensure_loaded(&mut self, ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
        ctx.ensure_files()?;
        if let Gen::Native(net @ None) = &mut self.gen {
            *net = Some(FaceNet::load(ctx.path_by_role("native-face")?).map_err(face_error)?);
        }
        Ok(())
    }

    fn is_resident(&self) -> bool { matches!(self.gen, Gen::Native(Some(_))) }

    fn unload(&mut self) -> Result<(), AssetAiError> {
        if let Gen::Native(net) = &mut self.gen { *net = None }
        Ok(())
    }

    fn generate(
        &mut self,
        params: &GenerateParams,
        progress: ProgressSink,
        cancel: &CancelToken,
    ) -> Result<Vec<ArtifactData>, AssetAiError> {
        validate_face_params(params)?;
        let area = FaceArea::parse(&params.prompt)?;
        cancel.check()?;
        progress("face: embed", 0.1);
        let (rgb, width, height) = crate::vision_backend::decode_image_rgb8(&params.input_bytes)?;
        let face = area.face_in(width, height)?;
        let start = Instant::now();
        let embedding = match &mut self.gen {
            Gen::Stub(gen) => gen(&rgb, width, height, area)?,
            Gen::Native(None) => return Err(AssetAiError::Backend("face backend used before ensure_loaded".to_string())),
            Gen::Native(Some(net)) => match area {
                FaceArea::Picture => net.embed_crop(&rgb, width, height),
                FaceArea::Face(_) | FaceArea::Person(_) => net.embed_face(&rgb, width, height, face),
            }.map_err(face_error)?,
        };
        let ms = start.elapsed().as_secs_f32() * 1000.0;
        cancel.check()?;
        let matched = self.memory.as_ref().and_then(|memory| {
            memory.lock().unwrap_or_else(PoisonError::into_inner).identify(&embedding, DEFAULT_THRESHOLD)
        });
        let result = FaceResultJson {
            model: self.model_id.clone(),
            embedding: embedding.to_vec(),
            source: area.source().to_string(),
            matched: matched.map(|found| FaceMatchJson {
                name: found.name,
                confidence: found.confidence,
                second_best_margin: found.second_best_margin,
            }),
            ms,
        };
        progress("done", 1.0);
        Ok(vec![ArtifactData { content_type: "application/json", ext: "json", bytes: result.serialize_json().into_bytes() }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::GenerateRequestJson;

    fn run(backend: &mut FaceBackend, prompt: &str) -> Result<FaceResultJson, AssetAiError> {
        run_png(backend, prompt, &crate::testpattern::encode_png_rgb8(&[90; 200 * 180 * 3], 200, 180).unwrap())
    }

    fn params(prompt: &str, png: &[u8]) -> GenerateParams {
        let input = String::from_utf8(makepad_base64::base64_encode(png, &makepad_base64::BASE64_STANDARD)).unwrap();
        GenerateParams::from_request(&GenerateRequestJson {
            model: "facenet-vggface2".to_string(),
            prompt: Some(prompt.to_string()),
            input_b64: Some(input),
            ..GenerateRequestJson::default()
        }).unwrap()
    }

    fn run_png(backend: &mut FaceBackend, prompt: &str, png: &[u8]) -> Result<FaceResultJson, AssetAiError> {
        let artifacts = backend.generate(&params(prompt, png), &mut |_: &str, _: f64| {}, &CancelToken::new())?;
        assert_eq!((artifacts.len(), artifacts[0].content_type), (1, "application/json"));
        Ok(FaceResultJson::deserialize_json(std::str::from_utf8(&artifacts[0].bytes).unwrap()).unwrap())
    }

    fn stub() -> FaceBackend {
        FaceBackend::with_stub("facenet-vggface2", Box::new(|rgb, width, height, area| {
            assert_eq!((rgb.len(), width, height), (200 * 180 * 3, 200, 180));
            let mut out = [0.0; 512];
            out[usize::from(area == FaceArea::Picture)] = 1.0;
            Ok(out)
        }))
    }

    #[test]
    fn a_face_comes_back_as_numbers_and_with_a_memory_as_a_name() {
        let plain = run(&mut stub(), "box=1,2,30.5,28").unwrap();
        assert_eq!((plain.embedding.len(), plain.embedding[0], plain.source.as_str()), (512, 1.0, "box"));
        assert!(plain.matched.is_none());

        let dir = std::env::temp_dir().join(format!("face-backend-{}", std::process::id()));
        let memory = Arc::new(Mutex::new(FaceMemory::open(dir.join("faces.json")).unwrap()));
        let mut backend = stub().with_memory(memory.clone());
        assert!(run(&mut backend, "").unwrap().matched.is_none());
        let mut ada = [0.0; 512];
        ada[1] = 1.0;
        memory.lock().unwrap().enroll("Ada", ada).unwrap();
        let found = run(&mut backend, "").unwrap().matched.unwrap();
        assert_eq!((found.name.as_str(), found.confidence, found.second_best_margin), ("Ada", 1.0, None));
        assert!(run(&mut backend, "person=0,0,200,180").unwrap().matched.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unclear_places_and_an_unloaded_model_are_errors() {
        for prompt in ["face", "box=1,2,3", "box=1,2,3,4,5", "box=1,2,3,nan", "head=1,2,3,4", "box=1,2,3,4 person=1,2,3,4"] {
            assert!(matches!(FaceArea::parse(prompt), Err(AssetAiError::Params(_))), "{prompt}");
        }
        assert!(matches!(run(&mut FaceBackend::new_native("facenet-vggface2"), ""), Err(AssetAiError::Backend(_))));
    }

    #[test]
    fn a_picture_or_a_place_without_a_face_is_the_callers_error() {
        // At admission, before there is a job.
        let refused = |prompt: &str, png: &[u8], says: &str| {
            let result = validate_face_params(&params(prompt, png));
            assert!(matches!(&result, Err(AssetAiError::Params(text)) if text.contains(says)), "{prompt}: {result:?}");
        };
        let png = crate::testpattern::encode_png_rgb8(&[90; 200 * 180 * 3], 200, 180).unwrap();
        // Reversed, tiny, beside the picture, a head too small.
        for prompt in ["box=10,10,5,5", "box=10,10,25,60", "box=201,10,260,60", "box=10,10,60,1e39", "person=0,0,200,60"] {
            refused(prompt, &png, if prompt.ends_with("e39") { "is not box=" } else { "shows no face" });
        }
        refused("", &crate::testpattern::encode_png_rgb8(&[90; 3], 1, 1).unwrap(), "shows no face");
        refused("", &png[..20], "png");
        // Only the decoder sees that the pixels are missing.
        assert!(matches!(run_png(&mut stub(), "", &png[..60]), Err(AssetAiError::Params(_))));
        refused("", b"\xff\xd8 a jpeg", "not a PNG");
        let mut big = png.clone();
        big.resize(MAX_INPUT_BYTES + 1, 0);
        refused("", &big, "byte limit");
        // The size is in the header, bytes 16..24: refused before any pixel is decoded.
        let mut wide = png.clone();
        wide[16..24].copy_from_slice(&[0, 0, 0x2e, 0xe0, 0, 0, 0x2e, 0xe0]);
        refused("", &wide, "pixel limit");
    }
}
