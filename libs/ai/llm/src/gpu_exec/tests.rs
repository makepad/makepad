#![forbid(unsafe_code)]
use super::*;
use super::gemm::{GemmInput, GemmKernels, GemmShape};
use super::makepados_nv::{MakepadOsNvBridge, MakepadOsNvDriver};
use super::sass_cubin::{Cubin, CubinLoader, KernelLayout, SassCubinDriver};
use std::cell::RefCell;
use std::rc::Rc;

struct Buffer {
    owner: Rc<()>,
    data: Rc<RefCell<Vec<u8>>>,
}

type Command = Box<dyn Fn()>;
struct Graph(Rc<()>, Vec<Command>);

struct MockSplashGpuDevice {
    owner: Rc<()>,
    caps: DeviceCaps,
    recording: Option<Vec<Command>>,
}

impl MockSplashGpuDevice {
    fn new() -> Self {
        Self {
            owner: Rc::new(()),
            caps: DeviceCaps { name: "test".into(), sm_major: 12, sm_minor: 0, total_vram: 4096,
                supports_graphs: true, supports_fp8: true, supports_bf16_hmma: true, prefers_splash_gemm: false },
            recording: None,
        }
    }

    fn validate(&self, b: &Buffer, offset: usize, n: usize) -> GpuResult<()> {
        if Rc::ptr_eq(&self.owner, &b.owner) && b.data.borrow().get(offset..).is_some_and(|s| n <= s.len()) {
            Ok(())
        } else { Err("invalid device range".into()) }
    }

    fn enqueue(&mut self, command: Command) {
        if let Some(recording) = &mut self.recording { recording.push(command) } else { command() }
    }
}

impl GpuStream for MockSplashGpuDevice {
    type Buffer = Buffer;
    type Graph = Graph;
    type Kernel = String;

    fn caps(&self) -> &DeviceCaps { &self.caps }
    fn buffer_len(&self, buffer: &Self::Buffer) -> GpuResult<usize> {
        self.validate(buffer, 0, 0)?;
        Ok(buffer.data.borrow().len())
    }
    fn alloc(&mut self, bytes: usize) -> GpuResult<Buffer> {
        Ok(Buffer { owner: self.owner.clone(), data: Rc::new(RefCell::new(vec![0; bytes])) })
    }
    fn free(&mut self, buffer: Buffer) -> GpuResult<()> { self.validate(&buffer, 0, 0) }
    fn h2d(&mut self, dst: &Buffer, offset: usize, src: &[u8]) -> GpuResult<()> {
        self.sync()?;
        self.validate(dst, offset, src.len())?;
        dst.data.borrow_mut()[offset..offset + src.len()].copy_from_slice(src);
        Ok(())
    }
    fn d2h(&mut self, src: &Buffer, offset: usize, dst: &mut [u8]) -> GpuResult<()> {
        self.sync()?;
        self.validate(src, offset, dst.len())?;
        dst.copy_from_slice(&src.data.borrow()[offset..offset + dst.len()]);
        Ok(())
    }
    fn memset_zero(&mut self, dst: &Buffer, offset: usize, bytes: usize) -> GpuResult<()> {
        self.validate(dst, offset, bytes)?;
        let dst = dst.data.clone();
        self.enqueue(Box::new(move || dst.borrow_mut()[offset..offset + bytes].fill(0)));
        Ok(())
    }
    fn d2d(&mut self, dst: &Buffer, dst_offset: usize, src: &Buffer, src_offset: usize, bytes: usize) -> GpuResult<()> {
        self.validate(src, src_offset, bytes)?;
        self.validate(dst, dst_offset, bytes)?;
        let (src, dst) = (src.data.clone(), dst.data.clone());
        self.enqueue(Box::new(move || {
            let copy = src.borrow()[src_offset..src_offset + bytes].to_vec();
            dst.borrow_mut()[dst_offset..dst_offset + bytes].copy_from_slice(&copy);
        }));
        Ok(())
    }

    fn launch_kernel(&mut self, kernel: &String, launch: Launch, args: &[(&str, KernelArg<'_, Buffer>)]) -> GpuResult<()> {
        let [("w", KernelArg::Buffer(w, 0)), ("x", KernelArg::Buffer(x, 0)), ("dst", KernelArg::Buffer(dst, off)),
            ("rows", KernelArg::U32(rows)), ("tokens", KernelArg::U32(tokens)), ("k", KernelArg::U32(k)),
            ("dst_stride", KernelArg::U32(stride)), ("accumulate", KernelArg::U32(add))] = args else {
                return Err("unexpected GEMM parameters".into())
            };
        if kernel != "llm_gemm_f32" || launch != (Launch { block: [256, 1, 1],
            grid: [rows.div_ceil(16), tokens.div_ceil(16), 1], shared_mem: 0 }) {
            return Err("unexpected GEMM launch".into());
        }
        let (rows, tokens, k, stride, off, add) = (*rows as usize, *tokens as usize, *k as usize, *stride as usize, *off, *add);
        self.validate(w, 0, rows * k * 4)?;
        self.validate(x, 0, tokens * k * 4)?;
        self.validate(dst, off, ((tokens - 1) * stride + rows) * 4)?;
        let (w, x, dst) = (w.data.clone(), x.data.clone(), dst.data.clone());
        let read = |b: &[u8], at: usize| f32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        self.enqueue(Box::new(move || {
            let (w, x) = (w.borrow(), x.borrow());
            let mut dst = dst.borrow_mut();
            for token in 0..tokens {
                for row in 0..rows {
                    let at = off + 4 * (token * stride + row);
                    let mut sum = if add != 0 { read(&dst, at) } else { 0.0 };
                    for col in 0..k { sum += read(&w, 4 * (row*k+col)) * read(&x, 4 * (token*k+col)); }
                    dst[at..at + 4].copy_from_slice(&sum.to_le_bytes());
                }
            }
        }));
        Ok(())
    }

    fn sync(&mut self) -> GpuResult<()> {
        if self.recording.is_some() { Err("stream is capturing".into()) } else { Ok(()) }
    }
    fn begin_graph_capture(&mut self) -> GpuResult<()> {
        self.sync()?;
        self.recording = Some(Vec::new());
        Ok(())
    }
    fn end_graph_capture(&mut self) -> GpuResult<Graph> {
        Ok(Graph(self.owner.clone(), self.recording.take().ok_or("stream is outside capture")?))
    }
    fn launch_graph(&mut self, graph: &Graph) -> GpuResult<()> {
        self.sync()?;
        if !Rc::ptr_eq(&self.owner, &graph.0) { return Err("foreign graph".into()) }
        for command in &graph.1 { command(); }
        Ok(())
    }
    fn destroy_graph(&mut self, graph: Graph) -> GpuResult<()> {
        if !Rc::ptr_eq(&self.owner, &graph.0) { return Err("foreign graph".into()) }
        Ok(())
    }
}

impl SplashGpuDevice for MockSplashGpuDevice {
    fn compile_splash_ir(&mut self, kernel: SplashKernel<'_>) -> GpuResult<String> { Ok(kernel.entry.into()) }
}
impl CubinLoader for MockSplashGpuDevice {
    fn load_cubin(&mut self, image: Cubin) -> GpuResult<String> { Ok(image.symbol) }
}
impl MakepadOsNvBridge for MockSplashGpuDevice {
    type NativeImage = String;
    fn load_sass(&mut self, entry: String) -> GpuResult<String> { Ok(entry) }
}

fn mock_cubin(desc: SplashKernel<'_>) -> GpuResult<Cubin> {
    Ok(Cubin { elf: vec![], symbol: desc.entry.into(), layout: KernelLayout { block: [1; 3],
        slots: vec![], param_bytes: 0, shared_mem: 0 } })
}

fn exercise_prefill<D: SplashGpuDevice>(d: &mut D) {
    let kernels = GemmKernels::select(d, false, || panic!("SASS must not query vendor BLAS")).unwrap().unwrap();
    let w = d.alloc(3 * 17 * 4).unwrap();
    let x = d.alloc(2 * 17 * 4).unwrap();
    let out = d.alloc(2 * 5 * 4).unwrap();
    d.h2d(&out, 0, &[0x55; 40]).unwrap();
    d.h2d(&w, 0, &1f32.to_le_bytes().repeat(3*17)).unwrap();
    d.h2d(&x, 0, &2f32.to_le_bytes().repeat(2*17)).unwrap();
    let shape = GemmShape::new(3, 2, 17, 5).unwrap();
    assert!(kernels.launch(d, GemmInput::F32, shape, &x, &x, &out, 4, false).unwrap_err().contains("weights"));
    assert!(kernels.launch(d, GemmInput::F32, shape, &w, &x, &out, 12, false).unwrap_err().contains("output"));
    d.begin_graph_capture().unwrap();
    kernels.launch(d, GemmInput::F32, GemmShape::new(3, 2, 17, 5).unwrap(), &w, &x, &out, 4, false).unwrap();
    let graph = d.end_graph_capture().unwrap();
    let mut result = [0; 40];
    d.d2h(&out, 0, &mut result).unwrap();
    assert_eq!(result, [0x55; 40]);
    d.free(w).unwrap();
    for factor in [2., 3.] {
        d.h2d(&x, 0, &f32::to_le_bytes(factor).repeat(34)).unwrap();
        d.launch_graph(&graph).unwrap();
        d.d2h(&out, 0, &mut result).unwrap();
        for (i, bytes) in result.chunks_exact(4).enumerate() {
            if (1..=3).contains(&(i % 5)) { assert_eq!(bytes, &(17. * factor).to_le_bytes()); }
            else { assert_eq!(bytes, &[0x55; 4]); }
        }
    }
    d.destroy_graph(graph).unwrap();
    d.free(x).unwrap();
    d.free(out).unwrap();
}

#[test]
fn sass_backends_replay_padded_prefill_through_the_device_interface() {
    let mut cubin = SassCubinDriver::from_loader(MockSplashGpuDevice::new(), mock_cubin).unwrap();
    exercise_prefill(&mut cubin);
    fn compile(k: SplashKernel<'_>) -> GpuResult<String> { Ok(k.entry.into()) }
    let mut native = MakepadOsNvDriver::from_bridge(MockSplashGpuDevice::new(), compile).unwrap();
    exercise_prefill(&mut native);
}

#[test]
fn device_copy_capture_retains_allocations_and_checks_ranges() {
    let mut d = MockSplashGpuDevice::new();
    let src = d.alloc(4).unwrap();
    let dst = d.alloc(4).unwrap();
    let weak = Rc::downgrade(&src.data);
    d.h2d(&src, 1, &[5, 6]).unwrap();
    assert!(d.d2d(&dst, usize::MAX, &src, 0, 2).is_err());
    assert!(MockSplashGpuDevice::new().memset_zero(&dst, 0, 1).is_err());
    d.begin_graph_capture().unwrap();
    assert!(d.begin_graph_capture().is_err());
    d.d2d(&dst, 0, &src, 1, 2).unwrap();
    d.memset_zero(&dst, 1, 1).unwrap();
    let graph = d.end_graph_capture().unwrap();
    d.free(src).unwrap();
    assert!(weak.upgrade().is_some());
    d.launch_graph(&graph).unwrap();
    let mut result = [0; 4];
    d.d2h(&dst, 0, &mut result).unwrap();
    assert_eq!(result, [5, 0, 0, 0]);
    d.destroy_graph(graph).unwrap();
    assert!(weak.upgrade().is_none());
    d.caps.sm_major = 8;
    assert!(SassCubinDriver::from_loader(d, mock_cubin).is_err());
}
