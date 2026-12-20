use super::*;
use alloc::collections::{BTreeMap, VecDeque};
use makepad_os_core::usb::{DeviceDesc, EndpointDesc, SetupPacket, SsEpCompanionDesc, UsbSpeed};

const ID: &[u8] = b"MFG:Example;MDL:Inkline 9;CMD:PDF, URF ,;SN:42;CLS:PRINTER;DES:Example Inkline;";

fn config(interfaces: &[(u8, u8, u8, &[u8])]) -> Vec<u8> {
    let mut config = vec![9, 2, 0, 0, 1, 1, 0, 0x80, 50];
    for &(number, alt, protocol, endpoints) in interfaces {
        config.extend_from_slice(&[9, 4, number, alt, endpoints.len() as u8, 7, 1, protocol, 0]);
        for &ep in endpoints {
            config.extend_from_slice(&[7, 5, ep, 2, 0, 2, 0]);
        }
    }
    let total = config.len() as u16;
    config[2..4].copy_from_slice(&total.to_le_bytes());
    config
}

/// Interface 0 is raw at alternate 0 and IPP at alternate 1; interface 1 is
/// IPP at alternate 0.
fn ipp_config() -> Vec<u8> {
    config(&[(0, 0, 2, &[0x81, 0x01]), (0, 1, 4, &[0x82, 0x02]), (1, 0, 4, &[0x83, 0x03])])
}

#[derive(Default)]
struct Printer {
    config: Vec<u8>,
    status: u8,
    reply: Vec<u8>,
    sent: BTreeMap<u8, Vec<u8>>,
    replies: BTreeMap<u8, VecDeque<Result<Vec<u8>, UsbError>>>,
    out_errors: VecDeque<Result<usize, UsbError>>,
    alts: Vec<(u8, u8)>,
    configured: Vec<u8>,
    resets: Vec<u8>,
    soft_resets: usize,
}

impl Printer {
    fn new(config: Vec<u8>) -> Self {
        let mut reply = ((ID.len() + 2) as u16).to_be_bytes().to_vec();
        reply.extend_from_slice(ID);
        Self { config, reply, status: 0x18, ..Default::default() }
    }

    fn queue(&mut self, ep: u8, bytes: &[u8], packet: usize) {
        self.replies.entry(ep).or_default().extend(bytes.chunks(packet).map(|p| Ok(p.to_vec())));
    }
}

impl UsbDeviceCap for Printer {
    fn device_desc(&self) -> DeviceDesc {
        DeviceDesc { usb_bcd: 0x200, class: 0, max_packet0: 64, vendor: 0x1234, product: 0x9100, configs: 1 }
    }
    fn speed(&self) -> UsbSpeed {
        UsbSpeed::High
    }
    fn config_desc(&self) -> &[u8] {
        &self.config
    }
    fn control_transfer(&mut self, p: SetupPacket, b: &mut [u8], _: u32) -> Result<usize, UsbError> {
        assert_eq!(usize::from(p.length), b.len());
        match (p.request_type, p.request) {
            (0xa1, 0) => {
                b[..self.reply.len()].copy_from_slice(&self.reply);
                Ok(self.reply.len())
            }
            (0xa1, 1) => {
                b[0] = self.status;
                Ok(1)
            }
            (0x21, 2) => {
                self.soft_resets += 1;
                Ok(0)
            }
            _ => panic!("unexpected request {p:?}"),
        }
    }
    fn set_interface(&mut self, i: u8, alt: u8) -> Result<(), UsbError> {
        self.alts.push((i, alt));
        Ok(())
    }
    fn configure_endpoints(&mut self, eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
        self.configured.extend(eps.iter().map(|e| e.0.address));
        Ok(())
    }
    fn bulk_in(&mut self, ep: u8, b: &mut [u8], _: u32) -> Result<usize, UsbError> {
        let packet = self.replies.get_mut(&ep).and_then(VecDeque::pop_front).unwrap_or(Err(UsbError::Timeout))?;
        b[..packet.len()].copy_from_slice(&packet);
        Ok(packet.len())
    }
    fn bulk_out(&mut self, ep: u8, b: &[u8], _: u32) -> Result<usize, UsbError> {
        let taken = match self.out_errors.pop_front() {
            Some(outcome) => outcome?,
            None => b.len(),
        };
        self.sent.entry(ep).or_default().extend_from_slice(&b[..taken]);
        Ok(taken)
    }
    fn interrupt_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> {
        panic!("printers have no interrupt pipe")
    }
    fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError> {
        self.resets.push(ep);
        Ok(())
    }
}

fn response(body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(body);
    out
}

#[test]
fn ipp_over_usb_streams_one_job_while_another_channel_answers() {
    let mut printer = usb_printer_probe(Printer::new(ipp_config())).unwrap();
    assert_eq!(printer.mode(), Mode::Ipp { channels: 2 });
    assert_eq!((printer.dev.alts.as_slice(), printer.dev.configured.as_slice()), (&[(0, 1)][..], &[0x03, 0x83][..]));
    assert_eq!(printer.device_id().model, "Inkline 9");

    // the reply to the job arrives in small transfers, chunked, after a 100
    let chunked = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=1\r\nde\r\n0\r\nX: y\r\n\r\n";
    printer.dev.queue(0x82, chunked, 7);
    printer.dev.queue(0x83, &response(b"idle"), 512);

    let job = printer.begin("/ipp/print").unwrap();
    printer.send(&job, b"IPP").unwrap();
    let status = printer.post("/ipp/print", b"Q").unwrap();
    assert_eq!(status, HttpResponse { status: 200, body: b"idle".to_vec() });
    let document = vec![b'd'; 40_000];
    printer.send(&job, &document).unwrap();
    printer.send(&job, b"").unwrap();
    assert_eq!(printer.finish(job).unwrap().body, b"abcde");

    let wire = &printer.dev.sent[&0x02];
    let head = b"POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/ipp\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nIPP\r\n9c40\r\n";
    assert!(wire.starts_with(head));
    assert_eq!(&wire[head.len()..head.len() + document.len()], &document[..]);
    assert!(wire.ends_with(b"\r\n0\r\n\r\n"));
    assert!(printer.dev.sent[&0x03].ends_with(b"1\r\nQ\r\n0\r\n\r\n"));
}

#[test]
fn a_bad_reply_resets_its_channel_and_busy_channels_are_refused() {
    let mut printer = usb_printer_probe(Printer::new(ipp_config())).unwrap();
    let held = printer.begin("/ipp/print").unwrap();
    let other = printer.begin("/ipp/print").unwrap();
    assert_eq!(printer.begin("/ipp/print"), Err(PrinterError::Busy));
    assert!(matches!(printer.begin("ipp print"), Err(PrinterError::Protocol(_))));
    printer.abort(held);
    printer.abort(other);
    assert_eq!(printer.dev.resets, [0x83, 0x03]);
    for bad in [
        &b"junk\r\n\r\n"[..],
        b"HTTP/1.1 200 OK\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nxx",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
    ] {
        printer.dev.queue(0x82, bad, 512);
        assert!(matches!(printer.post("/ipp/print", b"Q"), Err(PrinterError::Protocol(_))), "{bad:?}");
    }
    // a quiet pipe is retried a bounded number of times
    printer.dev.replies.entry(0x82).or_default().extend((0..RETRIES).map(|_| Err(UsbError::Timeout)));
    printer.dev.queue(0x82, &response(b"ok"), 512);
    assert_eq!(printer.post("/ipp/print", b"Q").unwrap().body, b"ok");
    assert_eq!(printer.post("/ipp/print", b"Q"), Err(PrinterError::Usb(UsbError::Timeout)));
    // and the channel is usable again
    printer.dev.queue(0x82, &response(b"back"), 512);
    assert_eq!(printer.post("/ipp/print", b"Q").unwrap().body, b"back");
}

#[test]
fn raw_printers_stream_without_resending_a_failed_transfer() {
    // one IPP interface only: the raw protocol is used
    let mut printer = usb_printer_probe(Printer::new(config(&[(0, 0, 2, &[0x81, 0x01]), (0, 1, 4, &[0x82, 0x02])]))).unwrap();
    assert_eq!(printer.mode(), Mode::Raw { bidirectional: true });
    assert_eq!(printer.begin("/ipp/print"), Err(PrinterError::Unsupported));
    printer.dev.out_errors.extend([Ok(0), Ok(100)]);
    let job: Vec<u8> = (0..50_000u32).map(|i| i as u8).collect();
    printer.write_raw(&job).unwrap();
    assert_eq!(printer.dev.sent[&0x01], job);

    printer.dev.sent.clear();
    printer.dev.out_errors.extend([Ok(raw_usb::TRANSFER), Err(UsbError::Stall)]);
    assert_eq!(
        printer.write_raw(&job),
        Err(PrinterError::Incomplete { sent: raw_usb::TRANSFER, cause: UsbError::Stall })
    );
    assert_eq!(printer.dev.sent[&0x01].len(), raw_usb::TRANSFER);
    assert_eq!(printer.dev.resets, [0x01]);
    printer.soft_reset().unwrap();
    assert_eq!(printer.dev.soft_resets, 1);
    printer.dev.queue(0x81, b"@PJL", 512);
    let mut back = [0; 512];
    assert_eq!(printer.read_raw(&mut back).unwrap(), 4);

    let mut one_way = usb_printer_probe(Printer::new(config(&[(2, 0, 1, &[0x04])]))).unwrap();
    assert_eq!(one_way.mode(), Mode::Raw { bidirectional: false });
    assert_eq!(one_way.read_raw(&mut back), Err(PrinterError::Unsupported));
    // a lone IPP interface with nothing raw is still driven
    let single = usb_printer_probe(Printer::new(config(&[(0, 0, 4, &[0x81, 0x01])]))).unwrap();
    assert_eq!(single.mode(), Mode::Ipp { channels: 1 });
    for unusable in [config(&[]), config(&[(0, 0, 4, &[0x01])]), config(&[(0, 0, 2, &[0x81])]), vec![1, 2, 3]] {
        assert!(usb_printer_probe(Printer::new(unusable)).is_err());
    }
}

#[test]
fn ieee1284_ids_survive_hostile_lengths_and_bytes() {
    let mut reply = vec![0, ID.len() as u8 + 2];
    reply.extend_from_slice(ID);
    let id = DeviceId::parse(&reply);
    assert_eq!((id.manufacturer.as_str(), id.serial.as_str()), ("Example", "42"));
    assert_eq!(id.commands, ["PDF", "URF"]);
    // lengths too long, too short and little-endian fall back to the reply
    for length in [[0xff, 0xff], [0, 0], [reply[1], 0]] {
        reply[..2].copy_from_slice(&length);
        assert_eq!(DeviceId::parse(&reply), id);
    }
    let odd = DeviceId::parse(b"\0\x20MANUFACTURER: A\x01\xff ;noise;MODEL:;:;CMD:");
    assert_eq!((odd.manufacturer.as_str(), odd.model.as_str()), ("A\u{fffd}", ""));
    assert!(odd.commands.is_empty());
    for short in [&[][..], &[0], &[0, 2]] {
        assert_eq!(DeviceId::parse(short), DeviceId::default());
    }
}

#[test]
fn port_status_decodes_out_of_paper_jam_and_offline() {
    let mut printer = usb_printer_probe(Printer::new(ipp_config())).unwrap();
    for (byte, fault) in [
        (0x18, None),
        (0x38, Some(PortFault::OutOfPaper)),
        (0x30, Some(PortFault::OutOfPaper)),
        (0x10, Some(PortFault::Error)),
        (0x08, Some(PortFault::Offline)),
    ] {
        printer.dev.status = byte;
        assert_eq!(printer.port_status().unwrap().fault(), fault, "{byte:#04x}");
    }
}
