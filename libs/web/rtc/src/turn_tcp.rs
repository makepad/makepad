//! TURN stream framing and partial nonblocking I/O. TURN still asks for a UDP
//! allocation. Only the hop from this client to its relay uses TCP.
#![forbid(unsafe_code)]

use std::{
    collections::VecDeque,
    io::{self, ErrorKind, Read, Write},
    net::TcpStream,
};

pub(super) struct TurnTcp {
    stream: TcpStream,
    rx: Vec<u8>,
    tx: VecDeque<u8>,
}

impl TurnTcp {
    pub fn new(stream: TcpStream) -> Self {
        Self { stream, rx: Vec::new(), tx: VecDeque::new() }
    }

    pub fn queue(&mut self, packet: &[u8]) -> io::Result<()> {
        // Bound slow receivers to one SCTP message's worth of unsent datagrams.
        // Never skip part of a frame, which would desynchronize the stream.
        if self.tx.len() + packet.len() > crate::MAX_DC_MESSAGE_BYTES {
            return Err(io::Error::from(ErrorKind::WouldBlock));
        }
        self.tx.extend(packet);
        if packet.first().is_some_and(|b| b >> 6 == 1) {
            self.tx.extend(std::iter::repeat_n(0, (4 - packet.len() % 4) % 4));
        }
        self.flush()
    }

    pub fn flush(&mut self) -> io::Result<()> {
        while !self.tx.is_empty() {
            match self.stream.write(self.tx.as_slices().0) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(sent) => { self.tx.drain(..sent); }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn read_packet(&mut self, out: &mut [u8]) -> io::Result<Option<usize>> {
        loop {
            let needed = frame_size(&self.rx)?;
            if self.rx.len() == needed {
                out[..needed].copy_from_slice(&self.rx);
                self.rx.clear();
                return Ok(Some(needed));
            }
            let mut chunk = [0; 4096];
            let take = (needed - self.rx.len()).min(chunk.len());
            match self.stream.read(&mut chunk[..take]) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => self.rx.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

/// Read exactly the prefix first, then the STUN message or padded ChannelData.
fn frame_size(prefix: &[u8]) -> io::Result<usize> {
    if prefix.len() < 4 { return Ok(4); }
    let len = usize::from(u16::from_be_bytes([prefix[2], prefix[3]]));
    match prefix[0] >> 6 {
        0 if len % 4 == 0 => Ok(20 + len),
        1 => Ok(4 + len.next_multiple_of(4)),
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_stream_waits_for_complete_frames_including_channel_padding() {
        assert_eq!(frame_size(&[0x40, 4]).unwrap(), 4);
        assert_eq!(frame_size(&[0x40, 4, 0, 5]).unwrap(), 12);
        assert_eq!(frame_size(&[1, 3, 0, 8]).unwrap(), 28);
        assert!(frame_size(&[1, 3, 0, 7]).is_err());
        assert!(frame_size(&[0x80, 0, 0, 0]).is_err());
    }
}
