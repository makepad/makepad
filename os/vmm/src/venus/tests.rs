//! A guest-side encoder. All commands pass through split queues and BAR
//! accesses, including shader input, reply bytes and fence observations.
use super::*;
use crate::GuestMemory;
use crate::virtio_gpu::{PinnedFrames, FEATURES, MAX_REQUEST};
use crate::virtio_gpu_pci::tests::Driver;
use makepad_os_core::hv::HvSharedFrame;
use std::collections::VecDeque;
use std::sync::atomic::AtomicU32;

mod x86;

const RING: u64 = 0x1234_5678_aabb_ccdd;
const BUFFER: u64 = 192;
const CAPACITY: u32 = 2048;
const INSTANCE: u64 = 0x100000001;
const PHYSICAL: u64 = 0x100000002;
const DEVICE: u64 = 0x100000003;
const QUEUE: u64 = 0x100000004;
const MEMORY: u64 = 0x100000005;
const STORAGE: u64 = 6;
const SHADER: u64 = 7;
const LAYOUT: u64 = 8;
const POOL: u64 = 9;
const SET: u64 = 10;
const PIPE_LAYOUT: u64 = 11;
const PIPELINE: u64 = 12;
const CMD_POOL: u64 = 13;
const CMD: u64 = 14;
const FENCE: u64 = 15;
const CACHE: u64 = 16;

impl Writer {
    fn request(&mut self, op: u32, reply: bool) { self.words(&[op, u32::from(reply)]); }

    fn info(&mut self, ty: u32) {
        self.u64(1);
        self.chain(ty, &[]);
    }

    fn output(&mut self, id: u64) {
        self.u64(0);
        self.u64(1);
        self.u64(id);
    }

    fn count(&mut self, n: u32) {
        self.u32(n);
        self.u64(n.into());
    }

    fn cstr(&mut self, value: &str) {
        self.u64(value.len() as u64 + 1);
        self.0.extend_from_slice(value.as_bytes());
        self.zeros((value.len() + 1).next_multiple_of(4) - value.len());
    }

    fn create(&mut self, op: u32, ty: u32) {
        self.request(op, false);
        self.u64(DEVICE);
        self.info(ty);
    }

    fn cmd(&mut self, op: u32) {
        self.request(op, false);
        self.u64(CMD);
    }
}

pub(super) struct Frame(pub HvSharedFrame, pub [AtomicU32; 4096]);

impl PinnedFrames for Frame {
    fn count(&self) -> usize { 1 }
    fn frame(&self, index: usize) -> (&HvSharedFrame, &[AtomicU32]) {
        assert_eq!(index, 0);
        (&self.0, &self.1[..(self.0.len / 4) as usize])
    }
}

struct Guest {
    ctx: u32,
    base: u64,
    seq: u64,
    cursor: u32,
}

impl Guest {
    fn send(&mut self, pci: &mut Driver, op: u32, timeline: u32, body: Writer) -> u32 {
        self.seq += 1;
        let mut req = Writer::default();
        req.words(&[op, 3]);
        req.u64(self.seq);
        req.words(&[self.ctx, timeline]);
        if op == 0x207 { req.words(&[body.0.len() as u32, 0]); }
        req.0.extend_from_slice(&body.0);
        let response = pci.command(&req.0);
        assert_eq!(&response[4..24], &req.0[4..24]);
        Reader::new(&response).u32().unwrap()
    }

    fn ok(&mut self, pci: &mut Driver, op: u32, body: Writer) {
        assert_eq!(self.send(pci, op, 0, body), 0x1100, "virtio-gpu command {op:x}");
    }

    fn resource(&self, slot: u32) -> u32 { self.ctx * 4 + slot }

    fn blob(&mut self, pci: &mut Driver, slot: u32, id: u64) {
        let mut b = Writer::default();
        b.words(&[self.resource(slot), 2, 1, 0]);
        b.u64(id);
        b.u64(4096);
        self.ok(pci, 0x10c, b);
        let mut map = Writer::default();
        map.words(&[self.resource(slot), 0]);
        map.u64(self.base + u64::from(slot) * 4096);
        assert_eq!(self.send(pci, 0x208, 0, map), 0x1106);
    }

    fn release(&mut self, pci: &mut Driver, slot: u32) {
        for op in [0x209, 0x102] {
            let mut resource = Writer::default();
            resource.words(&[self.resource(slot), 0]);
            self.ok(pci, op, resource);
        }
    }

    fn new(pci: &mut Driver, ctx: u32) -> Self { Self::with_idle_timeout(pci, ctx, 1_000_000) }

    fn with_idle_timeout(pci: &mut Driver, ctx: u32, idle: u64) -> Self {
        // Force both a split packet and u32 wrap on the first submit.
        let mut guest = Self { ctx, base: u64::from(ctx) * 16384, seq: 0, cursor: u32::MAX - 15 };
        let mut create = Writer::default();
        create.words(&[0, 4]);
        create.zeros(64);
        guest.ok(pci, 0x200, create);
        guest.blob(pci, 0, 0);
        guest.blob(pci, 1, 0);
        for at in [0, 64] { pci.shm_write(guest.base + at, &guest.cursor.to_le_bytes()); }
        let mut ring = Writer::default();
        ring.request(188, false);
        ring.u64(RING);
        ring.u64(1);
        ring.chain(1000384000, &[1000384006, 1000384007]);
        ring.words(&[0, 3_000_000, 0, guest.resource(0)]);
        for n in [0, 4096, idle, 0, 64, 128, BUFFER, CAPACITY.into(), 2240, 4] { ring.u64(n); }
        guest.ok(pci, 0x207, ring);
        guest
    }

    fn stream(&self) -> Writer {
        let mut cs = Writer::default();
        cs.request(178, false);
        cs.u64(1);
        cs.u32(self.resource(1));
        cs.u64(0);
        cs.u64(4096);
        cs
    }

    /// A command as Linux sends those that nothing waits for: without a fence.
    fn unfenced(&self, op: u32, body: impl FnOnce(&mut Writer)) -> Vec<u8> {
        let mut data = Writer::default();
        body(&mut data);
        let mut req = Writer::default();
        req.words(&[op, 0, 0, 0, if op == 0x208 { 0 } else { self.ctx }, 0]);
        if op == 0x207 { req.words(&[data.0.len() as u32, 0]); }
        req.0.extend_from_slice(&data.0);
        req.0
    }

    /// vkWaitRingSeqnoMESA, then the export of `id` to `slot` and its mapping.
    fn export(&self, seqno: u32, slot: u32, id: u64) -> [Vec<u8>; 3] {
        [
            self.unfenced(0x207, |w| {
                w.request(253, false);
                w.u64(RING);
                w.u64(seqno.into());
            }),
            self.unfenced(0x10c, |w| {
                w.words(&[self.resource(slot), 2, 1, 0]);
                w.u64(id);
                w.u64(4096);
            }),
            self.unfenced(0x208, |w| {
                w.words(&[self.resource(slot), 0]);
                w.u64(self.base + u64::from(slot) * 4096);
            }),
        ]
    }

    fn write(&mut self, pci: &mut Driver, cs: Writer) {
        assert!(cs.0.len() <= CAPACITY as usize);
        let at = self.cursor % CAPACITY;
        let first = cs.0.len().min((CAPACITY - at) as usize);
        pci.shm_write(self.base + BUFFER + u64::from(at), &cs.0[..first]);
        pci.shm_write(self.base + BUFFER, &cs.0[first..]);
        self.cursor = self.cursor.wrapping_add(cs.0.len() as u32);
        pci.shm_write(self.base + 64, &self.cursor.to_le_bytes());
    }

    fn publish(&mut self, pci: &mut Driver, cs: Writer, timeline: u32) -> u32 {
        self.write(pci, cs);
        let mut control = Writer::default();
        control.request(190, false);
        control.u64(RING);
        control.words(&[self.cursor, 0]);
        control.request(253, false);
        control.u64(RING);
        control.u64(self.cursor.into());
        self.send(pci, 0x207, timeline, control)
    }

    fn submit(&mut self, pci: &mut Driver, cs: Writer, timeline: u32) {
        let response = self.publish(pci, cs, timeline);
        let head = Reader::new(&pci.shm_read(self.base, 4)).u32().unwrap();
        assert_eq!((response, head), (0x1100, self.cursor));
    }

    fn finish(&mut self, pci: &mut Driver, healthy: bool) {
        if healthy {
            let mut destroy = Writer::default();
            destroy.request(189, false);
            destroy.u64(RING);
            self.ok(pci, 0x207, destroy);
        }
        self.release(pci, 1);
        self.release(pci, 0);
        self.ok(pci, 0x201, Writer::default());
    }

    fn init(&mut self, pci: &mut Driver) {
        self.init_with_extensions(pci, &[]);
    }

    fn init_with_extensions(&mut self, pci: &mut Driver, extensions: &[&str]) {
        let mut cs = self.stream();
        cs.request(0, true);
        cs.info(1);
        cs.u32(0);
        cs.u64(0);
        cs.count(0);
        cs.count(0);
        cs.output(INSTANCE);
        cs.request(2, true);
        cs.u64(INSTANCE);
        cs.u64(1);
        cs.count(1);
        cs.u64(PHYSICAL);
        for op in [6, 8] {
            cs.request(op, true);
            cs.u64(PHYSICAL);
            cs.u64(1);
        }
        cs.u64(32);
        cs.u64(16);
        cs.request(11, true);
        cs.u64(PHYSICAL);
        cs.info(3);
        cs.u32(0);
        cs.count(1);
        cs.chain(2, &[]);
        cs.words(&[0, 0]);
        cs.count(1);
        cs.u32(1f32.to_bits());
        cs.count(0);
        cs.count(extensions.len() as u32);
        for name in extensions { cs.cstr(name); }
        cs.u64(0);
        cs.output(DEVICE);
        cs.request(17, true);
        cs.u64(DEVICE);
        cs.words(&[0, 0]);
        cs.u64(1);
        cs.u64(QUEUE);
        cs.create(21, 5);
        cs.u64(4096);
        cs.u32(0);
        cs.output(MEMORY);
        self.submit(pci, cs, 0);
        let bytes = pci.shm_read(self.base + 4096, 1536);
        let mut r = Reader::new(&bytes);
        assert_eq!(r.u64(), Ok(0));
        r.ptr().unwrap();
        assert_eq!(r.u64(), Ok(INSTANCE));
        assert_eq!(r.u64(), Ok(2));
        r.ptr().unwrap();
        assert_eq!(r.count(), Ok(1));
        assert_eq!(r.u64(), Ok(PHYSICAL));
        assert_eq!(r.u32(), Ok(6));
        r.ptr().unwrap();
        assert_eq!(r.u32(), Ok(API));
        r.skip(868 - 4).unwrap();
        assert_eq!(r.u32(), Ok(8));
        r.ptr().unwrap();
        assert_eq!(r.u32(), Ok(2));
        r.array(32).unwrap();
        assert_eq!(r.u32(), Ok(6));
        r.skip(472 - 16).unwrap();
        assert_eq!(r.u64(), Ok(11));
        r.ptr().unwrap();
        assert_eq!(r.u64(), Ok(DEVICE));
        assert_eq!(r.u32(), Ok(17));
        r.ptr().unwrap();
        assert_eq!(r.u64(), Ok(QUEUE));
        self.blob(pci, 2, MEMORY);
    }
}

// SPIR-V 1.3. Single invocation, binding 0, data[1] = data[0] * factor + 3.
pub(super) fn shader(factor: u32) -> Vec<u32> {
    let mut code = vec![0x07230203, 0x00010300, 0, 20, 0];
    let mut inst = |op, args: &[u32]| {
        code.push(((args.len() + 1) as u32) << 16 | op);
        code.extend_from_slice(args);
    };
    inst(17, &[1]); // Shader
    inst(14, &[0, 1]);
    inst(15, &[5, 13, 0x6e69616d, 0]);
    inst(16, &[13, 17, 1, 1, 1]);
    inst(71, &[4, 6, 4]); // ArrayStride
    inst(71, &[5, 2]); // Block
    inst(72, &[5, 0, 35, 0]);
    inst(71, &[8, 34, 0]);
    inst(71, &[8, 33, 0]);
    inst(19, &[1]);
    inst(33, &[2, 1]);
    inst(21, &[3, 32, 0]);
    inst(29, &[4, 3]);
    inst(30, &[5, 4]);
    inst(32, &[6, 12, 5]);
    inst(32, &[7, 12, 3]);
    inst(59, &[6, 8, 12]);
    for (id, value) in [(9, 0), (10, 1), (11, factor), (12, 3)] { inst(43, &[3, id, value]); }
    inst(54, &[1, 13, 0, 2]);
    inst(248, &[14]);
    inst(65, &[7, 15, 8, 9, 9]);
    inst(65, &[7, 16, 8, 9, 10]);
    inst(61, &[3, 17, 15]);
    inst(132, &[3, 18, 17, 11]);
    inst(128, &[3, 19, 18, 12]);
    inst(62, &[16, 19]);
    inst(253, &[]);
    inst(56, &[]);
    code
}

fn pipeline(cs: &mut Writer, dynamic: Option<u32>, entry: &str, spirv: &[u32]) {
    let ty = if dynamic.is_some() { 9 } else { 7 };
    cs.create(50, 12);
    cs.u32(0);
    cs.u64(4096);
    cs.words(&[32, 0]);
    cs.count(0);
    cs.output(STORAGE);
    cs.request(28, false);
    for id in [DEVICE, STORAGE, MEMORY, 0] { cs.u64(id); }
    cs.create(59, 16);
    cs.u32(0);
    cs.u64(spirv.len() as u64 * 4);
    cs.array(spirv);
    cs.output(SHADER);
    cs.create(72, 32);
    cs.u32(0);
    cs.count(1);
    cs.words(&[0, ty, 1, 32]);
    cs.u64(0);
    cs.output(LAYOUT);
    cs.create(74, 33);
    cs.words(&[0, 1]);
    cs.count(1);
    cs.words(&[ty, 1]);
    cs.output(POOL);
    cs.request(77, false);
    cs.u64(DEVICE);
    cs.info(34);
    cs.u64(POOL);
    cs.count(1);
    cs.u64(LAYOUT);
    cs.u64(1);
    cs.u64(SET);
    cs.request(79, false);
    cs.u64(DEVICE);
    cs.count(1);
    cs.chain(35, &[]);
    cs.u64(SET);
    cs.words(&[0, 0, 1, ty]);
    let range = 4096 - u64::from(dynamic.unwrap_or(0));
    for n in [0, 1, STORAGE, 0, range, 0] { cs.u64(n); }
    cs.count(0);
    cs.create(68, 30);
    cs.u32(0);
    cs.count(1);
    cs.u64(LAYOUT);
    cs.count(0);
    cs.output(PIPE_LAYOUT);
    cs.create(61, 17);
    cs.u32(0);
    cs.u64(0);
    cs.u64(0);
    cs.output(CACHE);
    cs.request(66, false);
    cs.u64(DEVICE);
    cs.u64(CACHE);
    cs.count(1);
    cs.chain(29, &[]);
    cs.u32(0);
    cs.chain(18, &[]);
    cs.words(&[0, 32]);
    cs.u64(SHADER);
    cs.cstr(entry);
    cs.u64(0);
    cs.u64(PIPE_LAYOUT);
    cs.u64(0);
    cs.u32(u32::MAX);
    cs.output(PIPELINE);
}

fn begin(cs: &mut Writer) {
    cs.create(85, 39);
    cs.words(&[0, 0]);
    cs.output(CMD_POOL);
    cs.request(88, false);
    cs.u64(DEVICE);
    cs.info(40);
    cs.u64(CMD_POOL);
    cs.u32(0);
    cs.count(1);
    cs.u64(CMD);
    cs.cmd(90);
    cs.info(42);
    cs.u32(0);
    cs.u64(0);
}

fn record(cs: &mut Writer, dynamic: Option<u32>) {
    begin(cs);
    let bind = |cs: &mut Writer| {
        cs.cmd(93);
        cs.u32(1);
        cs.u64(PIPELINE);
    };
    if dynamic.is_none() { bind(cs); }
    cs.cmd(103);
    cs.u32(1);
    cs.u64(PIPE_LAYOUT);
    cs.u32(0);
    cs.count(1);
    cs.u64(SET);
    cs.count(u32::from(dynamic.is_some()));
    if let Some(offset) = dynamic {
        cs.u32(offset);
        bind(cs);
    }
    cs.cmd(110);
    cs.words(&[1, 1, 1]);
    cs.cmd(126);
    cs.words(&[0x800, 0x4000, 0]);
    cs.count(1);
    cs.chain(46, &[]);
    cs.words(&[0x40, 0x2000]);
    cs.count(0);
    cs.count(0);
    cs.cmd(91);
    cs.create(35, 8);
    cs.u32(0);
    cs.output(FENCE);
}

#[test]
fn pci_venus_shader_dispatch_and_coherent_readback() {
    compute_readback(None, "main", &shader(7), 7);
}

#[test]
fn pci_venus_dynamic_storage_bound_before_the_pipeline() {
    compute_readback(Some(32), "main", &shader(7), 7);
}

#[test]
fn pci_venus_makepad_compute_storage_descriptor_readback() {
    use makepad_shader::makepad_live_id::LiveId;
    use makepad_shader::shader_ir::*;
    use makepad_shader::shader_ir_spirv::reemit_spirv;
    use makepad_shader::spirv::{ADDRESSING_LOGICAL, CAP_SHADER, OP_CAPABILITY, OP_MEMORY_MODEL, SC_STORAGE_BUFFER};
    use makepad_shader::spirv_read::{SpirvEntry, SpirvModule, SpirvReflection, SpirvResource};

    // Keep the storage buffer in set 0. Only the host may resolve its GPU address.
    let mut ir = IrModule::new();
    let array = ir.ty(IrTy::Array(TY_U32, 0));
    let global = ir.global(IrGlobalKind::Io(IrIo::Storage(true)), LiveId(1), array);
    let mut f = IrFunction::new("kernel_main".into(), TY_VOID);
    f.entry = Some(IrEntry { stage: IrStage::Compute, inputs: vec![], outputs: vec![] });
    let data = f.expr(ExprKind::Global(global), array);
    let [zero, one, factor, bias] = [0, 1, 13, 3].map(|n| f.expr(ExprKind::Lit(IrLit::U32(n)), TY_U32));
    let src = f.expr(ExprKind::Index(data, zero), TY_U32);
    let dst = f.expr(ExprKind::Index(data, one), TY_U32);
    let product = f.expr(ExprKind::Binary(BinOp::Mul, src, factor), TY_U32);
    let sum = f.expr(ExprKind::Binary(BinOp::Add, product, bias), TY_U32);
    f.body.push(Stmt::Assign(dst, sum));
    ir.functions.push(f);
    let entry = SpirvEntry { stage: IrStage::Compute, func: 0, name: "kernel_main".into() };
    let resource = SpirvResource {
        global, set: 0, binding: 0, storage_class: SC_STORAGE_BUFFER,
        writable: true, combined: false, integer_texels: false,
    };
    let reflection = SpirvReflection { resources: vec![resource], ..Default::default() };
    let module = SpirvModule { ir, entries: vec![entry], reflection };
    let code = reemit_spirv(&module, 0, false, 0).unwrap();
    let mut words = &code[5..];
    loop {
        let len = (words[0] >> 16) as usize;
        assert!(len > 0);
        match words[0] & 0xffff {
            OP_CAPABILITY => assert_eq!(&words[1..len], &[CAP_SHADER]),
            OP_MEMORY_MODEL => { assert_eq!(words[1], ADDRESSING_LOGICAL); break; }
            _ => {}
        }
        words = &words[len..];
    }
    compute_readback(Some(64), "kernel_main", &code, 13);
}

fn compute_readback(dynamic: Option<u32>, entry: &str, spirv: &[u32], factor: u32) {
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    let mut guest = Guest::new(&mut pci, 1);
    guest.init(&mut pci);
    let mut cs = Writer::default();
    pipeline(&mut cs, dynamic, entry, spirv);
    record(&mut cs, dynamic);
    guest.submit(&mut pci, cs, 0);

    let data = guest.base + 8192 + u64::from(dynamic.unwrap_or(0));
    for input in [41u32, 0xffff_fffe] {
        pci.shm_write(data, &input.to_le_bytes());
        let mut cs = guest.stream();
        cs.request(37, true);
        cs.u64(DEVICE);
        cs.count(1);
        cs.u64(FENCE);
        cs.request(38, true);
        cs.u64(DEVICE);
        cs.u64(FENCE);
        cs.request(18, true);
        cs.u64(QUEUE);
        cs.count(1);
        cs.chain(4, &[]);
        cs.count(0);
        cs.u64(0);
        cs.count(1);
        cs.u64(CMD);
        cs.count(0);
        cs.u64(FENCE);
        cs.request(39, true);
        cs.u64(DEVICE);
        cs.count(1);
        cs.u64(FENCE);
        cs.u32(1);
        cs.u64(u64::MAX);
        cs.request(38, true);
        cs.u64(DEVICE);
        cs.u64(FENCE);
        guest.submit(&mut pci, cs, 1);
        let mut replies = Writer::default();
        replies.words(&[37, 0, 38, 1, 18, 0, 39, 0, 38, 0]);
        assert_eq!(pci.shm_read(guest.base + 4096, replies.0.len()), replies.0);
        let result = input.wrapping_mul(factor).wrapping_add(3);
        assert_eq!(pci.shm_read(data, 8), [input.to_le_bytes(), result.to_le_bytes()].concat());
        if dynamic.is_some() { assert_eq!(pci.shm_read(guest.base + 8192, 8), [0; 8]); }
    }
    guest.release(&mut pci, 2);
    let mut cs = Writer::default();
    for (op, id) in [(36, FENCE), (86, CMD_POOL), (67, PIPELINE), (69, PIPE_LAYOUT),
        (75, POOL), (73, LAYOUT), (60, SHADER), (51, STORAGE), (22, MEMORY)] {
        cs.request(op, false);
        cs.u64(DEVICE);
        cs.u64(id);
        cs.u64(0);
    }
    for (op, id) in [(12, DEVICE), (1, INSTANCE)] {
        cs.request(op, false);
        cs.u64(id);
        cs.u64(0);
    }
    guest.submit(&mut pci, cs, 0);
    guest.finish(&mut pci, true);
    assert!(!pci.pci.gpu.has_mappings());
}

/// Compiles only when told to, and reports when it is dropped.
struct SlowIsa {
    entered: mpsc::SyncSender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
    dropped: mpsc::SyncSender<()>,
}

impl IsaBackend for SlowIsa {
    fn compile_compute(&self, ir: &makepad_shader::shader_ir::IrModule, entry: u32)
        -> std::result::Result<(NativeKernel, makepad_shader::shader_ir_compute::ComputeLayout), String> {
        self.entered.send(()).unwrap();
        self.resume.lock().unwrap().recv_timeout(Duration::from_secs(5)).map_err(|e| e.to_string())?;
        makepad_os_gpu_exec::soft::MockIsaBackend.compile_compute(ir, entry)
    }

    fn compile_draw(&self, _: &makepad_shader::shader_ir::IrModule, _: &makepad_shader::shader_ir_draw::SassDrawInfo)
        -> std::result::Result<NativeDraw, String> { Err("no draws".into()) }
}

impl Drop for SlowIsa {
    fn drop(&mut self) { let _ = self.dropped.try_send(()); }
}

#[test]
fn destroying_a_context_does_not_wait_for_its_compile() {
    let (entered, compiling) = mpsc::sync_channel(1);
    let (resume, blocked) = mpsc::sync_channel(1);
    let (dropped, closed) = mpsc::sync_channel(1);
    let mut slow = Some(Arc::new(SlowIsa { entered, resume: Mutex::new(blocked), dropped }));
    let mut pci = Driver::venus(VenusBackend::new(move |_| {
        let isa: Arc<dyn IsaBackend> = match slow.take() {
            Some(isa) => isa,
            None => Arc::new(makepad_os_gpu_exec::soft::MockIsaBackend),
        };
        Ok((makepad_os_gpu_exec::soft::SoftContext::new(1 << 20), isa))
    }));
    let mut guest = Guest::new(&mut pci, 1);
    guest.init(&mut pci);
    let mut cs = guest.stream();
    pipeline(&mut cs, None, "main", &shader(5));
    guest.write(&mut pci, cs);
    let mut notify = Writer::default();
    notify.request(190, false);
    notify.u64(RING);
    notify.words(&[guest.cursor, 0]);
    guest.ok(&mut pci, 0x207, notify);
    compiling.recv_timeout(Duration::from_millis(800)).unwrap();

    guest.release(&mut pci, 2);
    let start = Instant::now();
    guest.finish(&mut pci, false);
    assert!(start.elapsed() < Duration::from_millis(500));
    assert!(closed.try_recv().is_err(), "the compile still owns its context");
    // The VM keeps working, and the same id names a fresh context.
    let mut next = Guest::new(&mut pci, 1);
    next.init(&mut pci);
    resume.send(()).unwrap();
    closed.recv_timeout(Duration::from_millis(800)).unwrap();
    next.release(&mut pci, 2);
    next.finish(&mut pci, true);
}

fn color_pass(cs: &mut Writer, view: u64, pass: u64, framebuffer: u64, [width, height]: [u32; 2]) {
    cs.create(82, 38);
    cs.u32(0);
    cs.count(1);
    cs.words(&[0, 37, 1, 1, 0, 2, 1, 0, 1]);
    cs.count(1);
    cs.words(&[0, 0]);
    cs.count(0);
    cs.count(1);
    cs.words(&[0, 2]);
    cs.u64(0);
    cs.u64(0);
    cs.count(0);
    cs.count(0);
    cs.output(pass);
    cs.create(80, 37);
    cs.u32(0);
    cs.u64(pass);
    cs.count(1);
    cs.u64(view);
    cs.words(&[width, height, 1]);
    cs.output(framebuffer);
}

fn begin_color(cs: &mut Writer, pass: u64, framebuffer: u64, [width, height]: [u32; 2], rgba: [f32; 4]) {
    begin(cs);
    cs.cmd(133);
    cs.info(43);
    cs.u64(pass);
    cs.u64(framebuffer);
    cs.words(&[0, 0, width, height]);
    cs.count(1);
    cs.words(&[0, 2]);
    cs.array(&rgba.map(f32::to_bits));
    cs.u32(0);
}

fn submit_commands(cs: &mut Writer) {
    cs.cmd(91);
    cs.request(18, true);
    cs.u64(QUEUE);
    cs.count(1);
    cs.chain(4, &[]);
    cs.count(0);
    cs.u64(0);
    cs.count(1);
    cs.u64(CMD);
    cs.count(0);
    cs.u64(0);
}

/// Mirror the HAL offscreen readback. A device-local image has a padded
/// pitch, while VkBufferImageCopy with zero row length must pack every row.
#[test]
fn pci_clear_and_copy_odd_sized_device_image_to_coherent_buffer() {
    const IMAGE: u64 = 20;
    const VIEW: u64 = 21;
    const PASS: u64 = 22;
    const FRAMEBUFFER: u64 = 23;
    const LOCAL: u64 = 24;
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    let mut guest = Guest::new(&mut pci, 1);
    guest.init(&mut pci);
    let mut cs = guest.stream();
    cs.create(54, 14);
    cs.words(&[0, 1, 37, 7, 5, 1, 1, 1, 1, 0, 16 | 4 | 1, 0]);
    cs.count(0);
    cs.u32(0);
    cs.output(IMAGE);
    cs.request(31, true);
    for id in [DEVICE, IMAGE, 1] { cs.u64(id); }
    cs.create(21, 5);
    cs.u64(256 * 5 + 128);
    cs.u32(1);
    cs.output(LOCAL);
    cs.request(29, false);
    for id in [DEVICE, IMAGE, LOCAL, 128] { cs.u64(id); }
    cs.create(57, 15);
    cs.u32(0);
    cs.u64(IMAGE);
    cs.words(&[1, 37, 0, 0, 0, 0, 1, 0, 1, 0, 1]);
    cs.output(VIEW);
    cs.create(50, 12);
    cs.u32(0);
    cs.u64(512);
    cs.words(&[2, 0]);
    cs.count(0);
    cs.output(STORAGE);
    cs.request(28, false);
    for id in [DEVICE, STORAGE, MEMORY, 16] { cs.u64(id); }
    color_pass(&mut cs, VIEW, PASS, FRAMEBUFFER, [7, 5]);
    begin_color(&mut cs, PASS, FRAMEBUFFER, [7, 5], [17.0 / 255.0, 34.0 / 255.0, 51.0 / 255.0, 1.0]);
    cs.cmd(135);
    cs.cmd(116);
    cs.u64(IMAGE);
    cs.u32(1);
    cs.u64(STORAGE);
    cs.count(1);
    cs.u64(4);
    cs.words(&[0, 0, 1, 0, 0, 1, 0, 0, 0, 7, 5, 1]);
    submit_commands(&mut cs);
    let data = guest.base + 8192;
    pci.shm_write(data, &[0xab; 164]);
    guest.submit(&mut pci, cs, 1);
    let mut expected = Writer::default();
    expected.u32(31);
    expected.u64(1);
    expected.u64(256 * 5);
    expected.u64(16);
    expected.u32(3);
    assert_eq!(pci.shm_read(guest.base + 4096, expected.0.len()), expected.0);
    assert_eq!(pci.shm_read(data, 20), [0xab; 20]);
    assert_eq!(pci.shm_read(data + 20, 140), [17, 34, 51, 255].repeat(35));
    assert_eq!(pci.shm_read(data + 160, 4), [0xab; 4]);
    guest.release(&mut pci, 2);
    guest.finish(&mut pci, true);
    assert!(!pci.pci.gpu.has_mappings());
}

#[test]
fn import_blob_and_clear_color_attachment_through_worker() {
    const IMAGE: u64 = 20;
    const VIEW: u64 = 21;
    const PASS: u64 = 22;
    const FRAMEBUFFER: u64 = 23;
    const IMPORT: u64 = 24;
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    let mut guest = Guest::new(&mut pci, 1);
    guest.init(&mut pci);
    guest.blob(&mut pci, 3, 0);
    let resource = guest.resource(3);
    let mut cs = guest.stream();
    cs.request(192, true);
    cs.u64(DEVICE);
    cs.u32(resource);
    cs.u64(1);
    cs.chain(1000384001, &[1000384003]);
    cs.request(21, false);
    cs.u64(DEVICE);
    cs.u64(1);
    cs.chain(5, &[1000384002, 1000060000]);
    cs.words(&[0, 0, resource]);
    cs.u64(4096);
    cs.u32(0);
    cs.output(IMPORT);
    cs.create(54, 14);
    cs.words(&[0, 1, 37, 2, 2, 1, 1, 1, 1, 0, 16 | 4, 0]);
    cs.count(0);
    cs.u32(0);
    cs.output(IMAGE);
    cs.request(139, false);
    cs.u64(DEVICE);
    cs.count(1);
    cs.chain(1000157001, &[]);
    cs.u64(IMAGE);
    cs.u64(IMPORT);
    cs.u64(0);
    for (kind, id) in [(5, 25), (1, VIEW)] {
        cs.create(57, 15);
        cs.u32(0);
        cs.u64(IMAGE);
        cs.words(&[kind, 37, 0, 0, 0, 0, 1, 0, 1, 0, 1]);
        cs.output(id);
    }
    color_pass(&mut cs, VIEW, PASS, FRAMEBUFFER, [2, 2]);
    begin_color(&mut cs, PASS, FRAMEBUFFER, [2, 2], [1.0, 0.0, 0.5, 1.0]);
    cs.cmd(135);
    submit_commands(&mut cs);
    guest.submit(&mut pci, cs, 1);
    let mut reply = Writer::default();
    reply.words(&[192, 0]);
    reply.u64(1);
    reply.chain(1000384001, &[1000384003]);
    reply.u64(4096);
    reply.words(&[1, 18, 0]);
    assert_eq!(pci.shm_read(guest.base + 4096, reply.0.len()), reply.0);
    for row in [0, 256] {
        assert_eq!(pci.shm_read(guest.base + 12288 + row, 12), [255, 0, 128, 255, 255, 0, 128, 255, 0, 0, 0, 0]);
    }
    // The layout supplies the immutable sampler. The null handle in the
    // write must never reach the worker as the descriptor's sampler.
    let mut cs = Writer::default();
    cs.create(70, 31);
    cs.zeros(16 * 4);
    cs.output(26);
    cs.create(72, 32);
    cs.u32(0);
    cs.count(1);
    cs.words(&[0, 1, 1, 16]);
    cs.u64(1);
    cs.u64(26);
    cs.output(LAYOUT);
    cs.create(74, 33);
    cs.words(&[0, 1]);
    cs.count(1);
    cs.words(&[1, 1]);
    cs.output(POOL);
    cs.create(77, 34);
    cs.u64(POOL);
    cs.count(1);
    cs.u64(LAYOUT);
    cs.u64(1);
    cs.u64(SET);
    cs.request(79, false);
    cs.u64(DEVICE);
    cs.count(1);
    cs.chain(35, &[]);
    cs.u64(SET);
    cs.words(&[0, 0, 1, 1]);
    cs.u64(1);
    cs.u64(0);
    cs.u64(VIEW);
    cs.u32(1);
    cs.u64(0);
    cs.u64(0);
    cs.count(0);
    guest.submit(&mut pci, cs, 0);
    guest.release(&mut pci, 3);
    guest.release(&mut pci, 2);
    guest.finish(&mut pci, true);
}

#[test]
fn pci_fullscreen_blit_binds_sampled_image_and_separate_sampler() {
    const SOURCE: u64 = 20;
    const VIEW: u64 = 21;
    const PASS: u64 = 22;
    const FRAMEBUFFER: u64 = 23;
    const COLOR: u64 = 24;
    const TARGET: u64 = 25;
    const SAMPLER: u64 = 26;
    const FRAGMENT: u64 = 27;
    let (vs, fs) = makepad_shader::shader_ir_spirv::fullscreen_blit_spirv();
    for immutable in [false, true] {
        let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
        let mut guest = Guest::new(&mut pci, 1);
        guest.init(&mut pci);
        let mut cs = guest.stream();
        for (image, view, offset, usage) in [(SOURCE, VIEW, 512, 4), (COLOR, TARGET, 0, 16)] {
            cs.create(54, 14);
            cs.words(&[0, 1, 37, 2, 2, 1, 1, 1, 1, 0, usage, 0]);
            cs.count(0);
            cs.u32(0);
            cs.output(image);
            cs.request(29, false);
            for id in [DEVICE, image, MEMORY, offset] { cs.u64(id); }
            cs.create(57, 15);
            cs.u32(0);
            cs.u64(image);
            cs.words(&[1, 37, 0, 0, 0, 0, 1, 0, 1, 0, 1]);
            cs.output(view);
        }
        color_pass(&mut cs, TARGET, PASS, FRAMEBUFFER, [2, 2]);
        cs.create(70, 31);
        cs.zeros(16 * 4);
        cs.output(SAMPLER);
        cs.create(72, 32);
        cs.u32(0);
        cs.count(2);
        cs.words(&[0, 2, 1, 16]);
        cs.u64(0);
        cs.words(&[1, 0, 1, 16]);
        cs.u64(u64::from(immutable));
        if immutable { cs.u64(SAMPLER); }
        cs.output(LAYOUT);
        cs.create(74, 33);
        cs.words(&[0, 1]);
        cs.count(2);
        cs.words(&[2, 1, 0, 1]);
        cs.output(POOL);
        cs.create(77, 34);
        cs.u64(POOL);
        cs.count(1);
        cs.u64(LAYOUT);
        cs.u64(1);
        cs.u64(SET);
        cs.request(79, false);
        cs.u64(DEVICE);
        cs.count(if immutable { 1 } else { 2 });
        for (binding, ty, sampler, view) in [(0, 2, 0, VIEW), (1, 0, SAMPLER, 0)] {
            if immutable && ty == 0 { continue }
            cs.chain(35, &[]);
            cs.u64(SET);
            cs.words(&[binding, 0, 1, ty]);
            cs.u64(1);
            cs.u64(sampler);
            cs.u64(view);
            cs.u32(1);
            cs.u64(0);
            cs.u64(0);
        }
        cs.count(0);
        cs.create(68, 30);
        cs.u32(0);
        cs.count(1);
        cs.u64(LAYOUT);
        cs.count(0);
        cs.output(PIPE_LAYOUT);
        guest.submit(&mut pci, cs, 0);
        for (id, code) in [(SHADER, &vs), (FRAGMENT, &fs)] {
            let mut cs = guest.stream();
            cs.create(59, 16);
            cs.u32(0);
            cs.u64(code.len() as u64 * 4);
            cs.array(code);
            cs.output(id);
            guest.submit(&mut pci, cs, 0);
        }
        let mut cs = guest.stream();
        cs.request(65, false);
        cs.u64(DEVICE);
        cs.u64(0);
        cs.count(1);
        cs.chain(28, &[]);
        cs.u32(0);
        cs.count(2);
        for (stage, id, name) in [(1, SHADER, "vertex_main"), (16, FRAGMENT, "fragment_main")] {
            cs.chain(18, &[]);
            cs.words(&[0, stage]);
            cs.u64(id);
            cs.cstr(name);
            cs.u64(0);
        }
        cs.info(19);
        cs.u32(0);
        cs.count(0);
        cs.count(0);
        cs.info(20);
        cs.words(&[0, 3, 0]);
        cs.u64(0);
        cs.info(22);
        cs.u32(0);
        cs.count(1);
        cs.words(&[0, 0, 2f32.to_bits(), 2f32.to_bits(), 0, 1f32.to_bits()]);
        cs.count(1);
        cs.words(&[0, 0, 2, 2]);
        cs.info(23);
        cs.words(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1f32.to_bits()]);
        cs.info(24);
        cs.words(&[0, 1, 0, 0]);
        cs.u64(0);
        cs.words(&[0, 0]);
        cs.u64(0);
        cs.info(26);
        cs.words(&[0, 0, 0, 1]);
        cs.u64(1);
        cs.words(&[0, 1, 0, 0, 1, 0, 0, 15]);
        cs.array(&[0; 4]);
        cs.u64(0);
        cs.u64(PIPE_LAYOUT);
        cs.u64(PASS);
        cs.u32(0);
        cs.u64(0);
        cs.u32(u32::MAX);
        cs.output(PIPELINE);
        guest.submit(&mut pci, cs, 0);

        let texels: [[u8; 8]; 2] = std::array::from_fn(|y| std::array::from_fn(|i| (y * 8 + i * 29 + 25) as u8));
        for (y, row) in (0..).zip(&texels) { pci.shm_write(guest.base + 8192 + 512 + 256 * y, row); }
        let mut cs = guest.stream();
        begin_color(&mut cs, PASS, FRAMEBUFFER, [2, 2], [1.0, 0.0, 0.5, 1.0]);
        cs.cmd(93);
        cs.u32(0);
        cs.u64(PIPELINE);
        cs.cmd(103);
        cs.u32(0);
        cs.u64(PIPE_LAYOUT);
        cs.u32(0);
        cs.count(1);
        cs.u64(SET);
        cs.count(0);
        cs.cmd(106);
        cs.words(&[3, 1, 0, 0]);
        cs.cmd(135);
        submit_commands(&mut cs);
        guest.submit(&mut pci, cs, 1);
        assert_eq!(pci.shm_read(guest.base + 4096, 8), 18u64.to_le_bytes());
        // The draw replaces the clear with a copy of the source.
        for (y, row) in (0..).zip(&texels) {
            for image in [0, 512] { assert_eq!(pci.shm_read(guest.base + 8192 + image + 256 * y, 8), row); }
        }
        guest.release(&mut pci, 2);
        guest.finish(&mut pci, true);
        assert!(!pci.pci.gpu.has_mappings());
    }
}

// A guest that draws triangles from clip positions in a push constant color.
const TARGETS: u64 = 40;
const DRAW_PASS: u64 = 41;
const DRAW_FRAMEBUFFER: u64 = 42;
const DRAW_VERTEX: u64 = 43;
const DRAW_FRAGMENT: u64 = 44;
const SIDE: u32 = 8;

fn draw_shaders() -> [Vec<u32>; 2] {
    use makepad_shader::spirv::*;
    [EXEC_MODEL_VERTEX, EXEC_MODEL_FRAGMENT].map(|stage| {
        let mut b = SpvBuilder::new();
        let f = b.type_f32();
        let v = b.type_vector(f, 4);
        let output = b.type_pointer(SC_OUTPUT, v);
        let out = b.global_variable(output, SC_OUTPUT, 0);
        let mut interface = vec![out];
        let source = if stage == EXEC_MODEL_VERTEX {
            b.decorate(out, DECO_BUILT_IN, &[BUILTIN_POSITION]);
            let input = b.type_pointer(SC_INPUT, v);
            let position = b.global_variable(input, SC_INPUT, 0);
            b.decorate(position, DECO_LOCATION, &[0]);
            interface.push(position);
            Err(position)
        } else {
            b.decorate(out, DECO_LOCATION, &[0]);
            let block = b.intern_type(OP_TYPE_STRUCT, &[v]);
            b.decorate(block, DECO_BLOCK, &[]);
            b.member_decorate(block, 0, DECO_OFFSET, &[0]);
            let ptr = b.type_pointer(SC_PUSH_CONSTANT, block);
            Ok(b.global_variable(ptr, SC_PUSH_CONSTANT, 0))
        };
        let void = b.type_void();
        let signature = b.type_function(void, &[]);
        let (main, label, value) = (b.id(), b.id(), b.id());
        b.entry_point(stage, main, "main", &interface);
        if stage == EXEC_MODEL_FRAGMENT { b.execution_mode(main, EXEC_MODE_ORIGIN_UPPER_LEFT); }
        spv_inst(&mut b.functions, OP_FUNCTION, &[void, main, 0, signature]);
        spv_inst(&mut b.functions, OP_LABEL, &[label]);
        let from = match source {
            Ok(push) => {
                let ptr = b.type_pointer(SC_PUSH_CONSTANT, v);
                let (zero, field) = (b.const_u32(0), b.id());
                spv_inst(&mut b.functions, OP_ACCESS_CHAIN, &[ptr, field, push, zero]);
                field
            }
            Err(position) => position,
        };
        spv_inst(&mut b.functions, OP_LOAD, &[v, value, from]);
        spv_inst(&mut b.functions, OP_STORE, &[out, value]);
        spv_inst(&mut b.functions, OP_RETURN, &[]);
        spv_inst(&mut b.functions, OP_FUNCTION_END, &[]);
        b.finish()
    })
}

/// An image of SIDE x SIDE texels and its view, whose id is one higher.
fn draw_image(cs: &mut Writer, id: u64, offset: u64, [format, samples, usage]: [u32; 3]) {
    cs.create(54, 14);
    cs.words(&[0, 1, format, SIDE, SIDE, 1, 1, 1, samples, 0, usage, 0]);
    cs.count(0);
    cs.u32(0);
    cs.output(id);
    cs.request(29, false);
    for id in [DEVICE, id, TARGETS, offset] { cs.u64(id); }
    cs.create(57, 15);
    cs.u32(0);
    cs.u64(id);
    cs.words(&[1, format, 0, 0, 0, 0, if format == 126 { 2 } else { 1 }, 0, 1, 0, 1]);
    cs.output(id + 1);
}

/// `images` are [format, samples, load op, view]. The roles are the color, its
/// resolve, the depth and its resolve, as indices into `images`.
fn draw_pass(cs: &mut Writer, images: &[([u32; 3], u64)], roles: [u32; 4]) {
    let reference = |cs: &mut Writer, index: u32| {
        cs.chain(1000109001, &[]);
        cs.words(&[index, 2, 1]);
    };
    cs.create(167, 1000109004);
    cs.u32(0);
    cs.count(images.len() as u32);
    for &([format, samples, load], _) in images {
        cs.chain(1000109000, &[]);
        cs.words(&[0, format, samples, load, 0, 2, 1, 0, 1]);
    }
    let [color, resolve, depth, depth_resolve] = roles;
    cs.count(1);
    cs.chain(1000109002, &[1000199001]);
    cs.words(&[1, 0]);
    cs.u64(1);
    reference(cs, depth_resolve);
    cs.words(&[0, 0, 0]);
    cs.count(0);
    cs.count(1);
    reference(cs, color);
    cs.u64(1);
    reference(cs, resolve);
    cs.u64(1);
    reference(cs, depth);
    for _ in 0..3 { cs.count(0); }
    cs.output(DRAW_PASS);
    cs.create(80, 37);
    cs.u32(0);
    cs.u64(DRAW_PASS);
    cs.count(images.len() as u32);
    for &(_, view) in images { cs.u64(view); }
    cs.words(&[SIDE, SIDE, 1]);
    cs.output(DRAW_FRAMEBUFFER);
}

fn draw_pipeline(cs: &mut Writer, id: u64, compare: u32, samples: u32) {
    cs.request(65, false);
    cs.u64(DEVICE);
    cs.u64(0);
    cs.count(1);
    cs.chain(28, &[]);
    cs.u32(0);
    cs.count(2);
    for (stage, shader) in [(1, DRAW_VERTEX), (16, DRAW_FRAGMENT)] {
        cs.chain(18, &[]);
        cs.words(&[0, stage]);
        cs.u64(shader);
        cs.cstr("main");
        cs.u64(0);
    }
    cs.info(19);
    cs.u32(0);
    cs.count(1);
    cs.words(&[0, 16, 0]);
    cs.count(1);
    cs.words(&[0, 0, 109, 0]);
    cs.info(20);
    cs.words(&[0, 3, 0]);
    cs.u64(0);
    cs.info(22);
    cs.words(&[0, 1]);
    cs.u64(0);
    cs.u32(1);
    cs.u64(0);
    cs.info(23);
    cs.words(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1f32.to_bits()]);
    cs.info(24);
    cs.words(&[0, samples, 0, 0]);
    cs.u64(1);
    cs.words(&[u32::MAX, 0, 0]);
    cs.info(25);
    cs.words(&[0, 1, 1, compare, 0, 0]);
    cs.zeros(16 * 4);
    cs.info(26);
    cs.words(&[0, 0, 0, 1]);
    cs.u64(1);
    cs.words(&[1, 1, 7, 0, 1, 7, 0, 15]);
    cs.array(&[0; 4]);
    cs.info(27);
    cs.u32(0);
    cs.count(2);
    cs.words(&[0, 1]);
    cs.u64(PIPE_LAYOUT);
    cs.u64(DRAW_PASS);
    cs.u32(0);
    cs.u64(0);
    cs.u32(u32::MAX);
    cs.output(id);
}

/// Target memory, a vertex and readback buffer, the shaders and their layout.
fn draw_guest(pci: &mut Driver) -> Guest {
    let mut guest = Guest::new(pci, 1);
    guest.init_with_extensions(pci, &["VK_KHR_create_renderpass2", "VK_KHR_depth_stencil_resolve"]);
    let mut cs = Writer::default();
    cs.create(21, 5);
    cs.u64(16384);
    cs.u32(1);
    cs.output(TARGETS);
    cs.create(50, 12);
    cs.u32(0);
    cs.u64(4096);
    cs.words(&[2 | 0x80, 0]);
    cs.count(0);
    cs.output(STORAGE);
    cs.request(28, false);
    for id in [DEVICE, STORAGE, MEMORY, 0] { cs.u64(id); }
    cs.create(68, 30);
    cs.u32(0);
    cs.count(0);
    cs.count(1);
    cs.words(&[16, 0, 16]);
    cs.output(PIPE_LAYOUT);
    for (id, code) in [DRAW_VERTEX, DRAW_FRAGMENT].into_iter().zip(draw_shaders()) {
        cs.create(59, 16);
        cs.u32(0);
        cs.u64(code.len() as u64 * 4);
        cs.array(&code);
        cs.output(id);
    }
    guest.submit(pci, cs, 0);
    guest
}

fn draw_begin(cs: &mut Writer, clears: &[[f32; 4]]) {
    begin(cs);
    cs.cmd(168);
    cs.info(43);
    cs.u64(DRAW_PASS);
    cs.u64(DRAW_FRAMEBUFFER);
    cs.words(&[0, 0, SIDE, SIDE]);
    cs.count(clears.len() as u32);
    for clear in clears {
        cs.words(&[0, 2]);
        cs.array(&clear.map(f32::to_bits));
    }
    cs.info(1000109005);
    cs.u32(0);
    cs.cmd(94);
    cs.u32(0);
    cs.count(1);
    cs.words(&[0., 0., SIDE as f32, SIDE as f32, 0., 1.].map(f32::to_bits));
}

/// Draw triangle `index` of the vertex buffer.
fn draw_triangle(cs: &mut Writer, pipeline: u64, index: u32, scissor: [u32; 4], color: [f32; 4]) {
    cs.cmd(93);
    cs.u32(0);
    cs.u64(pipeline);
    cs.cmd(95);
    cs.u32(0);
    cs.count(1);
    cs.words(&scissor);
    cs.cmd(132);
    cs.u64(PIPE_LAYOUT);
    cs.words(&[16, 0, 16]);
    cs.u64(16);
    cs.words(&color.map(f32::to_bits));
    cs.cmd(105);
    cs.u32(0);
    cs.count(1);
    cs.u64(STORAGE);
    cs.u64(1);
    cs.u64(0);
    cs.cmd(106);
    cs.words(&[3, 1, index * 3, 0]);
}

fn draw_end(cs: &mut Writer) {
    cs.cmd(170);
    cs.info(1000109006);
}

fn draw_readback(cs: &mut Writer, image: u64, aspect: u32, offset: u64) {
    cs.cmd(116);
    cs.u64(image);
    cs.u32(6);
    cs.u64(STORAGE);
    cs.count(1);
    cs.u64(offset);
    cs.words(&[0, 0, aspect, 0, 0, 1, 0, 0, 0, SIDE, SIDE, 1]);
}

fn vertex_bytes(triangles: &[[[f32; 4]; 3]]) -> Vec<u8> {
    triangles.as_flattened().as_flattened().iter().flat_map(|v| v.to_le_bytes()).collect()
}

#[test]
fn pci_every_depth_compare_op_selects_draws_against_the_cleared_depth() {
    // Each recorded draw reserves its largest constant bank.
    let mut pci = Driver::venus(VenusBackend::soft(4 << 20));
    let mut guest = draw_guest(&mut pci);
    let mut cs = Writer::default();
    draw_image(&mut cs, 50, 0, [37, 1, 1 | 16]);
    draw_image(&mut cs, 52, 2048, [126, 1, 1 | 32]);
    draw_pass(&mut cs, &[([126, 1, 1], 53), ([37, 1, 1], 51)], [1, u32::MAX, 0, u32::MAX]);
    guest.submit(&mut pci, cs, 0);
    for op in 0..8 {
        let mut cs = Writer::default();
        draw_pipeline(&mut cs, 60 + u64::from(op), op, 1);
        guest.submit(&mut pci, cs, 0);
    }
    let data = guest.base + 8192;
    let planes = [0.25f32, 0.5, 0.75];
    pci.shm_write(data, &vertex_bytes(&planes.map(|z| [[-1., -1., z, 1.], [3., -1., z, 1.], [-1., 3., z, 1.]])));
    let mut cs = Writer::default();
    draw_begin(&mut cs, &[[0.5, 0., 0., 0.], [0., 0., 1., 1.]]);
    // One column for each op and one row for each plane.
    for op in 0..8 {
        for plane in 0..3 { draw_triangle(&mut cs, 60 + u64::from(op), plane, [op, plane, 1, 1], [1., 0., 0., 1.]); }
        guest.submit(&mut pci, std::mem::take(&mut cs), 0);
    }
    let mut cs = guest.stream();
    draw_end(&mut cs);
    draw_readback(&mut cs, 50, 1, 512);
    draw_readback(&mut cs, 52, 2, 1024);
    submit_commands(&mut cs);
    guest.submit(&mut pci, cs, 1);
    let passes = [[0, 0, 0], [1, 0, 0], [0, 1, 0], [1, 1, 0], [0, 0, 1], [1, 0, 1], [0, 1, 1], [1, 1, 1]];
    for (op, passes) in (0u64..).zip(passes) {
        for (plane, pass) in (0u64..).zip(passes) {
            let at = data + (plane * u64::from(SIDE) + op) * 4;
            assert_eq!(pci.shm_read(at + 512, 4), if pass == 1 { [255, 0, 0, 255] } else { [0, 0, 255, 255] }, "{op} {plane}");
            let depth = if pass == 1 { planes[plane as usize] } else { 0.5 };
            assert_eq!(pci.shm_read(at + 1024, 4), depth.to_le_bytes(), "{op} {plane}");
        }
    }
    guest.release(&mut pci, 2);
    guest.finish(&mut pci, true);
}

#[test]
fn pci_multisampled_half_float_pass_resolves_like_the_resolve_command() {
    const COLOR: u64 = 50;
    const RESOLVED: u64 = 52;
    const DEPTH: u64 = 54;
    const DEPTH_RESOLVED: u64 = 56;
    const COPY: u64 = 58;
    const MIRROR: u64 = 60;
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    let mut guest = draw_guest(&mut pci);
    let mut cs = Writer::default();
    for (i, (id, image)) in (0..).zip([
        (COLOR, [97, 4, 1 | 16]), (RESOLVED, [97, 1, 1 | 4 | 16]), (DEPTH, [126, 4, 32 | 0x40]), (DEPTH_RESOLVED, [126, 1, 1 | 32]),
        (COPY, [97, 1, 1 | 2]), (MIRROR, [37, 1, 1 | 2]),
    ]) { draw_image(&mut cs, id, i * 2048, image); }
    guest.submit(&mut pci, cs, 0);
    let mut cs = Writer::default();
    let attachments = [([97, 4, 1], COLOR + 1), ([97, 1, 2], RESOLVED + 1), ([126, 4, 1], DEPTH + 1), ([126, 1, 2], DEPTH_RESOLVED + 1)];
    draw_pass(&mut cs, &attachments, [0, 1, 2, 3]);
    draw_pipeline(&mut cs, PIPELINE, 6, 4); // GREATER_OR_EQUAL, reversed depth
    guest.submit(&mut pci, cs, 0);
    let data = guest.base + 8192;
    // Triangles left of a vertical edge that leaves one, two or three of the
    // four samples of column one covered, then a farther one over everything.
    let left_of = |edge: f32, z: f32| {
        let x = 2. * edge / SIDE as f32 - 1.;
        [[x, -9., z, 1.], [x, 9., z, 1.], [x - 18., 0., z, 1.]]
    };
    let triangles = [left_of(1.25, 0.75), left_of(1.5, 0.75), left_of(1.75, 0.75), left_of(9., 0.25)];
    pci.shm_write(data, &vertex_bytes(&triangles));
    let mut cs = guest.stream();
    draw_begin(&mut cs, &[[0.; 4], [0.; 4], [0.5, 0., 0., 0.]]);
    for row in 0..3 { draw_triangle(&mut cs, PIPELINE, row, [0, row, SIDE, 1], [4., -2., 0.5, 1.]); }
    draw_triangle(&mut cs, PIPELINE, 3, [0, 0, SIDE, SIDE], [9.; 4]);
    draw_end(&mut cs);
    cs.cmd(122);
    cs.u64(COLOR);
    cs.u32(6);
    cs.u64(COPY);
    cs.u32(7);
    cs.count(1);
    cs.words(&[1, 0, 0, 1, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0, SIDE, SIDE, 1]);
    cs.cmd(114);
    cs.u64(COPY);
    cs.u32(6);
    cs.u64(MIRROR);
    cs.u32(7);
    cs.count(1);
    for corners in [[SIDE, 0, 0, 0, SIDE, 1], [0, 0, 0, SIDE, SIDE, 1]] {
        cs.words(&[1, 0, 0, 1]);
        cs.u64(2);
        cs.words(&corners);
    }
    cs.u32(0);
    guest.submit(&mut pci, cs, 0);
    let mut cs = guest.stream();
    for (image, aspect, offset) in [(RESOLVED, 1, 512), (COPY, 1, 1024), (MIRROR, 1, 1536), (DEPTH_RESOLVED, 2, 1792)] {
        draw_readback(&mut cs, image, aspect, offset);
    }
    submit_commands(&mut cs);
    guest.submit(&mut pci, cs, 1);
    for (row, covered) in (0u64..).zip([0.25f32, 0.5, 0.75, 0.]) {
        let inside = if row < 3 { 1. } else { 0. };
        for (x, fraction) in (0u64..).zip([inside, covered, 0.]) {
            let texel: Vec<u8> = [4., -2., 0.5, 1.].into_iter()
                .flat_map(|v: f32| makepad_os_gpu_exec::half_bits(if fraction == 0. { 0. } else { v * fraction }).to_le_bytes()).collect();
            for offset in [512, 1024] {
                assert_eq!(pci.shm_read(data + offset + row * 64 + x * 8, 8), texel, "{offset} {row} {x}");
            }
            let byte = |v: f32| (v.clamp(0., 1.) * fraction * 255. + 0.5) as u8;
            let red = (4. * fraction).min(1.);
            assert_eq!(pci.shm_read(data + 1536 + row * 32 + (7 - x) * 4, 4),
                [(red * 255. + 0.5) as u8, 0, byte(0.5), byte(1.)], "{row} {x}");
        }
    }
    // Sample zero lies 0.375 pixels from the left edge of its pixel.
    let depth = [0, 1, 2, 3].map(|row| f32::from_le_bytes(pci.shm_read(data + 1792 + row * 32 + 4, 4).try_into().unwrap()));
    assert_eq!(depth, [0.5, 0.75, 0.75, 0.5]);
    guest.release(&mut pci, 2);
    guest.finish(&mut pci, true);
}

#[test]
fn pci_descriptor_update_rolls_into_the_next_slot_and_copies_into_dispatch() {
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    let mut guest = Guest::new(&mut pci, 1);
    guest.init_with_extensions(&mut pci, &["VK_KHR_storage_buffer_storage_class"]);
    let mut cs = Writer::default();
    pipeline(&mut cs, None, "main", &shader(7));
    guest.submit(&mut pci, cs, 0);

    let mut cs = Writer::default();
    cs.create(72, 32);
    cs.u32(0);
    cs.count(2);
    for binding in [3, 4] {
        cs.words(&[binding, 7, 1, 32]);
        cs.u64(0);
    }
    cs.output(30);
    cs.create(74, 33);
    cs.words(&[0, 1]);
    cs.count(1);
    cs.words(&[7, 2]);
    cs.output(31);
    cs.create(77, 34);
    cs.u64(31);
    cs.count(1);
    cs.u64(30);
    cs.u64(1);
    cs.u64(32);
    cs.request(79, false);
    cs.u64(DEVICE);
    cs.count(1);
    cs.chain(35, &[]);
    cs.u64(32);
    cs.words(&[3, 0, 2, 7]);
    for n in [0, 2, STORAGE, 256, 8, STORAGE, 512, u64::MAX, 0] { cs.u64(n); }
    cs.count(1);
    cs.chain(36, &[]);
    cs.u64(32);
    cs.words(&[4, 0]);
    cs.u64(SET);
    cs.words(&[0, 0, 1]);
    record(&mut cs, None);
    guest.submit(&mut pci, cs, 0);
    let data = guest.base + 8192;
    pci.shm_write(data + 512, &41u32.to_le_bytes());
    let mut cs = guest.stream();
    cs.request(18, true);
    cs.u64(QUEUE);
    cs.count(1);
    cs.chain(4, &[]);
    cs.count(0);
    cs.u64(0);
    cs.count(1);
    cs.u64(CMD);
    cs.count(0);
    cs.u64(FENCE);
    guest.submit(&mut pci, cs, 1);
    assert_eq!(pci.shm_read(data, 8), [0; 8]);
    assert_eq!(pci.shm_read(data + 256, 8), [0; 8]);
    assert_eq!(pci.shm_read(data + 512, 8), [41u32.to_le_bytes(), 290u32.to_le_bytes()].concat());
    guest.release(&mut pci, 2);
    guest.finish(&mut pci, true);
}

#[test]
fn pci_memory_budget_tracks_only_the_querying_context() {
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    let mut guest = Guest::new(&mut pci, 1);
    let mut other = Guest::new(&mut pci, 2);
    guest.init_with_extensions(&mut pci, &["VK_EXT_memory_budget", "VK_KHR_storage_buffer_storage_class"]);
    other.init(&mut pci);
    let mut cs = guest.stream();
    for step in 0..3 {
        match step {
            1 => {
                cs.create(21, 5);
                cs.u64(8192);
                cs.u32(1);
                cs.output(80);
            }
            2 => {
                cs.request(22, false);
                cs.u64(DEVICE);
                cs.u64(80);
                cs.u64(0);
            }
            _ => {}
        }
        cs.request(152, true);
        cs.u64(PHYSICAL);
        cs.u64(1);
        cs.chain(1000059006, &[1000237000]);
        cs.u64(32);
        cs.u64(16);
    }
    guest.submit(&mut pci, cs, 0);
    let bytes = pci.shm_read(guest.base + 4096, 3 * 780);
    let mut r = Reader::new(&bytes);
    for used in [4096, 12288, 4096] {
        assert_eq!(r.u32(), Ok(152));
        r.ptr().unwrap();
        assert_eq!(r.chain(1000059006, &[1000237000]), Ok(vec![1000237000]));
        for first in [1 << 20, used] {
            r.array(16).unwrap();
            assert_eq!(r.u64(), Ok(first));
            for _ in 1..16 { r.null().unwrap(); }
        }
        r.skip(472).unwrap();
    }
    assert_eq!(r.remaining(), 0);
    for g in [&mut guest, &mut other] {
        g.release(&mut pci, 2);
        g.finish(&mut pci, true);
    }
    assert!(!pci.pci.gpu.has_mappings());
}

#[test]
fn pci_ring_survives_a_full_heap_and_serves_a_smaller_retry() {
    const RETRY: u64 = 80;
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    let mut guest = Guest::new(&mut pci, 1);
    guest.init(&mut pci);
    let mut cs = guest.stream();
    let mut expected = Writer::default();
    // Over the heap, then over what is left of it, then a size that fits.
    for (size, result) in [(2 << 20, -2i32), (1 << 20, -2), (4096, 0)] {
        cs.request(21, true);
        cs.u64(DEVICE);
        cs.info(5);
        cs.u64(size);
        cs.u32(0);
        cs.output(RETRY);
        expected.words(&[21, result as u32]);
        expected.u64(1);
        expected.u64(if result == 0 { RETRY } else { 0 });
    }
    guest.submit(&mut pci, cs, 0);
    assert_eq!(pci.shm_read(guest.base + 4096, expected.0.len()), expected.0);
    guest.blob(&mut pci, 3, RETRY);
    pci.shm_write(guest.base + 12288, &[7; 4]);
    assert_eq!(pci.shm_read(guest.base + 12288, 4), [7; 4]);
    guest.release(&mut pci, 3);
    guest.release(&mut pci, 2);
    guest.finish(&mut pci, true);
    assert!(!pci.pci.gpu.has_mappings());
}

/// The guest kernel closes a blob on controlq while vkFreeMemory uses the ring,
/// and an exported file may hold the blob much longer.
#[test]
fn pci_blob_resource_outlives_its_freed_memory() {
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    let mut guest = Guest::new(&mut pci, 1);
    guest.init(&mut pci);
    pci.shm_write(guest.base + 8192, &[0x5a; 16]);
    let mut cs = Writer::default();
    cs.request(22, false);
    for n in [DEVICE, MEMORY, 0] { cs.u64(n); }
    // The ID and its bytes are free for new memory at once.
    cs.create(21, 5);
    cs.u64(4096);
    cs.u32(0);
    cs.output(MEMORY);
    guest.submit(&mut pci, cs, 0);
    guest.blob(&mut pci, 3, MEMORY);
    assert_eq!(pci.shm_read(guest.base + 8192, 16), [0x5a; 16]);
    assert_eq!(pci.shm_read(guest.base + 12288, 16), [0; 16]);
    guest.release(&mut pci, 2);
    pci.shm_write(guest.base + 12288, &[7; 4]);
    assert_eq!(pci.shm_read(guest.base + 12288, 4), [7; 4]);
    guest.release(&mut pci, 3);
    guest.finish(&mut pci, true);
    assert!(!pci.pci.gpu.has_mappings());
}

#[test]
fn malformed_stream_is_sticky_and_context_local() {
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    let mut bad = Guest::new(&mut pci, 1);
    let mut good = Guest::new(&mut pci, 2);
    let mut cs = bad.stream();
    cs.request(6, true);
    cs.u64(PHYSICAL); // never assigned in this context
    cs.u64(1);
    assert_eq!(bad.publish(&mut pci, cs, 0), 0x1200);
    assert_eq!(pci.shm_read(bad.base + 4096, 16), [0; 16]);
    assert_ne!(pci.shm_read(bad.base + 128, 4)[0] & 2, 0);
    let mut cs = good.stream();
    cs.request(137, true);
    cs.u64(1);
    good.submit(&mut pci, cs, 0);
    assert_eq!(pci.shm_read(good.base + 4096 + 16, 4), API.to_le_bytes());
    assert_eq!(pci.shm_read(good.base + 128, 4)[0] & 6, 4);
    assert_ne!(pci.shm_read(bad.base + 128, 4)[0] & 2, 0);
    good.finish(&mut pci, true);
    bad.finish(&mut pci, false);
}

#[test]
fn indirect_reply_seeks_and_two_channel_sequence() {
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    let mut guest = Guest::new(&mut pci, 1);
    let mut control = Writer::default();
    control.request(191, false);
    control.u64(RING);
    control.u64(0);
    control.u32(0x88776655);
    control.request(251, false);
    control.u64(RING);
    control.u64(42);
    guest.ok(&mut pci, 0x207, control);
    assert_eq!(pci.shm_read(guest.base + 2240, 4), 0x88776655u32.to_le_bytes());
    let mut indirect = Writer::default();
    indirect.request(137, true);
    indirect.u64(1);
    pci.shm_write(guest.base + 3000, &indirect.0);
    let mut cs = guest.stream();
    cs.request(252, false);
    cs.u64(42);
    cs.request(179, false);
    cs.u64(4);
    cs.request(180, false);
    cs.count(1);
    cs.u32(guest.resource(0));
    cs.u64(3000);
    cs.u64(indirect.0.len() as u64);
    cs.u64(1);
    cs.u64(20);
    cs.count(0);
    cs.u32(0);
    guest.submit(&mut pci, cs, 0);
    let mut expected = Writer::default();
    expected.zeros(20);
    expected.words(&[137, 0, 1, 0, API]);
    assert_eq!(pci.shm_read(guest.base + 4096, 40), expected.0);
    guest.finish(&mut pci, true);
}

/// What the frame pool does with the next allocations.
enum Pool {
    /// Report the call, then stall it.
    Hold(mpsc::Sender<()>, mpsc::Receiver<()>),
    Refuse,
}

#[derive(Clone, Default)]
struct Frames {
    script: Arc<Mutex<VecDeque<Pool>>>,
    calls: Arc<AtomicU32>,
    shared: Arc<Mutex<Option<Arc<Shared>>>>,
}

impl Frames {
    fn driver(&self) -> Driver {
        let frames = self.clone();
        Driver::venus(VenusBackend { factory: Box::new(move |_| {
            let mut vk = software::renderer(1 << 20)?;
            let (script, calls) = (frames.script.clone(), frames.calls.clone());
            Arc::get_mut(&mut vk.shared).ok_or(Fatal)?.allocator = Some((PAGE, Arc::new(move |size| {
                calls.fetch_add(1, Ordering::SeqCst);
                let step = script.lock().unwrap().pop_front();
                match step {
                    Some(Pool::Refuse) => return Err(DeviceError::OutOfMemory),
                    Some(Pool::Hold(entered, resume)) => {
                        entered.send(()).unwrap();
                        resume.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    None => {}
                }
                SharedBlob::pinned(Frame(HvSharedFrame { len: size, ..Default::default() }, [const { AtomicU32::new(0) }; 4096]))
            })));
            *frames.shared.lock().unwrap() = Some(vk.shared.clone());
            Ok(vk)
        }), ..VenusBackend::soft(0) })
    }

    /// The decoder stalls in its next allocation, between the two channels.
    fn hold(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, stalled) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        self.script.lock().unwrap().push_back(Pool::Hold(entered, paused));
        (stalled, resume)
    }

    fn exports(&self) -> Vec<u64> {
        let shared = self.shared.lock().unwrap().clone().unwrap();
        let mut ids: Vec<_> = shared.registry.lock().unwrap().exports.keys().copied().collect();
        ids.sort();
        ids
    }
}

fn allocate(cs: &mut Writer, id: u64, kind: u32, import: Option<u32>) {
    cs.request(21, false);
    cs.u64(DEVICE);
    cs.u64(1);
    if let Some(resource) = import {
        cs.chain(5, &[1000384002]);
        cs.u32(resource);
    } else {
        cs.chain(5, &[]);
    }
    cs.u64(4096);
    cs.u32(kind);
    cs.output(id);
}

#[test]
fn an_unfenced_export_sees_the_allocation_it_waited_for() {
    const FIRST: u64 = 99;
    #[derive(Clone, Copy, PartialEq)]
    enum Case { Reuse, Refused, Device, Import }
    for case in [Case::Reuse, Case::Refused, Case::Device, Case::Import] {
        let frames = Frames::default();
        let mut pci = frames.driver();
        let mut guest = Guest::new(&mut pci, 1);
        guest.init(&mut pci);
        let old = guest.base + 2 * 4096;
        let new = guest.base + 3 * 4096;
        pci.shm_write(old, &1u32.to_le_bytes());
        pci.shm_write(guest.base + 4096, &7u32.to_le_bytes());

        // The ring frees this memory ID and allocates it again, behind a stall.
        let (_stalled, resume) = frames.hold();
        if case == Case::Refused { frames.script.lock().unwrap().push_back(Pool::Refuse); }
        let calls = frames.calls.load(Ordering::SeqCst);
        let mut cs = Writer::default();
        allocate(&mut cs, FIRST, 0, None);
        cs.request(22, false);
        for id in [DEVICE, MEMORY, 0] { cs.u64(id); }
        allocate(&mut cs, MEMORY, u32::from(case == Case::Device), (case == Case::Import).then(|| guest.resource(1)));
        guest.write(&mut pci, cs);
        let heads = pci.kick(&guest.export(guest.cursor, 3, MEMORY));
        assert_eq!(pci.completed(&heads), []);
        // The device goes on, and nothing was reserved for the export.
        let mut display = Writer::default();
        display.words(&[0x100, 0, 0, 0, 0, 0]);
        assert_eq!(Reader::new(&pci.command(&display.0)).u32(), Ok(0x1101));
        assert_eq!(pci.completed(&heads), []);
        resume.send(()).unwrap();

        let made = matches!(case, Case::Reuse | Case::Import);
        let expected = if made { [(0, 0x1100), (1, 0x1100), (2, 0x1106)] } else { [(0, 0x1100), (1, 0x1203), (2, 0x1203)] };
        assert_eq!(pci.wait(&heads), expected);
        assert_eq!(frames.exports(), if made { vec![FIRST, MEMORY] } else { vec![FIRST] });
        let own = u32::from(matches!(case, Case::Reuse | Case::Refused));
        assert_eq!(frames.calls.load(Ordering::SeqCst) - calls, 1 + own, "each allocation takes its frames once");
        if case == Case::Refused {
            let mut cs = Writer::default();
            allocate(&mut cs, MEMORY, 0, None);
            guest.write(&mut pci, cs);
            let heads = pci.kick(&guest.export(guest.cursor, 3, MEMORY));
            assert_eq!(pci.wait(&heads), [(0, 0x1100), (1, 0x1100), (2, 0x1106)]);
        }
        if case != Case::Device {
            let word = |pci: &mut Driver, at| Reader::new(&pci.shm_read(at, 4)).u32().unwrap();
            assert_eq!(word(&mut pci, new), if case == Case::Import { 7 } else { 0 });
            pci.shm_write(new, &42u32.to_le_bytes());
            assert_eq!(word(&mut pci, old), 1, "the freed memory is not the new one");
            guest.release(&mut pci, 3);
        }
        guest.release(&mut pci, 2);
        guest.finish(&mut pci, true);
    }
}

#[test]
fn an_unfenced_ring_destruction_waits_for_the_running_command() {
    // Closing the ring alone must wake the device, also if its cursor stays.
    for progress in [true, false] {
        let frames = Frames::default();
        let mut pci = frames.driver();
        let mut guest = Guest::new(&mut pci, 1);
        guest.init(&mut pci);
        let head = guest.cursor;
        let (stalled, resume) = frames.hold();
        let mut cs = Writer::default();
        allocate(&mut cs, 99, 0, None);
        if !progress {
            // The outer command stays at the cursor while its last part waits.
            cs.request(252, false);
            cs.u64(42);
            pci.shm_write(guest.base + 3000, &cs.0);
            let len = cs.0.len() as u64;
            cs = Writer::default();
            cs.request(180, false);
            cs.count(1);
            cs.u32(guest.resource(0));
            cs.u64(3000);
            cs.u64(len);
            cs.zeros(24); // no reply positions, dependencies or flags
        }
        guest.write(&mut pci, cs);
        let notify = guest.unfenced(0x207, |w| {
            w.request(190, false);
            w.u64(RING);
            w.words(&[guest.cursor, 0]);
        });
        let heads = pci.kick(&[notify]);
        assert_eq!(pci.wait(&heads), [(0, 0x1100)]);
        stalled.recv_timeout(Duration::from_secs(5)).unwrap();
        let destroy = guest.unfenced(0x207, |w| {
            w.request(189, false);
            w.u64(RING);
        });
        let [_, blob, map] = guest.export(0, 3, 0);
        let heads = pci.kick(&[destroy, blob, map]);
        assert_eq!(pci.completed(&heads), []);
        pci.wake.wait(Duration::ZERO);
        resume.send(()).unwrap();
        assert!(pci.wake.wait(Duration::from_secs(5)), "the device was not woken");
        assert_eq!(pci.wait(&heads), [(0, 0x1100), (1, 0x1100), (2, 0x1106)]);
        let end = if progress { guest.cursor } else { head };
        assert_eq!(pci.shm_read(guest.base, 4), end.to_le_bytes());
        for slot in [3, 2] { guest.release(&mut pci, slot); }
        guest.finish(&mut pci, false);
    }
}

#[test]
fn a_context_with_too_much_parked_work_stops_its_ring() {
    let frames = Frames::default();
    let mut pci = frames.driver();
    let mut guest = Guest::new(&mut pci, 1);
    guest.init(&mut pci);
    let (stalled, resume) = frames.hold();
    let mut cs = Writer::default();
    allocate(&mut cs, 98, 0, None);
    let end = guest.cursor.wrapping_add(cs.0.len() as u32);
    allocate(&mut cs, 99, 0, None);
    guest.write(&mut pci, cs);
    let [wait, ..] = guest.export(guest.cursor, 3, 99);
    let mut mem = GuestMemory::new();
    let gpu = &mut pci.pci.gpu;
    gpu.request(&mut mem, 0, 0, FEATURES, &wait);
    stalled.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut large = wait;
    large.resize(MAX_REQUEST, 0);
    let mut sent = 1;
    let done = loop {
        gpu.request(&mut mem, 0, sent, FEATURES, &large);
        sent += 1;
        let done = gpu.service(&mut mem);
        if !done.is_empty() { break done }
        assert!(sent < 32, "the parked work has no bound");
    };
    assert_eq!(done.len(), usize::from(sent));
    assert!(done.iter().all(|(_, _, data)| data[..4] == 0x1200u32.to_le_bytes()));
    // The guest sees the loss before it destroys the context, and the decoder
    // ends after the command it was in.
    assert_ne!(pci.shm_read(guest.base + 128, 4)[0] & 2, 0);
    pci.wake.wait(Duration::ZERO);
    resume.send(()).unwrap();
    assert!(pci.wake.wait(Duration::from_secs(5)), "the decoder did not stop");
    assert_eq!(pci.shm_read(guest.base, 4), end.to_le_bytes());
    assert_eq!(frames.exports(), [98, MEMORY]);
    guest.release(&mut pci, 2);
    guest.finish(&mut pci, false);
    // The same ID starts again with a healthy ring.
    let mut guest = Guest::new(&mut pci, 1);
    guest.init(&mut pci);
    guest.release(&mut pci, 2);
    guest.finish(&mut pci, true);
}

#[test]
fn destroying_a_context_cancels_a_wait_which_never_ends() {
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    for destroy in [true, false] {
        let guest = Guest::new(&mut pci, 1 + u32::from(!destroy));
        // The guest never writes this command.
        let mut requests = guest.export(guest.cursor.wrapping_add(16), 3, MEMORY).to_vec();
        if destroy { requests.push(guest.unfenced(0x201, |_| {})); }
        let heads = pci.kick(&requests);
        if destroy {
            assert_eq!(pci.wait(&heads), [(0, 0x1200), (1, 0x1200), (3, 0x1100), (2, 0x1203)]);
        } else {
            assert_eq!(pci.completed(&heads), []);
        }
    }
    // Stopping the VM does not wait for the second one either.
    drop(pci);
}

#[test]
fn a_ring_is_read_for_its_whole_idle_timeout() {
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    // The first heartbeat, after 1.5 s, would find the command as well.
    for (ctx, idle) in [(1, 1_000_000_000), (2, u64::MAX)] {
        let mut guest = Guest::with_idle_timeout(&mut pci, ctx, idle);
        guest.init(&mut pci);
        // The guest has just notified, so it does not notify again.
        thread::sleep(Duration::from_millis(10));
        let mut cs = guest.stream();
        cs.request(179, false);
        cs.u64(0);
        guest.write(&mut pci, cs);
        let start = Instant::now();
        while pci.shm_read(guest.base, 4) != guest.cursor.to_le_bytes() {
            assert!(start.elapsed() < Duration::from_millis(900), "the command was lost");
            thread::sleep(Duration::from_millis(1));
        }
        guest.release(&mut pci, 2);
        let start = Instant::now();
        guest.finish(&mut pci, true);
        assert!(start.elapsed() < Duration::from_millis(900));
    }
}
