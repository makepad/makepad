use crate::types::{HttpRequest, WebSocketMessage};
use crate::web_socket_parser::{
    WebSocketMessage as ParsedWebSocketMessage, WebSocketMessageFormat, WebSocketMessageHeader,
    WebSocketParser,
};
use makepad_live_id::LiveId;
use std::{
    io::{Read, Write},
    sync::mpsc::{channel, Sender, TryRecvError},
    time::{Duration, Instant},
};

use crate::socket_stream::SocketStream;

pub struct LinuxWebSocket {
    sender: Option<Sender<WebSocketMessage>>,
}

impl Drop for LinuxWebSocket {
    fn drop(&mut self) {
        self.sender.take();
    }
}

impl LinuxWebSocket {
    pub fn send_message(&mut self, message: WebSocketMessage) -> Result<(), ()> {
        if let Some(sender) = &mut self.sender {
            if sender.send(message).is_err() {
                return Err(());
            }
            return Ok(());
        }
        Err(())
    }

    pub fn close(&mut self) {
        self.sender.take();
    }

    pub fn open(
        _socket_id: LiveId,
        request: HttpRequest,
        rx_sender: Sender<WebSocketMessage>,
    ) -> LinuxWebSocket {
        let (sender, receiver) = channel();
        std::thread::spawn(move || {
            let (mut stream, leftover) = match Self::connect(&request) {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = rx_sender.send(WebSocketMessage::Error(err));
                    return;
                }
            };
            let _ = rx_sender.send(WebSocketMessage::Opened);
            let mut web_socket = WebSocketParser::new();
            let mut done = false;
            if !leftover.is_empty() {
                parse_incoming(
                    &mut web_socket,
                    &mut stream,
                    &rx_sender,
                    &mut done,
                    &leftover,
                );
            }

            while !done {
                loop {
                    match receiver.try_recv() {
                        Ok(msg) => {
                            if handle_outgoing_message(&mut stream, msg) {
                                done = true;
                                break;
                            }
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            done = true;
                            break;
                        }
                    }
                }

                if done {
                    break;
                }

                let mut buffer = [0u8; 65535];
                match stream.read(&mut buffer) {
                    Ok(0) => {
                        let _ = rx_sender.send(WebSocketMessage::Closed);
                        done = true;
                    }
                    Ok(bytes_read) => parse_incoming(
                        &mut web_socket,
                        &mut stream,
                        &rx_sender,
                        &mut done,
                        &buffer[0..bytes_read],
                    ),
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(err) => {
                        let _ = rx_sender.send(WebSocketMessage::Error(format!(
                            "Failed to receive data: {err}"
                        )));
                        let _ = rx_sender.send(WebSocketMessage::Closed);
                        done = true;
                    }
                }
            }
            stream.shutdown();
        });

        LinuxWebSocket {
            sender: Some(sender),
        }
    }

    fn connect(request: &HttpRequest) -> Result<(SocketStream, Vec<u8>), String> {
        let split = request.split_url();
        let is_tls = match split.proto {
            "ws" | "http" => false,
            "wss" | "https" => true,
            other => return Err(format!("unsupported websocket scheme: {other}")),
        };
        let mut stream = SocketStream::connect(split.host, split.port, is_tls, request.ignore_ssl_cert)
            .map_err(|e| format!("Error connecting websocket stream: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

        let path = if split.file.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", split.file)
        };
        let default_port = if is_tls { "443" } else { "80" };
        let host_header = if split.port == default_port {
            split.host.to_string()
        } else {
            format!("{}:{}", split.host, split.port)
        };

        let mut random = [0; 16];
        crate::blocking_http::secure_random(&mut random).map_err(|e| e.to_string())?;
        let key = crate::digest::base64_encode(&random);
        let mut http_request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n"
        );
        http_request.push_str(&request.get_headers_string());
        http_request.push_str("\r\n");

        stream.write_all(http_request.as_bytes()).and_then(|_| stream.flush()).map_err(|e| e.to_string())?;
        let leftover = read_websocket_handshake_response(&mut stream, &key)?;
        Ok((stream, leftover))
    }
}

// Mask in place so the worker never copies a whole outgoing message.
fn write_frame(stream: &mut SocketStream, opcode: u8, data: &mut [u8]) -> std::io::Result<()> {
    let header = WebSocketMessageHeader::from_len(data.len(), WebSocketMessageFormat::Binary, false);
    let mut bytes = [0; 14];
    let len = header.as_slice().len();
    bytes[..len].copy_from_slice(header.as_slice());
    bytes[0] = 0x80 | opcode;
    bytes[1] |= 0x80;
    let mask = &mut bytes[len..len + 4];
    crate::blocking_http::secure_random(mask)?;
    for (i, byte) in data.iter_mut().enumerate() {
        *byte ^= mask[i % 4];
    }
    stream.write_all(&bytes[..len + 4])?;
    stream.write_all(data)?;
    stream.flush()
}

fn handle_outgoing_message(stream: &mut SocketStream, msg: WebSocketMessage) -> bool {
    match msg {
        WebSocketMessage::Binary(mut data) => write_frame(stream, 2, &mut data).is_err(),
        WebSocketMessage::String(data) => write_frame(stream, 1, &mut data.into_bytes()).is_err(),
        WebSocketMessage::Closed => true,
        WebSocketMessage::Opened => false,
        WebSocketMessage::Error(_) => false,
    }
}

fn parse_incoming(
    web_socket: &mut WebSocketParser,
    stream: &mut SocketStream,
    rx_sender: &Sender<WebSocketMessage>,
    done: &mut bool,
    bytes: &[u8],
) {
    web_socket.parse(bytes, |result| match result {
        Ok(ParsedWebSocketMessage::Ping(data)) => {
            if data.len() > 125 || write_frame(stream, 10, &mut data.to_vec()).is_err() {
                *done = true;
                let _ = rx_sender.send(WebSocketMessage::Error("Pong message send failed".into()));
            }
        }
        Ok(ParsedWebSocketMessage::Pong(_)) => {}
        Ok(ParsedWebSocketMessage::Text(text)) => {
            if rx_sender
                .send(WebSocketMessage::String(text.into()))
                .is_err()
            {
                *done = true;
            }
        }
        Ok(ParsedWebSocketMessage::Binary(data)) => {
            if rx_sender
                .send(WebSocketMessage::Binary(std::mem::take(data)))
                .is_err()
            {
                *done = true;
            }
        }
        Ok(ParsedWebSocketMessage::Close) => {
            let _ = rx_sender.send(WebSocketMessage::Closed);
            *done = true;
        }
        Err(e) => {
            let _ = rx_sender.send(WebSocketMessage::Error(format!(
                "WebSocket parse error: {e:?}"
            )));
        }
    });
}

fn read_websocket_handshake_response(stream: &mut SocketStream, key: &str) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut data = Vec::with_capacity(4096);
    let mut buf = [0u8; 4096];

    loop {
        if let Some(end) = find_header_end(&data) {
            let head = String::from_utf8_lossy(&data[..end]);
            let status_line = head.lines().next().unwrap_or_default();
            if !(status_line.starts_with("HTTP/1.1 101") || status_line.starts_with("HTTP/1.0 101"))
            {
                return Err(format!(
                    "websocket upgrade rejected: {}",
                    status_line.trim()
                ));
            }
            let accept = WebSocketParser::accept_key(key);
            if !head.lines().filter_map(|line| line.split_once(':')).any(|(name, value)| {
                name.eq_ignore_ascii_case("Sec-WebSocket-Accept") && value.trim() == accept
            }) {
                return Err("invalid Sec-WebSocket-Accept".into());
            }
            return Ok(data[end..].to_vec());
        }

        if Instant::now() >= deadline {
            return Err("timeout waiting for websocket upgrade response".to_string());
        }

        match stream.read(&mut buf) {
            Ok(0) => return Err("connection closed during websocket handshake".to_string()),
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(format!("failed to read websocket handshake: {err}")),
        }
    }
}

fn find_header_end(data: &[u8]) -> Option<usize> {
    data.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
}
