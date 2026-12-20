//! A guest-side encoder. All commands pass through split queues and BAR
//! accesses, including shader input, reply bytes and fence observations.
use super::*;
use crate::virtio_gpu_pci::tests::Driver;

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

    fn new(pci: &mut Driver, ctx: u32) -> Self {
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
        for n in [0, 4096, 1_000_000, 0, 64, 128, BUFFER, CAPACITY.into(), 2240, 4] { ring.u64(n); }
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

    fn publish(&mut self, pci: &mut Driver, cs: Writer, timeline: u32) -> u32 {
        assert!(cs.0.len() <= CAPACITY as usize);
        let at = self.cursor % CAPACITY;
        let first = cs.0.len().min((CAPACITY - at) as usize);
        pci.shm_write(self.base + BUFFER + u64::from(at), &cs.0[..first]);
        pci.shm_write(self.base + BUFFER, &cs.0[first..]);
        self.cursor = self.cursor.wrapping_add(cs.0.len() as u32);
        pci.shm_write(self.base + 64, &self.cursor.to_le_bytes());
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
        cs.count(0);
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
fn shader(factor: u32) -> Vec<u32> {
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

fn pipeline(cs: &mut Writer) {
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
    let spirv = shader(7);
    cs.u64(spirv.len() as u64 * 4);
    cs.array(&spirv);
    cs.output(SHADER);
    cs.create(72, 32);
    cs.u32(0);
    cs.count(1);
    cs.words(&[0, 7, 1, 32]);
    cs.u64(0);
    cs.output(LAYOUT);
    cs.create(74, 33);
    cs.words(&[0, 1]);
    cs.count(1);
    cs.words(&[7, 1]);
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
    cs.words(&[0, 0, 1, 7]);
    for n in [0, 1, STORAGE, 0, 4096, 0] { cs.u64(n); }
    cs.count(0);
    cs.create(68, 30);
    cs.u32(0);
    cs.count(1);
    cs.u64(LAYOUT);
    cs.count(0);
    cs.output(PIPE_LAYOUT);
    cs.request(66, false);
    cs.u64(DEVICE);
    cs.u64(0);
    cs.count(1);
    cs.chain(29, &[]);
    cs.u32(0);
    cs.chain(18, &[]);
    cs.words(&[0, 32]);
    cs.u64(SHADER);
    cs.u64(5);
    cs.0.extend_from_slice(b"main\0\0\0\0");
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

fn record(cs: &mut Writer) {
    begin(cs);
    cs.cmd(93);
    cs.u32(1);
    cs.u64(PIPELINE);
    cs.cmd(103);
    cs.u32(1);
    cs.u64(PIPE_LAYOUT);
    cs.u32(0);
    cs.count(1);
    cs.u64(SET);
    cs.count(0);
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
    let mut pci = Driver::venus(VenusBackend::soft(1 << 20));
    let mut guest = Guest::new(&mut pci, 1);
    guest.init(&mut pci);
    let mut cs = Writer::default();
    pipeline(&mut cs);
    record(&mut cs);
    guest.submit(&mut pci, cs, 0);

    let data = guest.base + 8192;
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
        let result = input.wrapping_mul(7).wrapping_add(3);
        assert_eq!(pci.shm_read(data, 8), [input.to_le_bytes(), result.to_le_bytes()].concat());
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
    cs.words(&[0, 1, 37, 2, 2, 1, 1, 1, 1, 0, 16, 0]);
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
    cs.create(57, 15);
    cs.u32(0);
    cs.u64(IMAGE);
    cs.words(&[1, 37, 0, 0, 0, 0, 1, 0, 1, 0, 1]);
    cs.output(VIEW);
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
    cs.output(PASS);
    cs.create(80, 37);
    cs.u32(0);
    cs.u64(PASS);
    cs.count(1);
    cs.u64(VIEW);
    cs.words(&[2, 2, 1]);
    cs.output(FRAMEBUFFER);
    begin(&mut cs);
    cs.cmd(133);
    cs.info(43);
    cs.u64(PASS);
    cs.u64(FRAMEBUFFER);
    cs.words(&[0, 0, 2, 2]);
    cs.count(1);
    cs.words(&[0, 2]);
    cs.array(&[1f32.to_bits(), 0, 0.5f32.to_bits(), 1f32.to_bits()]);
    cs.u32(0);
    cs.cmd(135);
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
    guest.release(&mut pci, 3);
    guest.release(&mut pci, 2);
    guest.finish(&mut pci, true);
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
