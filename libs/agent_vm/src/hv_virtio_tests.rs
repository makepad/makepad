use super::*;
use alloc::collections::BTreeMap;
use makepad_agent_vm_proto::{encode_frame, FrameDecoder, Message, STREAM_CONTROL, STREAM_PTY, VSOCK_PORT};

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: usize = 1 << 20;
const QUEUE_SIZE: u16 = 8;

/// The guest's virtio driver, reduced to what a test needs: it sets a
/// device up through its registers and exchanges chains with it.
struct Driver {
    mem: VecGuestMem,
    next_buffer: u64,
    avail_idx: BTreeMap<u32, u16>,
    used_seen: BTreeMap<u32, u16>,
    next_desc: BTreeMap<u32, u16>,
    /// The writable buffers of each chain, by queue and head.
    buffers: BTreeMap<(u32, u16), Vec<Segment>>,
}

impl Driver {
    fn new() -> Self {
        Self {
            mem: VecGuestMem::new(RAM_BASE, RAM_SIZE),
            next_buffer: RAM_BASE + 0x40000,
            avail_idx: BTreeMap::new(),
            used_seen: BTreeMap::new(),
            next_desc: BTreeMap::new(),
            buffers: BTreeMap::new(),
        }
    }

    fn queue_base(queue: u32) -> u64 {
        RAM_BASE + 0x1000 + u64::from(queue) * 0x3000
    }

    /// The status handshake and every queue, as a Linux guest does it.
    fn init(&mut self, dev: &mut dyn MmioDevice, queues: u32) {
        assert_eq!(dev.mmio_read(reg::MAGIC, 4), u64::from(MMIO_MAGIC));
        assert_eq!(dev.mmio_read(reg::VERSION, 4), 2);
        dev.mmio_write(reg::STATUS, 4, 0, &mut self.mem);
        dev.mmio_write(reg::STATUS, 4, u64::from(status::ACKNOWLEDGE | status::DRIVER), &mut self.mem);
        dev.mmio_write(reg::DEVICE_FEATURES_SEL, 4, 1, &mut self.mem);
        let high = dev.mmio_read(reg::DEVICE_FEATURES, 4);
        assert_eq!(high & 1, 1, "VERSION_1 is offered");
        dev.mmio_write(reg::DEVICE_FEATURES_SEL, 4, 0, &mut self.mem);
        let low = dev.mmio_read(reg::DEVICE_FEATURES, 4);
        dev.mmio_write(reg::DRIVER_FEATURES_SEL, 4, 0, &mut self.mem);
        dev.mmio_write(reg::DRIVER_FEATURES, 4, low, &mut self.mem);
        dev.mmio_write(reg::DRIVER_FEATURES_SEL, 4, 1, &mut self.mem);
        dev.mmio_write(reg::DRIVER_FEATURES, 4, 1, &mut self.mem);
        let st = status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK;
        dev.mmio_write(reg::STATUS, 4, u64::from(st), &mut self.mem);
        assert_eq!(dev.mmio_read(reg::STATUS, 4), u64::from(st), "features accepted");
        for queue in 0..queues {
            let base = Self::queue_base(queue);
            dev.mmio_write(reg::QUEUE_SEL, 4, u64::from(queue), &mut self.mem);
            assert!(dev.mmio_read(reg::QUEUE_NUM_MAX, 4) >= u64::from(QUEUE_SIZE));
            dev.mmio_write(reg::QUEUE_NUM, 4, u64::from(QUEUE_SIZE), &mut self.mem);
            for (low, high, addr) in [
                (reg::QUEUE_DESC_LOW, reg::QUEUE_DESC_HIGH, base),
                (reg::QUEUE_DRIVER_LOW, reg::QUEUE_DRIVER_HIGH, base + 0x1000),
                (reg::QUEUE_DEVICE_LOW, reg::QUEUE_DEVICE_HIGH, base + 0x2000),
            ] {
                dev.mmio_write(low, 4, addr & 0xffff_ffff, &mut self.mem);
                dev.mmio_write(high, 4, addr >> 32, &mut self.mem);
            }
            dev.mmio_write(reg::QUEUE_READY, 4, 1, &mut self.mem);
            assert_eq!(dev.mmio_read(reg::QUEUE_READY, 4), 1);
        }
        dev.mmio_write(reg::STATUS, 4, u64::from(st | status::DRIVER_OK), &mut self.mem);
    }

    fn alloc(&mut self, len: u32) -> u64 {
        let gpa = self.next_buffer;
        self.next_buffer += u64::from(len.max(1)).next_multiple_of(16);
        gpa
    }

    /// Makes a chain available: `readable` holds the driver's data,
    /// `writable` the sizes of the buffers the device may fill.
    fn offer(&mut self, queue: u32, readable: &[&[u8]], writable: &[u32]) -> u16 {
        let base = Self::queue_base(queue);
        let mut segments = Vec::new();
        for data in readable {
            let gpa = self.alloc(data.len() as u32);
            self.mem.write(gpa, data).unwrap();
            segments.push((Segment { gpa, len: data.len() as u32 }, false));
        }
        let mut out = Vec::new();
        for len in writable {
            let segment = Segment { gpa: self.alloc(*len), len: *len };
            out.push(segment);
            segments.push((segment, true));
        }
        let first = *self.next_desc.entry(queue).or_default();
        for (i, (segment, write)) in segments.iter().enumerate() {
            let index = (first + i as u16) % QUEUE_SIZE;
            let last = i + 1 == segments.len();
            let flags = if *write { DESC_F_WRITE } else { 0 } | if last { 0 } else { DESC_F_NEXT };
            let entry = base + 16 * u64::from(index);
            self.mem.write(entry, &segment.gpa.to_le_bytes()).unwrap();
            self.mem.write(entry + 8, &segment.len.to_le_bytes()).unwrap();
            self.mem.write(entry + 12, &flags.to_le_bytes()).unwrap();
            self.mem.write(entry + 14, &((index + 1) % QUEUE_SIZE).to_le_bytes()).unwrap();
        }
        self.next_desc.insert(queue, (first + segments.len() as u16) % QUEUE_SIZE);
        let idx = self.avail_idx.entry(queue).or_default();
        self.mem.write(base + 0x1000 + 4 + 2 * u64::from(*idx % QUEUE_SIZE), &first.to_le_bytes()).unwrap();
        *idx = idx.wrapping_add(1);
        let idx = *idx;
        self.mem.write(base + 0x1000 + 2, &idx.to_le_bytes()).unwrap();
        self.buffers.insert((queue, first), out);
        first
    }

    fn notify(&mut self, dev: &mut dyn MmioDevice, queue: u32) -> bool {
        dev.mmio_write(reg::QUEUE_NOTIFY, 4, u64::from(queue), &mut self.mem)
    }

    /// The next chain the device returned: its head and what the device
    /// wrote into it.
    fn used(&mut self, queue: u32) -> Option<(u16, Vec<u8>)> {
        let base = Self::queue_base(queue) + 0x2000;
        let seen = self.used_seen.entry(queue).or_default();
        if read_u16(&self.mem, base + 2).unwrap() == *seen {
            return None;
        }
        let entry = base + 4 + 8 * u64::from(*seen % QUEUE_SIZE);
        *seen = seen.wrapping_add(1);
        let head = read_u32(&self.mem, entry).unwrap() as u16;
        let mut left = read_u32(&self.mem, entry + 4).unwrap() as usize;
        let mut data = Vec::new();
        for segment in self.buffers.remove(&(queue, head)).unwrap_or_default() {
            let take = left.min(segment.len as usize);
            let mut buf = vec![0u8; take];
            self.mem.read(segment.gpa, &mut buf).unwrap();
            data.extend(buf);
            left -= take;
        }
        Some((head, data))
    }
}

#[test]
fn mmio_registers_identify_and_negotiate() {
    let mut dev = VirtioMmio::new(VirtioConsoleDevice::new());
    let mut mem = VecGuestMem::new(RAM_BASE, 4096);
    assert_eq!(dev.mmio_read(reg::MAGIC, 4), 0x7472_6976);
    assert_eq!(dev.mmio_read(reg::VERSION, 4), 2);
    assert_eq!(dev.mmio_read(reg::DEVICE_ID, 4), u64::from(VIRTIO_ID_CONSOLE));
    assert_eq!(dev.mmio_read(reg::VENDOR_ID, 4), u64::from(MMIO_VENDOR));
    assert_eq!(dev.mmio_read(reg::MAGIC, 2), 0, "registers are 32 bits wide");
    assert_eq!(dev.mmio_read(reg::CONFIG, 2), 80, "the console's columns");
    assert_eq!(dev.mmio_read(reg::CONFIG + 2, 2), 24);
    assert_eq!(dev.mmio_read(reg::CONFIG + 0x80, 8), 0, "past the config space reads zero");

    // A queue beyond the device's count has no size; sizes must be a
    // power of two within the maximum.
    dev.mmio_write(reg::QUEUE_SEL, 4, 5, &mut mem);
    assert_eq!(dev.mmio_read(reg::QUEUE_NUM_MAX, 4), 0);
    dev.mmio_write(reg::QUEUE_SEL, 4, 0, &mut mem);
    assert_eq!(dev.mmio_read(reg::QUEUE_NUM_MAX, 4), 256);
    for bad in [0u64, 3, 100, 512] {
        dev.mmio_write(reg::QUEUE_NUM, 4, bad, &mut mem);
        dev.mmio_write(reg::QUEUE_READY, 4, 1, &mut mem);
        assert_eq!(dev.mmio_read(reg::QUEUE_READY, 4), 0, "size {bad} is refused");
    }

    // A legacy driver (no VERSION_1) or one that takes an unoffered
    // feature does not get FEATURES_OK.
    let want = status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK;
    dev.mmio_write(reg::STATUS, 4, u64::from(want), &mut mem);
    assert_eq!(dev.status() & status::FEATURES_OK, 0, "VERSION_1 was not accepted");
    dev.mmio_write(reg::DRIVER_FEATURES_SEL, 4, 1, &mut mem);
    dev.mmio_write(reg::DRIVER_FEATURES, 4, 1, &mut mem);
    dev.mmio_write(reg::DRIVER_FEATURES_SEL, 4, 0, &mut mem);
    dev.mmio_write(reg::DRIVER_FEATURES, 4, 1 << 7, &mut mem);
    dev.mmio_write(reg::STATUS, 4, u64::from(want), &mut mem);
    assert_eq!(dev.status() & status::FEATURES_OK, 0, "an unoffered feature");
    dev.mmio_write(reg::DRIVER_FEATURES, 4, 0, &mut mem);
    dev.mmio_write(reg::STATUS, 4, u64::from(want), &mut mem);
    assert_eq!(dev.status(), want);

    // Writing zero resets everything.
    dev.mmio_write(reg::STATUS, 4, 0, &mut mem);
    assert_eq!(dev.status(), 0);
    assert_eq!(dev.mmio_read(reg::QUEUE_READY, 4), 0);
}

#[test]
fn console_carries_bytes_both_ways() {
    let mut dev = VirtioMmio::new(VirtioConsoleDevice::new());
    let mut driver = Driver::new();
    driver.init(&mut dev, 2);

    // Guest to host, a chain of two buffers.
    driver.offer(1, &[b"Linux version 6.12\n", b"agent-init: up\n"], &[]);
    assert!(driver.notify(&mut dev, 1), "the interrupt goes up");
    assert_eq!(dev.device_mut().take_output(), b"Linux version 6.12\nagent-init: up\n");
    assert!(dev.irq_pending());
    assert_eq!(dev.mmio_read(reg::INTERRUPT_STATUS, 4), u64::from(INT_USED));
    dev.mmio_write(reg::INTERRUPT_ACK, 4, u64::from(INT_USED), &mut driver.mem);
    assert!(!dev.irq_pending());
    assert!(driver.used(1).is_some());

    // Host to guest: input waits for a buffer, then fills two of them.
    dev.device_mut().push_input(b"hello guest");
    assert!(!dev.poll(&mut driver.mem), "no buffer yet: nothing to interrupt for");
    driver.offer(0, &[], &[8]);
    driver.offer(0, &[], &[8]);
    assert!(driver.notify(&mut dev, 0));
    assert_eq!(driver.used(0).unwrap().1, b"hello gu");
    assert_eq!(driver.used(0).unwrap().1, b"est");
    // An empty input takes no buffer from the guest.
    driver.offer(0, &[], &[8]);
    assert!(!driver.notify(&mut dev, 0));
    assert!(driver.used(0).is_none());
}

#[test]
fn blk_reads_sectors_and_refuses_writes_when_read_only() {
    let mut image = vec![0u8; 4 * 512];
    for (i, byte) in image.iter_mut().enumerate() {
        *byte = (i / 512) as u8 + 1;
    }
    let mut dev = VirtioMmio::new(VirtioBlkDevice::new(Box::new(MemBlock(image)), true));
    assert_eq!(dev.mmio_read(reg::CONFIG, 8), 4, "capacity in sectors");
    assert_ne!(dev.mmio_read(reg::DEVICE_FEATURES, 4) & (1 << 5), 0, "read-only is announced");
    let mut driver = Driver::new();
    driver.init(&mut dev, 1);

    let header = |kind: u32, sector: u64| {
        let mut h = [0u8; 16];
        h[0..4].copy_from_slice(&kind.to_le_bytes());
        h[8..16].copy_from_slice(&sector.to_le_bytes());
        h
    };
    // Two sectors from sector 1, into split data buffers and a status.
    driver.offer(0, &[&header(BLK_T_IN, 1)], &[512, 512, 1]);
    assert!(driver.notify(&mut dev, 0));
    let (_, data) = driver.used(0).unwrap();
    assert_eq!(data.len(), 1025);
    assert!(data[..512].iter().all(|b| *b == 2) && data[512..1024].iter().all(|b| *b == 3));
    assert_eq!(data[1024], BLK_S_OK);

    // Past the end, a write to a read-only device, an unknown request:
    // each answered with a status, the data untouched.
    for (request, data, expect) in [
        (header(BLK_T_IN, 3), 1024u32, BLK_S_IOERR),
        (header(BLK_T_IN, u64::MAX), 512, BLK_S_IOERR),
        (header(BLK_T_IN, 0), 100, BLK_S_IOERR),
        (header(99, 0), 512, BLK_S_UNSUPP),
    ] {
        driver.offer(0, &[&request], &[data, 1]);
        driver.notify(&mut dev, 0);
        let (_, out) = driver.used(0).unwrap();
        assert_eq!(*out.last().unwrap(), expect, "request {request:?}");
        assert!(out[..out.len() - 1].iter().all(|b| *b == 0));
    }
    driver.offer(0, &[&header(BLK_T_OUT, 0), &[0xee; 512]], &[1]);
    driver.notify(&mut dev, 0);
    assert_eq!(driver.used(0).unwrap().1, [BLK_S_IOERR], "read-only");
    driver.offer(0, &[&header(BLK_T_GET_ID, 0)], &[20, 1]);
    driver.notify(&mut dev, 0);
    let (_, id) = driver.used(0).unwrap();
    assert!(id.starts_with(b"makepad-agent-vm") && id[20] == BLK_S_OK);

    // Writable: a write lands and reads back.
    let mut dev = VirtioMmio::new(VirtioBlkDevice::new(Box::new(MemBlock(vec![0u8; 2 * 512])), false));
    let mut driver = Driver::new();
    driver.init(&mut dev, 1);
    driver.offer(0, &[&header(BLK_T_OUT, 1), &[0xab; 512]], &[1]);
    driver.notify(&mut dev, 0);
    assert_eq!(driver.used(0).unwrap().1, [BLK_S_OK]);
    driver.offer(0, &[&header(BLK_T_IN, 1)], &[512, 1]);
    driver.notify(&mut dev, 0);
    let (_, data) = driver.used(0).unwrap();
    assert!(data[..512].iter().all(|b| *b == 0xab) && data[512] == BLK_S_OK);
}

fn vsock_packet(op: u16, guest_port: u32, host_port: u32, payload: &[u8], fwd_cnt: u32) -> Vec<u8> {
    let header = VsockHeader {
        src_cid: 3,
        dst_cid: VSOCK_CID_HOST,
        src_port: guest_port,
        dst_port: host_port,
        len: payload.len() as u32,
        kind: VSOCK_TYPE_STREAM,
        op,
        flags: 0,
        buf_alloc: 8192,
        fwd_cnt,
    };
    let mut out = header.encode().to_vec();
    out.extend_from_slice(payload);
    out
}

fn vsock_reply(data: &[u8]) -> (VsockHeader, &[u8]) {
    let mut raw = [0u8; VSOCK_HEADER];
    raw.copy_from_slice(&data[..VSOCK_HEADER]);
    (VsockHeader::decode(&raw), &data[VSOCK_HEADER..])
}

#[test]
fn vsock_carries_agent_vm_proto_frames() {
    let mut dev = VirtioMmio::new(VirtioVsockDevice::new(3));
    dev.device_mut().listen(VSOCK_PORT);
    assert_eq!(dev.mmio_read(reg::CONFIG, 8), 3, "the guest's context id");
    let mut driver = Driver::new();
    driver.init(&mut dev, 3);
    let guest_port = 1024;

    // A connection to a port nobody listens on is reset.
    driver.offer(1, &[&vsock_packet(VSOCK_OP_REQUEST, guest_port, 9999, &[], 0)], &[]);
    driver.offer(0, &[], &[4096]);
    driver.notify(&mut dev, 1);
    let (header, _) = vsock_reply(&driver.used(0).unwrap().1);
    assert_eq!((header.op, header.src_port, header.dst_port), (VSOCK_OP_RST, 9999, guest_port));
    assert!(dev.device_mut().accept().is_none());

    // The guest init connects to the protocol's port.
    driver.offer(1, &[&vsock_packet(VSOCK_OP_REQUEST, guest_port, VSOCK_PORT, &[], 0)], &[]);
    driver.offer(0, &[], &[4096]);
    driver.notify(&mut dev, 1);
    let (header, _) = vsock_reply(&driver.used(0).unwrap().1);
    assert_eq!(
        (header.op, header.src_cid, header.dst_cid, header.buf_alloc),
        (VSOCK_OP_RESPONSE, VSOCK_CID_HOST, 3, HOST_BUFFER as u32)
    );
    let conn = dev.device_mut().accept().expect("the connection");
    assert_eq!(conn, VsockConnId { guest_port, host_port: VSOCK_PORT });

    // Guest to host: one protocol frame split over two packets, the
    // second with its header and payload in separate buffers.
    let frame = encode_frame(STREAM_CONTROL, &Message::ControlPong { seq: 9, uptime_ms: 250 }).unwrap();
    let (first, second) = frame.split_at(10);
    driver.offer(1, &[&vsock_packet(VSOCK_OP_RW, guest_port, VSOCK_PORT, first, 0)], &[]);
    let packet = vsock_packet(VSOCK_OP_RW, guest_port, VSOCK_PORT, second, 0);
    driver.offer(1, &[&packet[..VSOCK_HEADER], &packet[VSOCK_HEADER..]], &[]);
    driver.notify(&mut dev, 1);
    let mut decoder = FrameDecoder::new();
    decoder.push(&dev.device_mut().recv(conn, 7));
    assert_eq!(decoder.next_frame(), Ok(None), "a partial read is a partial frame");
    decoder.push(&dev.device_mut().recv(conn, usize::MAX));
    let decoded = decoder.next_frame().unwrap().unwrap();
    assert_eq!(decoded.message, Message::ControlPong { seq: 9, uptime_ms: 250 });

    // The host's read frees credit; the guest hears of it.
    driver.offer(0, &[], &[4096]);
    assert!(dev.poll(&mut driver.mem));
    let (header, _) = vsock_reply(&driver.used(0).unwrap().1);
    assert_eq!((header.op, header.fwd_cnt), (VSOCK_OP_CREDIT_UPDATE, frame.len() as u32));

    // Host to guest: a frame larger than one receive buffer goes out in
    // as many packets as the guest's buffers take.
    let spawn = Message::SpawnAgent {
        bin: "codex".into(),
        args: vec!["x".repeat(300)],
        env: Vec::new(),
        cwd: "/workspace".into(),
        cols: 120,
        rows: 40,
    };
    let frame = encode_frame(STREAM_PTY, &spawn).unwrap();
    assert!(dev.device_mut().send(conn, &frame));
    assert!(!dev.poll(&mut driver.mem), "no receive buffer: the bytes wait");
    let mut received = Vec::new();
    while received.len() < frame.len() {
        driver.offer(0, &[], &[VSOCK_HEADER as u32, 100]);
        assert!(dev.poll(&mut driver.mem));
        let (_, data) = driver.used(0).unwrap();
        let (header, payload) = vsock_reply(&data);
        assert_eq!((header.op, header.len as usize), (VSOCK_OP_RW, payload.len()));
        assert!(payload.len() <= 100);
        received.extend_from_slice(payload);
    }
    assert_eq!(dev.device().pending_out(conn), 0);
    let mut decoder = FrameDecoder::new();
    decoder.push(&received);
    assert_eq!(decoder.next_frame().unwrap().unwrap().message, spawn);

    // Credit: the guest's window (8192) bounds what is sent before it
    // reports having read.
    dev.device_mut().send(conn, &vec![7u8; 10_000]);
    let mut sent = 0;
    loop {
        driver.offer(0, &[], &[4096]);
        if !dev.poll(&mut driver.mem) {
            break;
        }
        sent += vsock_reply(&driver.used(0).unwrap().1).1.len();
    }
    assert_eq!(sent + frame.len(), 8192, "sending stops at the guest's window");
    let total = (frame.len() + sent) as u32;
    driver.offer(1, &[&vsock_packet(VSOCK_OP_CREDIT_UPDATE, guest_port, VSOCK_PORT, &[], total)], &[]);
    driver.notify(&mut dev, 1);
    let rest = vsock_reply(&driver.used(0).unwrap().1).1.len();
    assert_eq!(sent + rest, 10_000, "the rest follows the credit update");

    // The guest shuts down: the host reads what is left, then the
    // stream is gone.
    driver.offer(1, &[&vsock_packet(VSOCK_OP_RW, guest_port, VSOCK_PORT, b"bye", total)], &[]);
    driver.offer(1, &[&vsock_packet(VSOCK_OP_SHUTDOWN, guest_port, VSOCK_PORT, &[], total)], &[]);
    driver.notify(&mut dev, 1);
    assert!(dev.device().is_open(conn), "bytes are still to be read");
    assert!(!dev.device_mut().send(conn, b"too late"));
    assert_eq!(dev.device_mut().recv(conn, 100), b"bye");
    assert!(!dev.device().is_open(conn));

    // Packets for other context ids, and data for no stream, go nowhere.
    let mut foreign = vsock_packet(VSOCK_OP_REQUEST, 5, VSOCK_PORT, &[], 0);
    foreign[0] = 9;
    driver.offer(1, &[&foreign], &[]);
    driver.offer(1, &[&vsock_packet(VSOCK_OP_RW, 77, VSOCK_PORT, b"stray", 0)], &[]);
    driver.notify(&mut dev, 1);
    assert!(dev.device_mut().accept().is_none());
}

#[test]
fn fs_stub_answers_every_request_with_enosys() {
    let mut dev = VirtioMmio::new(VirtioFsStub::new("workspace"));
    let mut tag = [0u8; 9];
    for (i, byte) in tag.iter_mut().enumerate() {
        *byte = dev.mmio_read(reg::CONFIG + i as u64, 1) as u8;
    }
    assert_eq!(&tag, b"workspace");
    assert_eq!(dev.mmio_read(reg::CONFIG + 9, 1), 0, "the tag is NUL-padded");
    assert_eq!(dev.mmio_read(reg::CONFIG + 36, 4), 1, "one request queue");
    let mut driver = Driver::new();
    driver.init(&mut dev, 2);

    // FUSE_INIT (opcode 26) with unique 0x1234 on the request queue.
    let mut init = [0u8; FUSE_IN_HEADER + 16];
    init[0..4].copy_from_slice(&56u32.to_le_bytes());
    init[4..8].copy_from_slice(&26u32.to_le_bytes());
    init[8..16].copy_from_slice(&0x1234u64.to_le_bytes());
    driver.offer(1, &[&init], &[80]);
    assert!(driver.notify(&mut dev, 1));
    let (_, reply) = driver.used(1).unwrap();
    assert_eq!(reply.len(), 16);
    assert_eq!(u32::from_le_bytes(reply[0..4].try_into().unwrap()), 16);
    assert_eq!(i32::from_le_bytes(reply[4..8].try_into().unwrap()), -38, "ENOSYS");
    assert_eq!(u64::from_le_bytes(reply[8..16].try_into().unwrap()), 0x1234, "the request's id");

    // A FORGET on the high-priority queue has no reply buffer.
    driver.offer(0, &[&init[..FUSE_IN_HEADER]], &[]);
    driver.notify(&mut dev, 0);
    assert_eq!(driver.used(0).unwrap().1, b"");
    assert_eq!(dev.device().refused, 2);
}

#[test]
fn hostile_queues_stop_the_device_instead_of_the_host() {
    let setup = || {
        let mut dev = VirtioMmio::new(VirtioConsoleDevice::new());
        let mut driver = Driver::new();
        driver.init(&mut dev, 2);
        (dev, driver)
    };
    let desc = Driver::queue_base(1);
    let needs_reset = |dev: &VirtioMmio<VirtioConsoleDevice>| dev.status() & status::NEEDS_RESET != 0;

    // A descriptor chain that loops on itself.
    let (mut dev, mut driver) = setup();
    let head = driver.offer(1, &[b"a", b"b"], &[]);
    let second = desc + 16 * u64::from(head + 1);
    driver.mem.write(second + 12, &DESC_F_NEXT.to_le_bytes()).unwrap();
    driver.mem.write(second + 14, &head.to_le_bytes()).unwrap();
    assert!(driver.notify(&mut dev, 1), "the config interrupt reports the failure");
    assert!(needs_reset(&dev));
    assert_eq!(dev.mmio_read(reg::INTERRUPT_STATUS, 4), u64::from(INT_CONFIG));
    // The device no longer follows the queue until it is reset.
    driver.offer(1, &[b"more"], &[]);
    assert!(!driver.notify(&mut dev, 1));
    dev.mmio_write(reg::STATUS, 4, u64::from(status::ACKNOWLEDGE), &mut driver.mem);
    assert!(needs_reset(&dev), "only a reset clears it");
    dev.mmio_write(reg::STATUS, 4, 0, &mut driver.mem);
    assert!(!needs_reset(&dev));

    // A buffer outside guest RAM, a next index beyond the queue, an
    // indirect descriptor, a readable buffer after a writable one.
    let break_it: [&dyn Fn(&mut Driver, u16); 4] = [
        &|driver, head| driver.mem.write(desc + 16 * u64::from(head), &0xdead_0000_0000u64.to_le_bytes()).unwrap(),
        &|driver, head| {
            let entry = desc + 16 * u64::from(head);
            driver.mem.write(entry + 12, &DESC_F_NEXT.to_le_bytes()).unwrap();
            driver.mem.write(entry + 14, &999u16.to_le_bytes()).unwrap();
        },
        &|driver, head| driver.mem.write(desc + 16 * u64::from(head) + 12, &DESC_F_INDIRECT.to_le_bytes()).unwrap(),
        &|driver, head| {
            driver.mem.write(desc + 16 * u64::from(head) + 12, &(DESC_F_WRITE | DESC_F_NEXT).to_le_bytes()).unwrap()
        },
    ];
    for (case, break_it) in break_it.iter().enumerate() {
        let (mut dev, mut driver) = setup();
        let head = driver.offer(1, &[b"x", b"y"], &[]);
        break_it(&mut driver, head);
        driver.notify(&mut dev, 1);
        assert!(needs_reset(&dev), "case {case}");
        assert_eq!(dev.device_mut().take_output().len(), 0, "case {case}: nothing was consumed");
    }

    // Rings placed outside RAM altogether.
    let mut dev = VirtioMmio::new(VirtioConsoleDevice::new());
    let mut driver = Driver::new();
    driver.init(&mut dev, 2);
    dev.mmio_write(reg::STATUS, 4, 0, &mut driver.mem);
    let st = status::ACKNOWLEDGE | status::DRIVER;
    dev.mmio_write(reg::STATUS, 4, u64::from(st), &mut driver.mem);
    dev.mmio_write(reg::DRIVER_FEATURES_SEL, 4, 1, &mut driver.mem);
    dev.mmio_write(reg::DRIVER_FEATURES, 4, 1, &mut driver.mem);
    dev.mmio_write(reg::QUEUE_SEL, 4, 1, &mut driver.mem);
    dev.mmio_write(reg::QUEUE_NUM, 4, 8, &mut driver.mem);
    dev.mmio_write(reg::QUEUE_DRIVER_HIGH, 4, 0xffff_ffff, &mut driver.mem);
    dev.mmio_write(reg::QUEUE_READY, 4, 1, &mut driver.mem);
    dev.mmio_write(reg::STATUS, 4, u64::from(st | status::FEATURES_OK | status::DRIVER_OK), &mut driver.mem);
    assert!(driver.notify(&mut dev, 1));
    assert!(needs_reset(&dev));

    // Guest memory itself refuses what lies outside it.
    let mut mem = VecGuestMem::new(RAM_BASE, 16);
    assert_eq!(mem.write(RAM_BASE + 10, &[0; 8]), Err(MemFault { gpa: RAM_BASE + 10, len: 8 }));
    assert!(mem.read(RAM_BASE - 1, &mut [0; 1]).is_err());
    assert!(mem.read(u64::MAX, &mut [0; 2]).is_err());
    assert!(mem.write(RAM_BASE + 8, &[1; 8]).is_ok());
}

/// A vCPU that plays back a list of exits and records what it is told.
struct ScriptedVcpu {
    exits: VecDeque<HypervisorExit>,
    irqs: Vec<(u32, bool)>,
}

impl Vcpu for ScriptedVcpu {
    fn run(&mut self) -> HypervisorExit {
        self.exits.pop_front().unwrap_or(HypervisorExit::Shutdown)
    }
    fn set_irq(&mut self, irq: u32, level: bool) {
        self.irqs.push((irq, level));
    }
}

#[test]
fn vmm_dispatches_exits_to_devices_and_drives_interrupt_lines() {
    const CONSOLE: u64 = 0x0a00_0000;
    const VSOCK: u64 = 0x0a00_0200;
    let mut vmm = MicroVmVmm::new();
    assert_eq!(vmm.add_device(CONSOLE, 32, Box::new(VirtioMmio::new(VirtioConsoleDevice::new()))), Some(0));
    assert_eq!(vmm.add_device(VSOCK, 33, Box::new(VirtioMmio::new(VirtioVsockDevice::new(3)))), Some(1));
    let overlapping = Box::new(VirtioMmio::new(VirtioFsStub::new("workspace")));
    assert_eq!(vmm.add_device(CONSOLE + 0x100, 34, overlapping), None, "ranges may not overlap");
    assert_eq!(vmm.layout(), [(CONSOLE, 32), (VSOCK, 33)]);

    let mut mem = VecGuestMem::new(RAM_BASE, RAM_SIZE);
    let read = |gpa| HypervisorExit::MmioRead { gpa, size: 4 };
    assert_eq!(vmm.handle_exit(read(CONSOLE + reg::MAGIC), &mut mem), ExitAction::ResumeWithValue(0x7472_6976));
    assert_eq!(vmm.handle_exit(read(CONSOLE + reg::DEVICE_ID), &mut mem), ExitAction::ResumeWithValue(3));
    assert_eq!(vmm.handle_exit(read(VSOCK + reg::DEVICE_ID), &mut mem), ExitAction::ResumeWithValue(19));
    assert_eq!(
        vmm.handle_exit(read(0x0b00_0000), &mut mem),
        ExitAction::Stop(StopReason::BadAccess { gpa: 0x0b00_0000 })
    );
    assert_eq!(vmm.handle_exit(HypervisorExit::Halt, &mut mem), ExitAction::WaitForInterrupt);
    assert_eq!(
        vmm.handle_exit(HypervisorExit::Unhandled { reason: 48 }, &mut mem),
        ExitAction::Stop(StopReason::Unhandled { reason: 48 })
    );

    // The run loop: a guest that brings the console up through MMIO
    // exits, prints a line, acknowledges the interrupt and powers off.
    let mut driver = Driver::new();
    let mut exits = VecDeque::new();
    {
        // Record the driver's register writes as the exits a guest
        // would take, by running it against a recording device.
        struct Recorder<'a>(&'a mut VecDeque<HypervisorExit>, VirtioMmio<VirtioConsoleDevice>);
        impl MmioDevice for Recorder<'_> {
            fn mmio_read(&mut self, offset: u64, size: u8) -> u64 {
                self.1.mmio_read(offset, size)
            }
            fn mmio_write(&mut self, offset: u64, size: u8, value: u64, mem: &mut dyn GuestMem) -> bool {
                self.0.push_back(HypervisorExit::MmioWrite { gpa: CONSOLE + offset, size, value });
                self.1.mmio_write(offset, size, value, mem)
            }
            fn poll(&mut self, _mem: &mut dyn GuestMem) -> bool {
                false
            }
            fn irq_pending(&self) -> bool {
                false
            }
        }
        let mut recorder = Recorder(&mut exits, VirtioMmio::new(VirtioConsoleDevice::new()));
        driver.init(&mut recorder, 2);
        driver.offer(1, &[b"booted\n"], &[]);
        driver.notify(&mut recorder, 1);
    }
    let setup_exits = exits.len();
    exits.push_back(HypervisorExit::Halt);
    exits.push_back(HypervisorExit::MmioWrite { gpa: CONSOLE + reg::INTERRUPT_ACK, size: 4, value: 1 });
    let mut vcpu = ScriptedVcpu { exits, irqs: Vec::new() };
    for _ in 0..setup_exits {
        assert_eq!(vmm.run_once(&mut vcpu, &mut driver.mem), ExitAction::Resume);
    }
    assert_eq!(vcpu.irqs, [(32, true)], "the console's line went up once, on the notify");
    assert_eq!(vmm.run_once(&mut vcpu, &mut driver.mem), ExitAction::WaitForInterrupt);
    assert_eq!(vmm.run_once(&mut vcpu, &mut driver.mem), ExitAction::Resume);
    assert_eq!(vcpu.irqs, [(32, true), (32, false)], "and down on the acknowledge");
    assert_eq!(vmm.run_once(&mut vcpu, &mut driver.mem), ExitAction::Stop(StopReason::GuestShutdown));
}
