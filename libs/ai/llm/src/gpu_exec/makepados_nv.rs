//! The native bridge owns the NvDevice and its stream/graph resources. Its
//! compiler hands the bridge the complete SASS image and QMD launch metadata.

use super::{CompiledDevice, GpuResult, GpuStream, SplashGpuDevice, SplashKernel};

pub trait MakepadOsNvBridge: GpuStream {
    type NativeImage;
    fn load_sass(&mut self, image: Self::NativeImage) -> GpuResult<Self::Kernel>;
}

pub struct NativeCompiler<C>(C);

pub type MakepadOsNvDriver<B, C> = CompiledDevice<B, NativeCompiler<C>>;

impl<B: MakepadOsNvBridge, C: FnMut(SplashKernel<'_>) -> GpuResult<B::NativeImage>>
    MakepadOsNvDriver<B, C>
{
    pub fn from_bridge(bridge: B, compile: C) -> GpuResult<Self> {
        Self::sm120(bridge, NativeCompiler(compile))
    }
}

impl<B: MakepadOsNvBridge, C: FnMut(SplashKernel<'_>) -> GpuResult<B::NativeImage>>
    SplashGpuDevice for MakepadOsNvDriver<B, C>
{
    fn compile_splash_ir(&mut self, kernel: SplashKernel<'_>) -> GpuResult<Self::Kernel> {
        self.stream.load_sass((self.compiler.0)(kernel)?)
    }
}
