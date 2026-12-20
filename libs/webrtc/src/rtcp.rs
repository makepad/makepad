//! RTP control packets. Audio sends compound SR/RR and SDES. Video sends
//! reception reports, generic NACK, PLI and REMB. Both consume sender reports, and a video
//! sender reads the browser's NACK, PLI, FIR and REMB ([`parse_feedback`]).

/// One reception report block about the stream from `source`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub source: u32,
    /// Lost since the last report, out of 256.
    pub fraction_lost: u8,
    /// Lost in all (24 bits, saturating).
    pub cumulative_lost: u32,
    pub highest_seq: u32,
    pub jitter: u32,
    /// The middle 32 bits of the last sender report's NTP time.
    pub last_sr: u32,
    /// Since that sender report, in 1/65536 s.
    pub delay_since_sr: u32,
}

fn header(count: u8, packet_type: u8, body: &[u8]) -> Vec<u8> {
    let words = (body.len() + 4) / 4 - 1;
    let mut out = vec![0x80 | count, packet_type];
    out.extend_from_slice(&(words as u16).to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// A receiver report from `ssrc` (ours) with one block.
pub fn receiver_report(ssrc: u32, report: &Report) -> Vec<u8> {
    let mut body = ssrc.to_be_bytes().to_vec();
    append_block(&mut body, report);
    header(1, 201, &body)
}

fn append_block(body: &mut Vec<u8>, report: &Report) {
    body.extend_from_slice(&report.source.to_be_bytes());
    let lost = report.cumulative_lost.min(0x7f_ffff);
    body.push(report.fraction_lost);
    body.extend_from_slice(&lost.to_be_bytes()[1..]);
    for word in [report.highest_seq, report.jitter, report.last_sr, report.delay_since_sr] {
        body.extend_from_slice(&word.to_be_bytes());
    }
}

/// Counts on the wire since the start of this RTP stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SenderInfo {
    pub ntp: u64,
    pub timestamp: u32,
    pub packets: u32,
    pub octets: u32,
}

/// A compound SR or RR with an optional reception block, followed by SDES.
pub fn audio_report(ssrc: u32, sender: Option<SenderInfo>, block: Option<Report>) -> Vec<u8> {
    named_report(ssrc, "home", sender, block)
}

/// [`audio_report`] under the canonical name the descriptions give the sender.
pub fn named_report(ssrc: u32, cname: &str, sender: Option<SenderInfo>, block: Option<Report>) -> Vec<u8> {
    let mut body = ssrc.to_be_bytes().to_vec();
    let kind = if let Some(sender) = sender {
        body.extend_from_slice(&sender.ntp.to_be_bytes());
        for word in [sender.timestamp, sender.packets, sender.octets] {
            body.extend_from_slice(&word.to_be_bytes());
        }
        200
    } else {
        201
    };
    if let Some(report) = &block {
        append_block(&mut body, report);
    }
    let mut compound = header(u8::from(block.is_some()), kind, &body);
    body.truncate(4);
    let cname = &cname.as_bytes()[..cname.len().min(255)];
    body.extend_from_slice(&[1, cname.len() as u8]);
    body.extend_from_slice(cname);
    // At least one zero ends the items of a source.
    body.resize((body.len() / 4 + 1) * 4, 0);
    compound.extend(header(1, 202, &body));
    compound
}

/// The fraction lost in a reception block naming our source, in an SR or RR.
pub fn reported_loss(mut packet: &[u8], source: u32) -> Option<u8> {
    while packet.len() >= 4 && packet[0] >> 6 == 2 {
        let len = (usize::from(u16::from_be_bytes([packet[2], packet[3]])) + 1) * 4;
        let one = packet.get(..len)?;
        packet = &packet[len..];
        let start = match one[1] {
            200 => 28,
            201 => 8,
            _ => continue,
        };
        let blocks = one.get(start..start + usize::from(one[0] & 31) * 24)?;
        for block in blocks.chunks_exact(24) {
            if block[..4] == source.to_be_bytes() {
                return Some(block[4]);
            }
        }
    }
    None
}

/// A generic NACK from `ssrc` for `lost` sequence numbers of `media`, in
/// the order they were lost (across a wrap too): one (PID, BLP) pair per
/// run within 17.
pub fn nack(ssrc: u32, media: u32, lost: &[u16]) -> Vec<u8> {
    let mut lost = lost.to_vec();
    lost.dedup();
    let mut body = ssrc.to_be_bytes().to_vec();
    body.extend_from_slice(&media.to_be_bytes());
    let mut i = 0;
    while i < lost.len() {
        let pid = lost[i];
        let mut blp = 0u16;
        i += 1;
        while i < lost.len() {
            let d = lost[i].wrapping_sub(pid);
            if d == 0 || d > 16 {
                break;
            }
            blp |= 1 << (d - 1);
            i += 1;
        }
        body.extend_from_slice(&pid.to_be_bytes());
        body.extend_from_slice(&blp.to_be_bytes());
    }
    header(1, 205, &body)
}

/// A picture loss indication: `media` is asked for a keyframe.
pub fn pli(ssrc: u32, media: u32) -> Vec<u8> {
    let mut body = ssrc.to_be_bytes().to_vec();
    body.extend_from_slice(&media.to_be_bytes());
    header(1, 206, &body)
}

/// REMB: what the receiver can take, in bits per second, for `media`.
pub fn remb(ssrc: u32, bitrate: u64, media: &[u32]) -> Vec<u8> {
    let mut exp = 0u32;
    let mut mantissa = bitrate;
    while mantissa > 0x3_ffff {
        mantissa >>= 1;
        exp += 1;
    }
    let mut body = ssrc.to_be_bytes().to_vec();
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(b"REMB");
    body.push(media.len() as u8);
    body.push(((exp as u8) << 2) | (mantissa >> 16) as u8);
    body.extend_from_slice(&(mantissa as u16).to_be_bytes());
    for m in media {
        body.extend_from_slice(&m.to_be_bytes());
    }
    header(15, 206, &body)
}

/// The sender reports in a (compound) RTCP packet: (sender SSRC, the
/// middle 32 bits of its NTP time).
pub fn sender_reports(packet: &[u8]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 4 <= packet.len() {
        let len = (u16::from_be_bytes([packet[at + 2], packet[at + 3]]) as usize + 1) * 4;
        let Some(one) = packet.get(at..at + len) else { break };
        if one[0] >> 6 != 2 {
            break;
        }
        if one[1] == 200 && one.len() >= 16 {
            let ssrc = u32::from_be_bytes([one[4], one[5], one[6], one[7]]);
            let ntp_middle = u32::from_be_bytes([one[10], one[11], one[12], one[13]]);
            out.push((ssrc, ntp_middle));
        }
        at += len;
    }
    out
}

/// The reports in a (compound) RTCP packet: what each sender says of its stream, and every
/// reception block. Packets of other kinds, and ones cut short, are skipped.
pub fn parse_reports(compound: &[u8]) -> (Vec<(u32, SenderInfo)>, Vec<Report>) {
    let word = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    let (mut senders, mut blocks, mut rest) = (Vec::new(), Vec::new(), compound);
    while rest.len() >= 4 && rest[0] >> 6 == 2 {
        let len = (usize::from(u16::from_be_bytes([rest[2], rest[3]])) + 1) * 4;
        let Some(one) = rest.get(..len) else { break };
        rest = &rest[len..];
        let start = match one[1] {
            200 if one.len() >= 28 => {
                senders.push((word(&one[4..]), SenderInfo {
                    ntp: u64::from(word(&one[8..])) << 32 | u64::from(word(&one[12..])),
                    timestamp: word(&one[16..]), packets: word(&one[20..]), octets: word(&one[24..]),
                }));
                28
            }
            201 if one.len() >= 8 => 8,
            _ => continue,
        };
        blocks.extend(one[start..].chunks_exact(24).take(usize::from(one[0] & 31)).map(|b| Report {
            source: word(b), fraction_lost: b[4], cumulative_lost: word(&b[4..]) & 0xff_ffff,
            highest_seq: word(&b[8..]), jitter: word(&b[12..]), last_sr: word(&b[16..]), delay_since_sr: word(&b[20..]),
        }));
    }
    (senders, blocks)
}

/// The stream `ssrc` ends (RFC 3550 section 6.6). It follows a report of its sender.
pub fn bye(ssrc: u32) -> Vec<u8> { header(1, 203, &ssrc.to_be_bytes()) }

/// The streams a (compound) RTCP packet says goodbye for.
pub fn ended_streams(compound: &[u8]) -> Vec<u32> {
    let (mut ended, mut rest) = (Vec::new(), compound);
    while rest.len() >= 4 && rest[0] >> 6 == 2 {
        let len = (usize::from(u16::from_be_bytes([rest[2], rest[3]])) + 1) * 4;
        let Some(one) = rest.get(..len) else { break };
        rest = &rest[len..];
        if one[1] == 203 {
            ended.extend(one[4..].chunks_exact(4).take(usize::from(one[0] & 31)).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])));
        }
    }
    ended
}

/// What a browser asks of a stream we send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboundFeedback {
    /// A keyframe of our `media_ssrc`: a PLI (PT 206, FMT 1) or a FIR (PT 206, FMT 4).
    Keyframe { media_ssrc: u32, fir: bool },
    /// These sequence numbers of our `media_ssrc` again: a generic NACK (PT 205, FMT 1).
    Nack { media_ssrc: u32, lost_seqs: Vec<u16> },
    /// The browser's bitrate estimate for our `media_ssrcs`: REMB (PT 206, FMT 15).
    Remb { bitrate_bps: u64, media_ssrcs: Vec<u32> },
}

/// The feedback in a (compound) RTCP packet, in its order. Packets of other kinds, and ones
/// cut short, are skipped.
pub fn parse_feedback(compound_rtcp: &[u8]) -> Vec<InboundFeedback> {
    let word = |bytes: &[u8]| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let mut out = Vec::new();
    let mut rest = compound_rtcp;
    while rest.len() >= 4 && rest[0] >> 6 == 2 {
        let len = (usize::from(u16::from_be_bytes([rest[2], rest[3]])) + 1) * 4;
        let Some(one) = rest.get(..len) else { break };
        rest = &rest[len..];
        let (format, kind) = (one[0] & 0x1f, one[1]);
        if !matches!(kind, 205 | 206) || one.len() < 12 {
            continue;
        }
        let media_ssrc = word(&one[8..12]);
        let fci = &one[12..];
        match (kind, format) {
            (205, 1) => {
                let mut lost_seqs = Vec::new();
                for pair in fci.chunks_exact(4) {
                    let pid = u16::from_be_bytes([pair[0], pair[1]]);
                    let blp = u16::from_be_bytes([pair[2], pair[3]]);
                    lost_seqs.push(pid);
                    lost_seqs.extend((0..16).filter(|bit| blp & (1 << bit) != 0).map(|bit| pid.wrapping_add(bit + 1)));
                }
                if !lost_seqs.is_empty() {
                    out.push(InboundFeedback::Nack { media_ssrc, lost_seqs });
                }
            }
            (206, 1) => out.push(InboundFeedback::Keyframe { media_ssrc, fir: false }),
            // FIR names its streams in the entries: (SSRC, command sequence number, reserved).
            (206, 4) => out.extend(fci.chunks_exact(8).map(|entry| InboundFeedback::Keyframe { media_ssrc: word(&entry[..4]), fir: true })),
            (206, 15) if fci.len() >= 8 && &fci[..4] == b"REMB" => {
                let exp = u32::from(fci[5] >> 2);
                let mantissa = (u64::from(fci[5] & 3) << 16) | u64::from(u16::from_be_bytes([fci[6], fci[7]]));
                let bitrate_bps = if exp > mantissa.leading_zeros() { u64::MAX } else { mantissa << exp };
                let media_ssrcs = fci[8..].chunks_exact(4).take(usize::from(fci[4])).map(word).collect();
                out.push(InboundFeedback::Remb { bitrate_bps, media_ssrcs });
            }
            _ => {}
        }
    }
    out
}

/// A full intra request from `ssrc` for a keyframe of `media` (RFC 5104), numbered `command`.
pub fn fir(ssrc: u32, media: u32, command: u8) -> Vec<u8> {
    let mut body = ssrc.to_be_bytes().to_vec();
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&media.to_be_bytes());
    body.extend_from_slice(&[command, 0, 0, 0]);
    header(4, 206, &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_is_laid_out_as_the_rfcs_say() {
        let rr = receiver_report(1, &Report { source: 2, fraction_lost: 3, cumulative_lost: 5, highest_seq: 0x1_0002, ..Report::default() });
        assert_eq!(rr.len(), 32);
        assert_eq!(&rr[..4], &[0x81, 201, 0, 7], "RR with one block: 7 words after the first");
        assert_eq!(&rr[12..16], &[3, 0, 0, 5], "fraction then 24-bit cumulative loss");

        let n = nack(1, 2, &[100, 101, 103, 117, 118]);
        assert_eq!(&n[..4], &[0x81, 205, 0, 4], "generic NACK (FMT 1), two FCI words");
        assert_eq!(&n[12..16], &[0, 100, 0b0000_0000, 0b0000_0101], "PID 100, BLP for 101 and 103");
        assert_eq!(&n[16..20], &[0, 117, 0, 1], "117 is 17 after 100: a pair of its own, with 118");
        let wrap = nack(1, 2, &[65535, 0]);
        assert_eq!(&wrap[12..16], &[0xff, 0xff, 0, 1], "across the wrap");

        assert_eq!(pli(1, 2), vec![0x81, 206, 0, 2, 0, 0, 0, 1, 0, 0, 0, 2]);

        let r = remb(1, 1_000_000, &[2]);
        assert_eq!(&r[..4], &[0x8f, 206, 0, 5], "PSFB FMT 15");
        assert_eq!(&r[12..16], b"REMB");
        let (exp, mantissa) = (r[17] >> 2, ((r[17] as u64 & 3) << 16) | u16::from_be_bytes([r[18], r[19]]) as u64);
        assert_eq!(mantissa << exp, 1_000_000 & !((1 << exp) - 1), "1 Mb/s as 18-bit mantissa and exponent");

        let mut sr = vec![0x80, 200, 0, 6, 0, 0, 0, 9, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        sr.extend_from_slice(&[0; 12]);
        let compound = [sr.clone(), pli(3, 4)].concat();
        assert_eq!(sender_reports(&compound), vec![(9, 0x3344_5566)], "the middle of the NTP time, from a compound packet");

        // What a browser sends about our stream reads back, from one compound packet.
        let compound = [sr, n.clone(), wrap, pli(3, 4), fir(3, 5, 1), r.clone(), remb(1, u64::MAX, &[6, 7])].concat();
        assert_eq!(parse_feedback(&compound), vec![
            InboundFeedback::Nack { media_ssrc: 2, lost_seqs: vec![100, 101, 103, 117, 118] },
            InboundFeedback::Nack { media_ssrc: 2, lost_seqs: vec![65535, 0] },
            InboundFeedback::Keyframe { media_ssrc: 4, fir: false },
            InboundFeedback::Keyframe { media_ssrc: 5, fir: true },
            InboundFeedback::Remb { bitrate_bps: 1_000_000 & !((1 << exp) - 1), media_ssrcs: vec![2] },
            InboundFeedback::Remb { bitrate_bps: 0x3_ffff << 46, media_ssrcs: vec![6, 7] },
        ], "NACK, PLI, FIR and REMB of a compound packet");
        assert!(parse_feedback(&n[..n.len() - 2]).is_empty() && parse_feedback(&[0x81, 205, 0xff, 0xff]).is_empty(), "a packet cut short is skipped");
    }
}
