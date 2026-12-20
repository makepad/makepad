//! The host loader receives an SM120 ELF image and its reflected launch ABI.
//! It can inspect the image on a CPU or load it into the device's CUDA context.

use super::{CompiledDevice, GpuResult, GpuStream, KernelArg, Launch, SplashGpuDevice, SplashKernel};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotType { Buffer, U32, I32, U64, I64, F32 }

#[derive(Clone, Debug)]
pub struct CubinSlot {
    pub name: String,
    pub offset: u32,
    pub kind: SlotType,
    pub alignment: u32,
}

#[derive(Clone, Debug)]
pub struct Cubin {
    pub elf: Vec<u8>,
    pub symbol: String,
    pub layout: KernelLayout,
}

#[derive(Clone, Debug)]
pub struct KernelLayout {
    pub block: [u32; 3],
    pub shared_mem: u32,
    pub param_bytes: u32,
    pub slots: Vec<CubinSlot>,
}

pub trait CubinLoader: GpuStream {
    fn load_cubin(&mut self, image: Cubin) -> GpuResult<Self::Kernel>;
}

pub struct CubinCompiler<C>(C);

pub type SassCubinDriver<B, C> = CompiledDevice<B, CubinCompiler<C>>;

impl<B: CubinLoader, C: FnMut(SplashKernel<'_>) -> GpuResult<Cubin>> SassCubinDriver<B, C> {
    pub fn from_loader(loader: B, compile: C) -> GpuResult<Self> {
        Self::sm120(loader, CubinCompiler(compile))
    }
}

impl<B: CubinLoader, C: FnMut(SplashKernel<'_>) -> GpuResult<Cubin>>
    SplashGpuDevice for SassCubinDriver<B, C>
{
    fn compile_splash_ir(&mut self, kernel: SplashKernel<'_>) -> GpuResult<Self::Kernel> {
        self.stream.load_cubin((self.compiler.0)(kernel)?)
    }
}

impl KernelLayout {
    /// Pack named values into the compiler's constant-bank layout, including
    /// any gaps introduced by pointer alignment.
    pub fn pack<B>(&self, launch: Launch, args: &[(&str, KernelArg<'_, B>)],
        mut address: impl FnMut(&B, usize) -> GpuResult<u64>) -> GpuResult<Vec<u8>> {
        if self.block != launch.block || self.shared_mem != launch.shared_mem || launch.grid.contains(&0)
            || launch.grid[0] > i32::MAX as u32 || launch.grid[1] > 65535 || launch.grid[2] > 65535 {
            return Err("invalid NVIDIA launch dimensions or shared memory size".into());
        }
        if args.len() != self.slots.len() { return Err("kernel argument count mismatch".into()) }
        let mut bytes = vec![0; self.param_bytes as usize];
        for slot in &self.slots {
            let (_, arg) = args.iter().find(|(name, _)| *name == slot.name)
                .ok_or_else(|| format!("missing argument {}", slot.name))?;
            let (bits, width) = match (slot.kind, arg) {
                (SlotType::Buffer, KernelArg::Buffer(buf, offset)) => {
                    let ptr = address(buf, *offset)?;
                    if ptr == 0 || slot.alignment == 0 || ptr % u64::from(slot.alignment) != 0 {
                        return Err(format!("invalid buffer address for {}", slot.name));
                    }
                    (ptr, 8)
                }
                (SlotType::U32, KernelArg::U32(v)) => (u64::from(*v), 4),
                (SlotType::I32, KernelArg::I32(v)) => (u64::from(*v as u32), 4),
                (SlotType::U64, KernelArg::U64(v)) => (*v, 8),
                (SlotType::I64, KernelArg::I64(v)) => (*v as u64, 8),
                (SlotType::F32, KernelArg::F32(v)) => (u64::from(v.to_bits()), 4),
                _ => return Err(format!("kernel argument type mismatch for {}", slot.name)),
            };
            let dst = bytes.get_mut(slot.offset as usize..).and_then(|b| b.get_mut(..width))
                .ok_or("kernel slot exceeds parameter block")?;
            dst.copy_from_slice(&bits.to_le_bytes()[..width]);
        }
        Ok(bytes)
    }
}
