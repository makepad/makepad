use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

use makepad_live_id::LiveId;

use crate::backend::{default_backend, EventSink, NetworkBackend};
use crate::http_server::HttpServer;
use crate::types::{HttpRequest, NetworkError, NetworkResponse, WsSend};

#[derive(Default)]
pub struct NetworkConfig {
    pub backend: Option<Arc<dyn NetworkBackend>>,
}

pub struct NetworkRuntime {
    backend: Arc<dyn NetworkBackend>,
    sink: EventSink,
    receiver: Mutex<Receiver<NetworkResponse>>,
}

impl NetworkRuntime {
    pub fn new(config: NetworkConfig) -> Self {
        let backend = config.backend.unwrap_or_else(default_backend);
        Self::with_backend(backend)
    }

    pub fn with_backend(backend: Arc<dyn NetworkBackend>) -> Self {
        let (sender, receiver) = channel();
        Self {
            backend,
            sink: EventSink::new(sender),
            receiver: Mutex::new(receiver),
        }
    }

    pub fn set_wake_fn(&self, wake_fn: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.sink.set_wake_fn(wake_fn);
    }

    /// Events of `socket_id` are delivered without waking or signaling the
    /// UI thread: its loop blocks on this runtime and reads them itself.
    pub fn set_quiet_socket(&self, socket_id: Option<LiveId>) {
        self.sink.set_quiet_socket(socket_id);
    }

    /// Events of `socket_id` wake the event loop through the wake fn but
    /// raise no UI signal: the platform loop reads them itself (a hosted
    /// child's host socket), so no `Event::Signal` goes to the app for them.
    pub fn set_loop_socket(&self, socket_id: Option<LiveId>) {
        self.sink.set_loop_socket(socket_id);
    }

    pub fn http_start(&self, request_id: LiveId, request: HttpRequest) -> Result<(), NetworkError> {
        self.sink.ledger.http_started(request_id, &request);
        if let Err(e) = crate::lan::check_url("http request", &request.url) {
            self.sink.ledger.ended(request_id, &e.to_string());
            return Err(NetworkError::backend(e.to_string()));
        }
        let started = self.backend.http_start(request_id, request, self.sink.clone());
        if let Err(e) = &started {
            self.sink.ledger.ended(request_id, &format!("refused by the backend: {e:?}"));
        }
        started
    }

    pub fn http_cancel(&self, request_id: LiveId) -> Result<(), NetworkError> {
        self.sink.ledger.ended(request_id, "cancelled by the app");
        self.backend.http_cancel(request_id)
    }

    pub fn ws_open(&self, socket_id: LiveId, request: HttpRequest) -> Result<(), NetworkError> {
        crate::lan::check_url("web socket", &request.url).map_err(|e| NetworkError::backend(e.to_string()))?;
        self.backend.ws_open(socket_id, request, self.sink.clone())
    }

    pub fn ws_send(&self, socket_id: LiveId, message: WsSend) -> Result<(), NetworkError> {
        self.backend.ws_send(socket_id, message)
    }

    pub fn ws_close(&self, socket_id: LiveId) -> Result<(), NetworkError> {
        self.backend.ws_close(socket_id)
    }

    pub fn start_http_server(
        &self,
        http_server: HttpServer,
    ) -> Option<crate::http_server::HttpServerThread> {
        crate::http_server::start_http_server(http_server)
    }

    pub fn start_http_server_with(
        &self,
        http_server: HttpServer,
        options: crate::http_server::HttpListenerOptions,
    ) -> Option<crate::http_server::HttpServerThread> {
        crate::http_server::start_http_server_with(http_server, options)
    }

    pub fn try_recv(&self) -> Option<NetworkResponse> {
        let event = self.receiver.lock().ok()?.try_recv().ok();
        self.sink.ledger.polled(event.as_ref());
        event
    }

    pub fn recv(&self) -> Result<NetworkResponse, NetworkError> {
        let event = self
            .receiver
            .lock()
            .map_err(|_| NetworkError::ChannelClosed)?
            .recv()
            .map_err(|_| NetworkError::ChannelClosed)?;
        self.sink.ledger.polled(Some(&event));
        Ok(event)
    }

    // Timed std channel waits read an unavailable clock on wasm workers.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn recv_timeout(&self, duration: Duration) -> Option<NetworkResponse> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let event = self.receiver.lock().ok()?.recv_timeout(duration).ok();
            self.sink.ledger.polled(event.as_ref());
            event
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = duration;
            self.try_recv()
        }
    }
}

impl makepad_network_api::NetworkRuntimeService for NetworkRuntime {
    fn http_start(&self, request_id: LiveId, request: HttpRequest) -> Result<(), NetworkError> {
        NetworkRuntime::http_start(self, request_id, request)
    }

    fn ws_open(&self, socket_id: LiveId, request: HttpRequest) -> Result<(), NetworkError> {
        NetworkRuntime::ws_open(self, socket_id, request)
    }

    fn try_recv(&self) -> Option<NetworkResponse> {
        NetworkRuntime::try_recv(self)
    }

    fn check_url(&self, site: &str, url: &str) -> std::io::Result<()> {
        crate::lan::check_url(site, url)
    }

    fn start_http_server(
        &self,
        listen_address: &str,
        post_max_size: u64,
    ) -> Result<makepad_network_api::NetworkHttpServerHandle, String> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (listen_address, post_max_size);
            Err("http server is not available on wasm32".to_string())
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let listen_address = listen_address
                .parse()
                .map_err(|err| format!("invalid listen address {listen_address:?}: {err}"))?;
            let (server_tx, server_rx) = channel();
            let receiver = crate::ToUIReceiver::default();
            let ui_sender = receiver.sender();
            let thread = crate::http_server::start_http_server(HttpServer {
                listen_address,
                post_max_size,
                post_max_size_overrides: Vec::new(),
                pre_admit_posts: false,
                client_ip_resolver: None,
                trusted_proxy: None,
                allowed_methods: None,
                request: server_tx,
            })
            .ok_or_else(|| format!("http server could not listen on {listen_address}"))?;
            // Lives as long as the server: the channel closes when the stopped
            // listener's last connection ends, and the relay ends with it.
            std::thread::spawn(move || {
                while let Ok(msg) = server_rx.recv() {
                    if ui_sender.send(msg).is_err() {
                        break;
                    }
                }
            });
            Ok(makepad_network_api::NetworkHttpServerHandle::new(
                RuntimeHttpServer { thread, receiver },
            ))
        }
    }

    fn connect_socket(
        &self,
        host: &str,
        port: &str,
        use_tls: bool,
        ignore_ssl_cert: bool,
    ) -> std::io::Result<makepad_network_api::NetworkSocketHandle> {
        crate::SocketStream::connect(host, port, use_tls, ignore_ssl_cert)
            .map(makepad_network_api::NetworkSocketHandle::new)
    }
}

/// A server started through a [`makepad_network_api::NetworkRuntimeHandle`]:
/// its requests wake this side's UI loop and wait in `receiver` for the
/// handle's owner to poll them. Dropping it stops the listener.
#[cfg(not(target_arch = "wasm32"))]
struct RuntimeHttpServer {
    thread: crate::http_server::HttpServerThread,
    receiver: crate::ToUIReceiver<crate::http_server::HttpServerRequest>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for RuntimeHttpServer {
    fn drop(&mut self) {
        self.thread.stop();
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl makepad_network_api::NetworkHttpServer for RuntimeHttpServer {
    fn try_recv(&self) -> Option<makepad_network_api::NetworkHttpServerEvent> {
        use crate::http_server::{HttpServerRequest as R, HttpServerResponse, WebSocketOut};
        use makepad_network_api::{
            NetworkHttpReplyHandle, NetworkHttpServerEvent as E, NetworkHttpServerHeaders,
            NetworkServerWsHandle, ServerWsSendKind,
        };
        fn headers(h: crate::HttpServerHeaders) -> NetworkHttpServerHeaders {
            NetworkHttpServerHeaders {
                addr_text: h.addr_text,
                lines: h.lines,
                verb: h.verb,
                path: h.path,
                path_no_slash: h.path_no_slash,
                search: h.search,
                content_length: h.content_length,
                accept_encoding: h.accept_encoding,
                sec_websocket_key: h.sec_websocket_key,
            }
        }
        fn reply(sender: crate::http_server::HttpServerResponseSender) -> NetworkHttpReplyHandle {
            NetworkHttpReplyHandle::new(move |response| {
                let (header, body) = response.into_parts();
                let _ = sender.send(HttpServerResponse::new(header, body));
            })
        }
        loop {
            return Some(match self.receiver.try_recv().ok()? {
                R::ConnectWebSocket {
                    web_socket_id,
                    headers: h,
                    response_sender,
                } => E::ConnectWebSocket {
                    web_socket_id,
                    headers: headers(h),
                    sender: NetworkServerWsHandle::new(move |kind, bytes| {
                        response_sender
                            .send(match kind {
                                ServerWsSendKind::Binary => WebSocketOut::Binary(bytes.to_vec()),
                                ServerWsSendKind::Text => {
                                    WebSocketOut::Text(String::from_utf8_lossy(bytes).into_owned())
                                }
                                ServerWsSendKind::Close => WebSocketOut::Close,
                            })
                            .is_ok()
                    }),
                },
                R::DisconnectWebSocket { web_socket_id } => E::DisconnectWebSocket { web_socket_id },
                R::BinaryMessage {
                    web_socket_id,
                    data,
                    ..
                } => E::BinaryMessage {
                    web_socket_id,
                    data,
                },
                R::TextMessage {
                    web_socket_id,
                    string,
                    ..
                } => E::TextMessage {
                    web_socket_id,
                    string,
                },
                R::Get {
                    headers: h,
                    response_sender,
                } => E::Get {
                    headers: headers(h),
                    reply: reply(response_sender),
                },
                R::Post {
                    headers: h,
                    body,
                    response,
                } => E::Post {
                    headers: headers(h),
                    body,
                    reply: reply(response),
                },
                // Not asked for (`pre_admit_posts` is off); refused if one comes.
                R::PostPending { body, .. } => {
                    body.reject(HttpServerResponse::new(
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                        Vec::new(),
                    ));
                    continue;
                }
            });
        }
    }

    fn local_addr(&self) -> Option<String> {
        Some(self.thread.local_addr().to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use crate::backend::{EventSink, NetworkBackend};
    use crate::types::{HttpMethod, HttpRequest, HttpResponse, NetworkResponse, WsSend};
    use makepad_live_id::LiveId;

    use super::NetworkRuntime;

    struct TestBackend;

    impl NetworkBackend for TestBackend {
        fn http_start(
            &self,
            request_id: LiveId,
            _request: HttpRequest,
            sink: EventSink,
        ) -> Result<(), crate::types::NetworkError> {
            let response =
                HttpResponse::new(LiveId(42), 200, BTreeMap::new(), Some(b"ok".to_vec()));
            sink.emit(NetworkResponse::HttpResponse {
                request_id,
                response,
            })
        }

        fn http_cancel(&self, _request_id: LiveId) -> Result<(), crate::types::NetworkError> {
            Ok(())
        }

        fn ws_open(
            &self,
            _socket_id: LiveId,
            _request: HttpRequest,
            _sink: EventSink,
        ) -> Result<(), crate::types::NetworkError> {
            Ok(())
        }

        fn ws_send(
            &self,
            _socket_id: LiveId,
            _message: WsSend,
        ) -> Result<(), crate::types::NetworkError> {
            Ok(())
        }

        fn ws_close(&self, _socket_id: LiveId) -> Result<(), crate::types::NetworkError> {
            Ok(())
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn runtime_supports_headless_queue_and_wake_fn() {
        let runtime = NetworkRuntime::with_backend(Arc::new(TestBackend));
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_clone = Arc::clone(&wakes);

        runtime.set_wake_fn(Some(Arc::new(move || {
            wakes_clone.fetch_add(1, Ordering::SeqCst);
        })));

        let request = HttpRequest::new("https://example.com".to_string(), HttpMethod::GET);
        runtime.http_start(LiveId(7), request).unwrap();

        let event = runtime.recv_timeout(Duration::from_millis(50)).unwrap();
        match event {
            NetworkResponse::HttpResponse {
                request_id,
                response,
            } => {
                assert_eq!(request_id, LiveId(7));
                assert_eq!(response.status_code, 200);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    // A loopback round trip waits on real sockets with the std clock.
    #[allow(clippy::disallowed_types, clippy::disallowed_methods)]
    fn runtime_handle_bridges_http_check_url_http_server_and_socket_stream() {
        use makepad_network_api::{
            HttpServerResponseBuffers, NetworkHttpServerEvent, NetworkRuntimeHandle,
        };
        use std::io::{Read, Write};
        use std::time::Instant;

        let handle: NetworkRuntimeHandle =
            Arc::new(NetworkRuntime::with_backend(Arc::new(TestBackend))).into();
        let handle = handle.clone();

        let request = HttpRequest::new("https://example.com".to_string(), HttpMethod::GET);
        handle.http_start(LiveId(7), request).unwrap();
        match handle.try_recv() {
            Some(NetworkResponse::HttpResponse { request_id, response }) => {
                assert_eq!(request_id, LiveId(7));
                assert_eq!(response.status_code, 200);
                assert_eq!(response.body.as_deref(), Some(&b"ok"[..]));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(handle.try_recv().is_none(), "one response per request");
        handle.check_url("http request", "https://example.com").unwrap();
        assert!(handle.start_http_server("not an address", 1024).is_err(), "bad listen address");

        // The server: a GET over a socket of the same handle, answered through the reply.
        let server = handle.start_http_server("127.0.0.1:0", 1024).unwrap();
        let addr = server.local_addr().expect("a bound address");
        let (host, port) = addr.rsplit_once(':').unwrap();
        let mut socket = handle.connect_socket(host, port, false, false).unwrap();
        socket.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        socket.write_all(b"GET /hello?x=1 HTTP/1.1\r\nHost: test\r\n\r\n").unwrap();
        socket.flush().unwrap();

        // Nothing is answered yet, so the read times out with its kind intact.
        let mut buf = [0u8; 256];
        let err = socket.read(&mut buf).unwrap_err();
        assert!(
            matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut),
            "a read timeout keeps its kind: {err:?}"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let event = loop {
            if let Some(event) = server.try_recv() {
                break event;
            }
            assert!(Instant::now() < deadline, "the server never saw the request");
            std::thread::sleep(Duration::from_millis(2));
        };
        let NetworkHttpServerEvent::Get { headers, reply } = event else {
            panic!("expected a GET");
        };
        assert_eq!(headers.verb, "GET");
        assert_eq!(headers.path, "/hello");
        assert_eq!(headers.search.as_deref(), Some("x=1"));
        assert_eq!(headers.view().path_no_slash, "hello");
        assert!(headers.lines.iter().any(|line| line.trim_end() == "Host: test"), "{:?}", headers.lines);
        reply.send(HttpServerResponseBuffers::new(
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n".to_string(),
            b"hi".to_vec(),
        ));

        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\nhi") {
            let n = socket.read(&mut buf).expect("the reply");
            assert!(n > 0, "closed before the reply: {:?}", String::from_utf8_lossy(&response));
            response.extend_from_slice(&buf[..n]);
        }
        assert!(response.starts_with(b"HTTP/1.1 200 OK"));
        socket.shutdown();
        drop(socket);

        // Dropping the handle stops the listener: its port refuses.
        drop(server);
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.connect_socket(host, port, false, false).is_ok() {
            assert!(Instant::now() < deadline, "the listener outlived its handle");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
