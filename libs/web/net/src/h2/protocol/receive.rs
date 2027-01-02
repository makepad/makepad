use super::*;

fn return_credit(w: &mut impl Write, id: u32, received: &mut u32, unread: u32) -> io::Result<()> {
    let credit = *received - unread;
    if credit >= CREDIT_BATCH {
        write_frame(w, WINDOW_UPDATE, 0, id, &credit.to_be_bytes())?;
        *received = unread;
    }
    Ok(())
}

impl Stream {
    fn credit(&mut self, w: &mut impl Write, id: u32) -> io::Result<()> {
        let unread = match &self.reply {
            Reply::Streaming { unread: Some(bytes), .. } => *bytes,
            _ => 0,
        };
        return_credit(w, id, &mut self.received_credit, unread)
    }
}

impl Protocol {
    pub(in crate::h2) fn taken(&mut self, w: &mut impl Write, id: u32, bytes: u32) -> io::Result<()> {
        // A terminal frame can overtake the reader.
        if let Some(stream) = self.streams.get_mut(&id) {
            if let Reply::Streaming { unread: Some(unread), .. } = &mut stream.reply {
                *unread -= bytes;
                stream.credit(w, id)?;
            }
        }
        Ok(())
    }

    pub(super) fn data(
        &mut self,
        w: &mut impl Write,
        id: u32,
        flags: u8,
        payload: &[u8],
    ) -> WireResult {
        let bytes = without_padding(flags, payload)?;
        // Flow control counts the padding and pad-length octet, including
        // DATA already in flight when we reset a stream.
        self.received_credit += payload.len() as u32;
        if self.received_credit > self.profile.receive_connection_window() {
            return Err(Fault::Wire(
                FLOW_CONTROL_ERROR,
                "connection receive window exceeded",
            ));
        }
        return_credit(w, 0, &mut self.received_credit, 0)?;
        let Some(stream) = self.streams.get_mut(&id) else {
            return Ok(());
        };
        if stream.remote_end {
            return self.reset(w, id, PROTOCOL_ERROR, NetError::InvalidHttp("DATA after END_STREAM"));
        }
        let Some(response) = stream.response.as_mut() else {
            return self.reset(
                w,
                id,
                PROTOCOL_ERROR,
                NetError::InvalidHttp("DATA before final response"),
            );
        };
        stream.received_credit += payload.len() as u32;
        if stream.received_credit > self.profile.receive_stream_window() {
            return self.reset(
                w,
                id,
                FLOW_CONTROL_ERROR,
                NetError::InvalidHttp("stream receive window exceeded"),
            );
        }
        let length = stream.reply.body_len(&response.body).saturating_add(bytes.len());
        if stream
            .content_length
            .is_some_and(|expected| length as u64 > expected)
        {
            return self.reset(
                w,
                id,
                PROTOCOL_ERROR,
                NetError::InvalidHttp("DATA exceeds content-length"),
            );
        }
        if !stream.reply.pulled() && length > stream.limits.max_body_bytes {
            return self.reset(w, id, CANCEL, NetError::ResponseTooLarge);
        }
        stream.reply.append(&mut response.body, bytes);
        if flags & END_STREAM != 0 {
            self.finish(w, id)
        } else {
            stream.credit(w, id)?;
            Ok(())
        }
    }

    pub(super) fn header_frame(
        &mut self,
        w: &mut impl Write,
        kind: u8,
        flags: u8,
        id: u32,
        payload: &[u8],
    ) -> WireResult {
        let fragment = if kind == CONTINUATION {
            if self.block.is_none() {
                return Err(Fault::Wire(PROTOCOL_ERROR, "unexpected CONTINUATION"));
            }
            payload
        } else {
            let mut fragment = without_padding(flags, payload)?;
            let mut promised = None;
            if kind == PUSH_PROMISE {
                // In-flight pushes before our ENABLE_PUSH=0 is acknowledged
                // still participate in the connection's compression context.
                if self.peer_ack || id & 1 == 0 {
                    return Err(Fault::Wire(PROTOCOL_ERROR, "unexpected PUSH_PROMISE"));
                }
                if fragment.len() < 4 {
                    return Err(Fault::Wire(FRAME_SIZE_ERROR, "short PUSH_PROMISE"));
                }
                let push_id = uint(fragment) & MAX_ID;
                if push_id & 1 != 0 || push_id <= self.last_promised {
                    return Err(Fault::Wire(PROTOCOL_ERROR, "invalid promised stream"));
                }
                self.last_promised = push_id;
                promised = Some(push_id);
                fragment = &fragment[4..];
            } else {
                if flags & PRIORITY_FLAG != 0 {
                    if fragment.len() < 5 {
                        return Err(Fault::Wire(FRAME_SIZE_ERROR, "missing HEADERS priority"));
                    }
                    if (uint(fragment) & MAX_ID) == id {
                        return Err(Fault::Wire(PROTOCOL_ERROR, "stream depends on itself"));
                    }
                    fragment = &fragment[5..];
                }
                if let Some(stream) = self.streams.get_mut(&id) {
                    stream.saw_response_frame = true;
                }
            }
            self.block = Some(Block {
                id,
                promised,
                end_stream: flags & END_STREAM != 0,
                bytes: Vec::new(),
            });
            fragment
        };
        let stream = self.streams.get(&id);
        let max_decoded = stream.map_or(0, |s| s.limits.max_head_bytes);
        // A Huffman symbol uses at most 30 bits. Bound the compressed
        // CONTINUATION buffer too, including for discarded/closed streams.
        let compressed_limit = max_decoded
            .max(NetLimits::default().max_head_bytes)
            .saturating_mul(4);
        let block = self.block.as_mut().unwrap();
        if fragment.len() > compressed_limit.saturating_sub(block.bytes.len()) {
            return Err(Fault::Wire(
                ENHANCE_YOUR_CALM,
                "compressed header block too large",
            ));
        }
        block.bytes.extend_from_slice(fragment);
        if flags & END_HEADERS == 0 {
            return Ok(());
        }
        let block = self.block.take().unwrap();
        let recipient = stream.filter(|_| block.promised.is_none());
        let fields = match self.decoder.decode(
            &block.bytes,
            recipient.map_or(0, |s| s.limits.max_head_bytes),
            recipient.map_or(0, |s| s.limits.max_headers),
        ) {
            Ok(fields) => fields,
            // Decoder consumes the entire block and updates its table before
            // reporting a list limit. The other streams remain usable.
            Err(NetError::HeadersTooLarge) if recipient.is_none() => Vec::new(),
            Err(NetError::HeadersTooLarge) => {
                return self.reset(w, id, CANCEL, NetError::HeadersTooLarge)
            }
            Err(_) => return Err(Fault::Wire(COMPRESSION_ERROR, "invalid HPACK block")),
        };
        if let Some(push_id) = block.promised {
            write_frame(w, RST_STREAM, 0, push_id, &CANCEL.to_be_bytes())?;
            return Ok(());
        }
        let Some(stream) = self.streams.get_mut(&id) else {
            return Ok(());
        };
        if stream.remote_end {
            return self.reset(w, id, PROTOCOL_ERROR, NetError::InvalidHttp("HEADERS after END_STREAM"));
        }
        let trailers = stream.response.is_some();
        let size = fields
            .iter()
            .fold(0usize, |acc, (k, v)| acc.saturating_add(k.len()).saturating_add(v.len()).saturating_add(32));
        let (Some(rem_bytes), Some(rem_headers)) = (
            stream.limits.max_head_bytes.checked_sub(size),
            stream.limits.max_headers.checked_sub(fields.len()),
        ) else {
            return self.reset(w, id, CANCEL, NetError::HeadersTooLarge);
        };
        stream.limits.max_head_bytes = rem_bytes;
        stream.limits.max_headers = rem_headers;
        let section = match headers::response(fields, trailers) {
            Ok(section) => section,
            Err(error) => return self.reset(w, id, PROTOCOL_ERROR, error),
        };
        if trailers {
            if !block.end_stream {
                return self.reset(
                    w,
                    id,
                    PROTOCOL_ERROR,
                    NetError::InvalidHttp("trailers without END_STREAM"),
                );
            }
            if stream.reply.pulled() {
                stream.response.as_mut().unwrap().headers = section.headers;
            }
            return self.finish(w, id);
        }
        let status = section.status.unwrap();
        if status < 200 {
            if block.end_stream {
                return self.reset(
                    w,
                    id,
                    PROTOCOL_ERROR,
                    NetError::InvalidHttp("informational response ended stream"),
                );
            }
            if status == 103 { stream.reply.send_hints(section.headers); }
            return Ok(());
        }
        stream.content_length = if stream.reply.is_tunnel() && (200..300).contains(&status) {
            // A successful CONNECT switches to tunnel bytes, not an HTTP message body.
            None
        } else if stream.head_request || matches!(status, 204 | 205 | 304) {
            Some(0)
        } else {
            section.length
        };
        if !stream.reply.pulled() && stream.content_length.is_some_and(|n| n > stream.limits.max_body_bytes as u64)
        {
            return self.reset(w, id, CANCEL, NetError::ResponseTooLarge);
        }
        let mut response = RawHttpResponse {
            status,
            status_text: Some(Default::default()),
            headers: section.headers,
            body: vec![],
        };
        stream.reply.send_head(&mut response);
        stream.response = Some(response);
        if block.end_stream {
            self.finish(w, id)?;
        } else if stream.preflight {
            // Its head decides a preflight, so the body is not waited for.
            let stream = self.remove(id).unwrap();
            let _ = stream.reply.send(Ok(stream.response.unwrap()));
            write_frame(w, RST_STREAM, 0, id, &CANCEL.to_be_bytes())?;
        }
        Ok(())
    }

    fn finish(&mut self, w: &mut impl Write, id: u32) -> WireResult {
        if let Some(stream) = self.streams.get_mut(&id).filter(|s| s.reply.is_tunnel()) {
            // Preserve the last DATA and the local half for a WebSocket close reply.
            stream.remote_end = true;
            return Ok(());
        }
        let upload_pending = self.uploads.contains(&id);
        let stream = self.remove(id).unwrap();
        let response = stream.response.unwrap();
        if stream
            .content_length
            .is_some_and(|length| length != stream.reply.body_len(&response.body) as u64)
        {
            let _ = stream.reply.send(Err(Failure::Error(NetError::InvalidHttp(
                "response content-length mismatch",
            ))));
            write_frame(w, RST_STREAM, 0, id, &PROTOCOL_ERROR.to_be_bytes())?;
        } else {
            let _ = stream.reply.send(Ok(response));
            if upload_pending {
                // An early final response can complete while the sender is
                // stalled on its upload window. Release that half-stream.
                write_frame(w, RST_STREAM, 0, id, &0u32.to_be_bytes())?;
            }
        }
        Ok(())
    }
}
