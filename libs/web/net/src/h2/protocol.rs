//! HTTP/2 state owned by one socket worker. Each direction has its own HPACK
//! context and its own connection and per-stream flow-control windows.
mod headers;
mod tunnel;
pub(crate) use tunnel::Tunnel;
pub(crate) use headers::request_for_profile as request_fields;

use super::{Failure, H2Profile, Reply};
use crate::hpack::{Decoder, Encoder};
use crate::{NetError, NetLimits, RawHttpRequest, RawHttpResponse};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

pub(super) const DATA: u8 = 0;
pub(super) const HEADERS: u8 = 1;
const PRIORITY: u8 = 2;
pub(super) const RST_STREAM: u8 = 3;
const SETTINGS: u8 = 4;
pub(super) const PUSH_PROMISE: u8 = 5;
const PING: u8 = 6;
const GOAWAY: u8 = 7;
const WINDOW_UPDATE: u8 = 8;
pub(super) const CONTINUATION: u8 = 9;
pub(super) const END_STREAM: u8 = 1;
const ACK: u8 = 1;
pub(super) const END_HEADERS: u8 = 4;
const PADDED: u8 = 8;
const PRIORITY_FLAG: u8 = 32;
const SETTINGS_ENABLE_CONNECT_PROTOCOL: u16 = 0x08;

const PROTOCOL_ERROR: u32 = 1;
const FLOW_CONTROL_ERROR: u32 = 3;
pub(super) const FRAME_SIZE_ERROR: u32 = 6;
const REFUSED_STREAM: u32 = 7;
pub(super) const CANCEL: u32 = 8;
const COMPRESSION_ERROR: u32 = 9;
const ENHANCE_YOUR_CALM: u32 = 11;
pub(super) const MAX_ID: u32 = 0x7fff_ffff;
const INITIAL_WINDOW: u32 = 65535;
pub(super) const FRAME_SIZE: usize = 16384;
// Batch credit for multiple frames while returning it well before the peer
// could exhaust either receive window.
pub(super) const CREDIT_BATCH: u32 = 4 * FRAME_SIZE as u32;

struct Stream {
    reply: Reply,
    send_window: i64,
    upload: Vec<u8>,
    sent: usize,
    received_credit: u32,
    head_request: bool,
    preflight: bool,
    weight: u8,
    limits: NetLimits,
    content_length: Option<u64>,
    response: Option<RawHttpResponse>,
    saw_response_frame: bool,
    remote_end: bool,
}

struct Block {
    id: u32,
    promised: Option<u32>,
    end_stream: bool,
    bytes: Vec<u8>,
}

enum Fault {
    Wire(u32, &'static str),
    Io(io::Error),
}
impl From<io::Error> for Fault {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
type WireResult = Result<(), Fault>;

pub(super) fn write_frame(w: &mut impl Write, kind: u8, flags: u8, id: u32, payload: &[u8]) -> io::Result<()> {
    let len = (payload.len() as u32).to_be_bytes();
    let mut head = [len[1], len[2], len[3], kind, flags, 0, 0, 0, 0];
    head[5..].copy_from_slice(&id.to_be_bytes());
    w.write_all(&head)?;
    w.write_all(payload)
}

pub(super) fn send_goaway(w: &mut impl Write, last: u32, code: u32) -> io::Result<()> {
    let mut payload = [0; 8];
    payload[..4].copy_from_slice(&last.to_be_bytes());
    payload[4..].copy_from_slice(&code.to_be_bytes());
    write_frame(w, GOAWAY, 0, 0, &payload)
}

fn send_data(
    w: &mut impl Write, id: u32, connection: &mut i64, stream: &mut i64, bytes: &[u8], last: bool,
) -> io::Result<usize> {
    let credit = (*connection).min(*stream).max(0) as usize;
    let count = credit.min(FRAME_SIZE).min(bytes.len());
    if count > 0 {
        let flags = if last && count == bytes.len() { END_STREAM } else { 0 };
        write_frame(w, DATA, flags, id, &bytes[..count])?;
        *connection -= count as i64;
        *stream -= count as i64;
    }
    Ok(count)
}

fn priority_weight(req: &RawHttpRequest) -> u8 {
    match req.urgency() {
        0 => 255,
        1 => 219,
        2 => 182,
        3 => 146,
        _ => 109,
    }
}

fn uint(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}
fn without_padding(flags: u8, payload: &[u8]) -> Result<&[u8], Fault> {
    if flags & PADDED == 0 {
        return Ok(payload);
    }
    let (&pad, data) = payload
        .split_first()
        .ok_or(Fault::Wire(PROTOCOL_ERROR, "missing pad length"))?;
    let size = data
        .len()
        .checked_sub(pad as usize)
        .ok_or(Fault::Wire(PROTOCOL_ERROR, "invalid padding"))?;
    Ok(&data[..size])
}

pub(super) struct Protocol {
    profile: H2Profile,
    encoder: Encoder,
    decoder: Decoder,
    streams: BTreeMap<u32, Stream>,
    uploads: BTreeSet<u32>,
    last_upload: u32,
    next_id: u32,
    last_promised: u32,
    last_goaway: Option<u32>,
    block: Option<Block>,
    peer_settings: bool,
    enable_connect_protocol: bool,
    peer_ack: bool,
    max_streams: usize,
    max_frame: usize,
    max_header_list: usize,
    send_window: i64,
    initial_send_window: i64,
    received_credit: u32,
}

impl Protocol {
    pub(super) fn new() -> Self {
        Self::with_profile(H2Profile::Safari)
    }

    pub(super) fn with_profile(profile: H2Profile) -> Self {
        let mut encoder = Encoder::default();
        encoder.chromium = profile == H2Profile::Chromium;
        Self {
            profile,
            encoder,
            decoder: Decoder::with_max_capacity(profile.header_table_size()),
            streams: BTreeMap::new(),
            uploads: BTreeSet::new(),
            last_upload: 0,
            next_id: 1,
            last_promised: 0,
            last_goaway: None,
            block: None,
            peer_settings: false,
            enable_connect_protocol: false,
            peer_ack: false,
            max_streams: 100,
            max_frame: FRAME_SIZE,
            max_header_list: usize::MAX,
            send_window: INITIAL_WINDOW.into(),
            initial_send_window: INITIAL_WINDOW.into(),
            received_credit: 0,
        }
    }

    pub(super) fn preface(&mut self, w: &mut impl Write, max_head_bytes: usize) -> Result<(), NetError> {
        w.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")?;
        let mut settings = Vec::new();
        for (key, value) in self.profile.settings(max_head_bytes) {
            settings.extend_from_slice(&key.to_be_bytes());
            settings.extend_from_slice(&value.to_be_bytes());
        }
        write_frame(w, SETTINGS, 0, 0, &settings)?;
        write_frame(
            w,
            WINDOW_UPDATE,
            0,
            0,
            &(self.profile.receive_connection_window() - INITIAL_WINDOW).to_be_bytes(),
        )?;
        Ok(())
    }

    pub(super) fn into_replies(self) -> impl Iterator<Item = Reply> {
        self.streams.into_values().map(|s| s.reply)
    }

    pub(super) fn waiting_for(&self, id: u32) -> Option<super::Waiting> {
        let stream = self.streams.get(&id)?;
        Some(match &stream.reply {
            Reply::Streaming { unread: Some(bytes), .. } if *bytes != 0 => super::Waiting::Reader,
            _ if stream.response.is_none() => super::Waiting::Head,
            _ => super::Waiting::Body,
        })
    }

    pub(super) fn can_open(&self) -> bool {
        !self.draining() && self.streams.len() < self.max_streams
    }
    pub(super) fn draining(&self) -> bool {
        self.last_goaway.is_some() || self.next_id > MAX_ID
    }
    pub(super) fn active(&self) -> bool {
        !self.streams.is_empty()
    }

    pub(super) fn open(
        &mut self,
        w: &mut impl Write,
        req: RawHttpRequest,
        limits: NetLimits,
        reply: impl Into<Reply>,
    ) -> Result<(), NetError> {
        let reply = reply.into();
        if !self.can_open() {
            let _ = reply.send(Err(Failure::Unprocessed));
            return Ok(());
        }
        let fields = match headers::request_for_profile(&req, &limits, self.max_header_list, self.profile) {
            Ok(fields) => fields,
            Err(e) => {
                let _ = reply.send(Err(Failure::Error(e)));
                return Ok(());
            }
        };
        self.open_stream(w, req, limits, reply, fields)
    }

    fn open_stream(
        &mut self,
        w: &mut impl Write,
        req: RawHttpRequest,
        limits: NetLimits,
        reply: Reply,
        fields: headers::Fields,
    ) -> Result<(), NetError> {
        let block = self.encoder.encode(&fields);
        let id = self.next_id;
        self.next_id += 2;
        let weight = priority_weight(&req);
        let mut flags = if req.body.is_empty() && !reply.is_tunnel() { END_STREAM } else { 0 };
        let priority = self.profile == H2Profile::Chromium;
        let first_len = block.len().min(self.max_frame - if priority { 5 } else { 0 });
        let (first, rest) = block.split_at(first_len);
        if rest.is_empty() {
            flags |= END_HEADERS;
        }
        if priority {
            // Chrome inserts a stream exclusively below the newest open one that is at least as
            // urgent, so the connection forms one chain.
            let parent = self.streams.iter().filter(|(_, s)| s.weight >= weight)
                .max_by_key(|(id, s)| (std::cmp::Reverse(s.weight), **id)).map_or(0, |(id, _)| *id);
            let mut payload = Vec::with_capacity(5 + first_len);
            payload.extend_from_slice(&(parent | 0x8000_0000).to_be_bytes());
            payload.push(weight);
            payload.extend_from_slice(first);
            write_frame(w, HEADERS, flags | PRIORITY_FLAG, id, &payload)?;
        } else {
            write_frame(w, HEADERS, flags, id, first)?;
        }
        let mut chunks = rest.chunks(self.max_frame).peekable();
        while let Some(chunk) = chunks.next() {
            let flags = if chunks.peek().is_none() { END_HEADERS } else { 0 };
            write_frame(w, CONTINUATION, flags, id, chunk)?;
        }
        if !req.body.is_empty() {
            self.uploads.insert(id);
        }
        self.streams.insert(
            id,
            Stream {
                reply,
                send_window: self.initial_send_window,
                head_request: req.method == "HEAD",
                preflight: crate::http::is_preflight(&req),
                upload: req.body,
                sent: 0,
                received_credit: 0,
                weight,
                limits,
                content_length: None,
                response: None,
                saw_response_frame: false,
                remote_end: false,
            },
        );
        Ok(())
    }

    /// Send at most one frame, rotating eligible uploads. Yield to incoming
    /// frames and newly queued requests even when a peer grants a large window.
    pub(super) fn write_data(&mut self, w: &mut impl Write) -> Result<bool, NetError> {
        if self.send_window <= 0 {
            return Ok(false);
        }
        let mut ids = self
            .uploads
            .range(self.last_upload + 1..)
            .chain(self.uploads.range(..=self.last_upload));
        let Some(&id) = ids.find(|id| self.streams[id].send_window > 0) else {
            return Ok(false);
        };
        let stream = self.streams.get_mut(&id).unwrap();
        stream.sent += send_data(
            w, id, &mut self.send_window, &mut stream.send_window, &stream.upload[stream.sent..], true,
        )?;
        self.last_upload = id;
        if stream.sent == stream.upload.len() {
            self.uploads.remove(&id);
            stream.upload = Vec::new();
        }
        Ok(true)
    }

    pub(super) fn frame(
        &mut self,
        w: &mut impl Write,
        kind: u8,
        flags: u8,
        id: u32,
        payload: &[u8],
    ) -> Result<(), NetError> {
        match self.receive(w, kind, flags, id, payload) {
            Ok(()) => Ok(()),
            Err(Fault::Io(e)) => Err(e.into()),
            Err(Fault::Wire(code, reason)) => {
                let _ = send_goaway(w, self.last_promised, code);
                let _ = w.flush();
                for (_, stream) in std::mem::take(&mut self.streams) {
                    let _ = stream
                        .reply
                        .send(Err(Failure::Error(NetError::InvalidHttp(reason))));
                }
                Err(NetError::InvalidHttp(reason))
            }
        }
    }

    fn receive(
        &mut self,
        w: &mut impl Write,
        kind: u8,
        flags: u8,
        id: u32,
        payload: &[u8],
    ) -> WireResult {
        if !self.peer_settings && (kind != SETTINGS || flags & ACK != 0) {
            return Err(Fault::Wire(
                PROTOCOL_ERROR,
                "missing server SETTINGS preface",
            ));
        }
        if self.block.is_some() && (kind != CONTINUATION || self.block.as_ref().unwrap().id != id) {
            return Err(Fault::Wire(PROTOCOL_ERROR, "interrupted header block"));
        }
        if payload.len() > FRAME_SIZE {
            return Err(Fault::Wire(
                FRAME_SIZE_ERROR,
                "frame exceeds advertised limit",
            ));
        }
        match kind {
            SETTINGS | PING | GOAWAY if id != 0 => {
                Err(Fault::Wire(PROTOCOL_ERROR, "connection frame on stream"))
            }
            DATA | HEADERS | PRIORITY | RST_STREAM | PUSH_PROMISE | CONTINUATION if id == 0 => {
                Err(Fault::Wire(PROTOCOL_ERROR, "stream frame on connection"))
            }
            DATA | HEADERS | RST_STREAM | WINDOW_UPDATE | PUSH_PROMISE
                if id != 0 && self.idle(id) =>
            {
                Err(Fault::Wire(PROTOCOL_ERROR, "frame on idle stream"))
            }
            SETTINGS => self.settings(w, flags, payload),
            WINDOW_UPDATE => self.window_update(w, id, payload),
            DATA => self.data(w, id, flags, payload),
            HEADERS | PUSH_PROMISE | CONTINUATION => self.header_frame(w, kind, flags, id, payload),
            GOAWAY => self.goaway(payload),
            RST_STREAM => {
                if payload.len() != 4 {
                    return Err(Fault::Wire(FRAME_SIZE_ERROR, "invalid RST_STREAM length"));
                }
                if let Some(stream) = self.remove(id) {
                    let failure = if uint(payload) == REFUSED_STREAM && !stream.saw_response_frame {
                        Failure::Unprocessed
                    } else {
                        Failure::Error(NetError::InvalidHttp("peer reset stream"))
                    };
                    let _ = stream.reply.send(Err(failure));
                }
                Ok(())
            }
            PING => {
                if payload.len() != 8 {
                    return Err(Fault::Wire(FRAME_SIZE_ERROR, "invalid PING length"));
                }
                if flags & ACK == 0 {
                    write_frame(w, PING, ACK, 0, payload)?;
                }
                Ok(())
            }
            PRIORITY if payload.len() != 5 => self.reset(
                w,
                id,
                FRAME_SIZE_ERROR,
                NetError::InvalidHttp("invalid PRIORITY length"),
            ),
            _ => Ok(()),
        }
    }

    fn idle(&self, id: u32) -> bool {
        if id & 1 == 0 {
            id > self.last_promised
        } else {
            id >= self.next_id
        }
    }
    fn remove(&mut self, id: u32) -> Option<Stream> {
        self.uploads.remove(&id);
        self.streams.remove(&id)
    }
    /// Local cancellation may arrive between fragments of a header block.
    /// Keep decoding that block for the connection's HPACK context.
    pub(super) fn cancel(&mut self, w: &mut impl Write, id: u32) -> io::Result<()> {
        if let Some(stream) = self.remove(id) {
            let _ = stream.reply.send(Err(Failure::Error(NetError::Aborted)));
            write_frame(w, RST_STREAM, 0, id, &CANCEL.to_be_bytes())?;
        }
        Ok(())
    }

    fn reset(&mut self, w: &mut impl Write, id: u32, code: u32, error: NetError) -> WireResult {
        if let Some(stream) = self.remove(id) {
            let _ = stream.reply.send(Err(Failure::Error(error)));
        }
        write_frame(w, RST_STREAM, 0, id, &code.to_be_bytes())?;
        Ok(())
    }

    fn settings(&mut self, w: &mut impl Write, flags: u8, payload: &[u8]) -> WireResult {
        if payload.len() % 6 != 0 || (flags & ACK != 0 && !payload.is_empty()) {
            return Err(Fault::Wire(FRAME_SIZE_ERROR, "invalid SETTINGS length"));
        }
        if flags & ACK != 0 {
            if self.peer_ack {
                return Err(Fault::Wire(PROTOCOL_ERROR, "unexpected SETTINGS ACK"));
            }
            self.peer_ack = true;
            return Ok(());
        }
        if !self.peer_settings {
            // The provisional limit only applies while the server preface is in flight.
            self.max_streams = usize::MAX;
            self.peer_settings = true;
        }
        for param in payload.chunks_exact(6) {
            let key = u16::from_be_bytes([param[0], param[1]]);
            let value = uint(&param[2..]);
            match key {
                1 => self.encoder.set_max_size((value as usize).min(self.profile.header_table_size())),
                2 if value != 0 => return Err(Fault::Wire(PROTOCOL_ERROR, "server enabled push")),
                3 => self.max_streams = value as usize,
                4 => {
                    if value > MAX_ID {
                        return Err(Fault::Wire(
                            FLOW_CONTROL_ERROR,
                            "invalid initial stream window",
                        ));
                    }
                    let delta = i64::from(value) - self.initial_send_window;
                    for stream in self.streams.values_mut() {
                        stream.send_window += delta;
                        if stream.send_window > i64::from(MAX_ID) {
                            return Err(Fault::Wire(FLOW_CONTROL_ERROR, "initial window overflow"));
                        }
                    }
                    self.initial_send_window = i64::from(value);
                }
                5 if !(FRAME_SIZE..=0xffffff).contains(&(value as usize)) => {
                    return Err(Fault::Wire(PROTOCOL_ERROR, "invalid peer frame size"))
                }
                5 => self.max_frame = value as usize,
                6 => self.max_header_list = value as usize,
                SETTINGS_ENABLE_CONNECT_PROTOCOL => match value {
                    0 if !self.enable_connect_protocol => {}
                    1 => self.enable_connect_protocol = true,
                    _ => return Err(Fault::Wire(PROTOCOL_ERROR, "invalid SETTINGS_ENABLE_CONNECT_PROTOCOL")),
                },
                _ => {}
            }
        }
        write_frame(w, SETTINGS, ACK, 0, &[])?;
        Ok(())
    }

    fn window_update(&mut self, w: &mut impl Write, id: u32, payload: &[u8]) -> WireResult {
        if payload.len() != 4 {
            return Err(Fault::Wire(
                FRAME_SIZE_ERROR,
                "invalid WINDOW_UPDATE length",
            ));
        }
        let increment = i64::from(uint(payload) & MAX_ID);
        if id == 0 {
            if increment == 0 {
                return Err(Fault::Wire(
                    PROTOCOL_ERROR,
                    "zero connection window increment",
                ));
            }
            self.send_window += increment;
            if self.send_window > i64::from(MAX_ID) {
                return Err(Fault::Wire(
                    FLOW_CONTROL_ERROR,
                    "connection window overflow",
                ));
            }
        } else if let Some(s) = self.streams.get_mut(&id) {
            if increment == 0 {
                return self.reset(
                    w,
                    id,
                    PROTOCOL_ERROR,
                    NetError::InvalidHttp("zero stream window increment"),
                );
            }
            s.send_window += increment;
            if s.send_window > i64::from(MAX_ID) {
                return self.reset(
                    w,
                    id,
                    FLOW_CONTROL_ERROR,
                    NetError::InvalidHttp("stream window overflow"),
                );
            }
        }
        Ok(())
    }

    fn goaway(&mut self, payload: &[u8]) -> WireResult {
        if payload.len() < 8 {
            return Err(Fault::Wire(FRAME_SIZE_ERROR, "invalid GOAWAY length"));
        }
        let last = uint(payload) & MAX_ID;
        if (last != 0 && last & 1 == 0) || self.last_goaway.is_some_and(|previous| last > previous)
        {
            return Err(Fault::Wire(PROTOCOL_ERROR, "invalid GOAWAY stream id"));
        }
        self.last_goaway = Some(last);
        for (id, stream) in self.streams.split_off(&(last + 1)) {
            self.uploads.remove(&id);
            let failure = if stream.saw_response_frame {
                Failure::Error(NetError::InvalidHttp("GOAWAY contradicted response"))
            } else {
                Failure::Unprocessed
            };
            let _ = stream.reply.send(Err(failure));
        }
        Ok(())
    }
}

mod receive;

#[cfg(test)]
mod tests;
