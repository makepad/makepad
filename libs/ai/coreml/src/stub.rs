#![forbid(unsafe_code)]
use crate::ComputeUnits;
use makepad_ai_accel::{AccelError, AccelResult, TensorSpec, UnsupportedReason};
use std::path::{Path, PathBuf};

const UNAVAILABLE: AccelError = AccelError::Unsupported(UnsupportedReason::Backend);

pub(crate) fn version() -> AccelResult<Vec<u8>> { Err(UNAVAILABLE) }
pub(crate) fn compile(_: &Path) -> AccelResult<PathBuf> { Err(UNAVAILABLE) }

pub(crate) struct Model;
#[derive(Clone)]
pub(crate) struct Array;

impl Model {
    pub fn load(_: &Path, _: ComputeUnits) -> AccelResult<Self> { Err(UNAVAILABLE) }
    pub fn predict(&self, _: &[Array], _: &[Array]) -> AccelResult<()> { Err(UNAVAILABLE) }
}

impl Array {
    pub fn new(_: &TensorSpec) -> AccelResult<Self> { Err(UNAVAILABLE) }
    pub fn is_pixel_buffer(&self) -> bool { false }
    pub fn write<T>(&mut self, _: &[T]) -> AccelResult<()> { Err(UNAVAILABLE) }
    pub fn read<T>(&self) -> AccelResult<Vec<T>> { Err(UNAVAILABLE) }
}
