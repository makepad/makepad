//! Script net runs against any `NetworkRuntimeService`: these tests link no
//! network runtime, only the API crate and a mock of the service.

use makepad_script_std::makepad_network_api::{
    HttpRequest, HttpResponse, HttpServerResponseBuffers, NetworkError, NetworkHttpReplyHandle,
    NetworkHttpServer, NetworkHttpServerEvent, NetworkHttpServerHandle, NetworkHttpServerHeaders,
    NetworkResponse, NetworkRuntimeService, NetworkSocket, NetworkSocketHandle,
};
use makepad_script_std::makepad_script::{makepad_live_id::LiveId, script, *};
use makepad_script_std::{pump, pump_network_runtime, script_mod, with_vm, ScriptStd};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Log = Arc<Mutex<Vec<String>>>;

fn log(log: &Log, line: String) {
    log.lock().unwrap().push(line);
}

#[derive(Default)]
struct MockRuntime {
    refuse_urls: bool,
    log: Log,
    responses: Mutex<VecDeque<NetworkResponse>>,
    /// What the next server started here hands out, in order.
    server_events: Mutex<VecDeque<NetworkHttpServerEvent>>,
}

impl NetworkRuntimeService for MockRuntime {
    fn http_start(&self, request_id: LiveId, request: HttpRequest) -> Result<(), NetworkError> {
        log(&self.log, format!("http_start {}", request.url));
        let response = HttpResponse::new(LiveId(42), 200, BTreeMap::new(), Some(b"ok".to_vec()));
        self.responses.lock().unwrap().push_back(NetworkResponse::HttpResponse {
            request_id,
            response,
        });
        Ok(())
    }

    fn ws_open(&self, _socket_id: LiveId, _request: HttpRequest) -> Result<(), NetworkError> {
        Ok(())
    }

    fn try_recv(&self) -> Option<NetworkResponse> {
        self.responses.lock().unwrap().pop_front()
    }

    fn check_url(&self, site: &str, url: &str) -> io::Result<()> {
        log(&self.log, format!("check_url {site}: {url}"));
        if self.refuse_urls {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "local network access refused",
            ));
        }
        Ok(())
    }

    fn start_http_server(
        &self,
        listen_address: &str,
        post_max_size: u64,
    ) -> Result<NetworkHttpServerHandle, String> {
        log(&self.log, format!("listen {listen_address} {post_max_size}"));
        Ok(NetworkHttpServerHandle::new(MockHttpServer {
            events: Mutex::new(std::mem::take(&mut *self.server_events.lock().unwrap())),
            log: self.log.clone(),
        }))
    }

    fn connect_socket(
        &self,
        host: &str,
        port: &str,
        use_tls: bool,
        ignore_ssl_cert: bool,
    ) -> io::Result<NetworkSocketHandle> {
        log(&self.log, format!("connect {host} {port} {use_tls} {ignore_ssl_cert}"));
        Ok(NetworkSocketHandle::new(MockSocket {
            log: self.log.clone(),
            tls_reads: None,
        }))
    }
}

struct MockHttpServer {
    events: Mutex<VecDeque<NetworkHttpServerEvent>>,
    log: Log,
}

impl NetworkHttpServer for MockHttpServer {
    fn try_recv(&self) -> Option<NetworkHttpServerEvent> {
        self.events.lock().unwrap().pop_front()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        log(&self.log, "server stopped".to_string());
    }
}

/// Plain, every read times out. After the upgrade: one timeout of each kind,
/// then "hello", then timeouts again.
struct MockSocket {
    log: Log,
    tls_reads: Option<usize>,
}

impl io::Read for MockSocket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let step = self.tls_reads.as_mut().map(|reads| {
            *reads += 1;
            *reads
        });
        match step {
            Some(1) => Err(io::Error::new(io::ErrorKind::TimedOut, "read timed out")),
            Some(2) => Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted")),
            Some(3) => {
                buf[..5].copy_from_slice(b"hello");
                Ok(5)
            }
            _ => {
                std::thread::sleep(Duration::from_millis(1));
                Err(io::Error::new(io::ErrorKind::WouldBlock, "no data"))
            }
        }
    }
}

impl io::Write for MockSocket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        log(&self.log, format!("write {}", String::from_utf8_lossy(buf)));
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl NetworkSocket for MockSocket {
    fn into_tls(mut self, host: &str, ignore_ssl_cert: bool) -> io::Result<Self> {
        log(&self.log, format!("into_tls {host} {ignore_ssl_cert}"));
        self.tls_reads = Some(0);
        Ok(self)
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        log(&self.log, format!("read timeout {timeout:?}"));
        Ok(())
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        log(&self.log, format!("write timeout {timeout:?}"));
        Ok(())
    }

    fn shutdown(&mut self) {
        log(&self.log, "shutdown".to_string());
    }
}

impl Drop for MockSocket {
    fn drop(&mut self) {
        log(&self.log, "socket dropped".to_string());
    }
}

fn host(runtime: &Arc<MockRuntime>) -> ScriptVmHost<(), ScriptStd> {
    let mut host = ScriptVmHost::new((), ScriptStd::with_network_runtime(runtime.clone()));
    host.script_vm = Some(Box::new(ScriptVmBase::new()));
    with_vm(&mut host.host_context(), script_mod);
    host
}

/// Pumps the host until `done` says so (the socket thread works meanwhile).
fn pump_until(host: &mut ScriptVmHost<(), ScriptStd>, what: &str, mut done: impl FnMut(&mut ScriptVmHost<(), ScriptStd>) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        pump(&mut host.host_context());
        if done(host) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn headless_http_request_resolves_promise_through_script_std() {
    let runtime = Arc::new(MockRuntime::default());
    let mut host = host(&runtime);

    let promise = with_vm(&mut host.host_context(), |vm| {
        vm.eval(script! {
            use mod.std
            use mod.net
            let p = std.promise()
            let req = net.HttpRequest{
                url: "https://example.com"
                method: net.HttpMethod.GET
            }
            net.http_request(req) do net.HttpEvents{
                on_response: |res| p.resolve(res.status_code)
                on_error: |_err| p.resolve(-1)
            }
            p
        })
    });

    let promise = promise
        .as_handle()
        .expect("script should return a promise handle");
    assert_eq!(host.std.data.http_requests.len(), 1);
    assert_eq!(
        *runtime.log.lock().unwrap(),
        ["check_url http request: https://example.com", "http_start https://example.com"],
        "the URL is checked, then started, on the runtime"
    );

    let responses = pump_network_runtime(&mut host.host_context());
    assert_eq!(responses.len(), 1);
    assert!(host.std.data.http_requests.is_empty());

    let tasks = host.std.data.tasks.tasks.borrow();
    let task = tasks
        .iter()
        .find(|task| task.handle == promise)
        .expect("promise task should exist");
    match host
        .script_vm
        .as_ref()
        .unwrap()
        .heap
        .array_values(task.queue.as_array())
    {
        Some((front, back)) => {
            assert_eq!(front.len() + back.len(), 1);
            assert_eq!(front.iter().chain(back).next().unwrap().as_f64(), Some(200.0));
        }
        _ => panic!("unexpected promise queue storage kind"),
    }
}

#[test]
fn headless_check_url_refusal_blocks_http_request() {
    let runtime = Arc::new(MockRuntime {
        refuse_urls: true,
        ..Default::default()
    });
    let mut host = host(&runtime);

    let (value, errors) = with_vm(&mut host.host_context(), |vm| {
        vm.capture_errors();
        let value = vm.eval(script! {
            use mod.net
            net.http_request(net.HttpRequest{url: "http://192.0.2.1/private"}) do net.HttpEvents{}
        });
        (value, vm.take_errors())
    });
    assert!(value.is_err(), "the request must trap");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("http request failed: local network access refused")),
        "unexpected errors: {errors:?}"
    );
    assert!(host.std.data.http_requests.is_empty(), "no request is kept");
    assert_eq!(
        *runtime.log.lock().unwrap(),
        ["check_url http request: http://192.0.2.1/private"],
        "a refused URL never reaches http_start"
    );
}

#[test]
fn headless_socket_stream_read_write_start_tls_and_close() {
    let runtime = Arc::new(MockRuntime::default());
    let mut host = host(&runtime);
    let stream = with_vm(&mut host.host_context(), |vm| {
        vm.eval(script! {
            use mod.net
            let s = net.socket_stream(net.SocketStreamOptions{
                host: "plain.example"
                port: "25"
                read_timeout_ms: 10
            })
            s.write_string("EHLO")
            s.start_tls("secure.example", true)
            s
        })
    });
    assert!(stream.as_handle().is_some(), "socket_stream returns a handle: {stream:?}");
    assert_eq!(host.std.data.socket_streams.borrow().len(), 1);

    // The data comes after three reads that timed out, one of each kind: the
    // reader went on past all of them, and reads the upgraded stream.
    pump_until(&mut host, "the upgraded stream's data", |host| {
        with_vm(&mut host.host_context(), |vm| {
            let code = script! { #(stream).pending };
            vm.eval(code).as_f64()
        }) == Some(1.0)
    });
    let text = with_vm(&mut host.host_context(), |vm| {
        let code = script! { #(stream).next_string() };
        let value = vm.eval(code);
        vm.string_with(value, |_vm, s| s.to_string())
    });
    assert_eq!(text.as_deref(), Some("hello"));
    let state = with_vm(&mut host.host_context(), |vm| {
        let (closed, error) = (script! { #(stream).closed }, script! { #(stream).error });
        (vm.eval(closed).as_bool(), vm.eval(error).is_nil())
    });
    assert_eq!(state, (Some(false), true), "timeouts neither close the stream nor set its error");

    with_vm(&mut host.host_context(), |vm| {
        let code = script! { #(stream).close() };
        vm.eval(code)
    });
    let closed = runtime.log.clone();
    pump_until(&mut host, "the socket thread's end", |_| {
        closed.lock().unwrap().iter().any(|line| line == "socket dropped")
    });
    assert_eq!(
        *runtime.log.lock().unwrap(),
        [
            "connect plain.example 25 false false",
            "read timeout Some(10ms)",
            "write timeout None",
            "write EHLO",
            "into_tls secure.example true",
            "shutdown",
            "socket dropped",
        ]
    );
}

#[test]
fn headless_http_server_dispatches_get_post_and_reply() {
    let runtime = Arc::new(MockRuntime::default());
    let replies = Arc::new(Mutex::new(Vec::new()));
    let reply = || {
        let replies = replies.clone();
        NetworkHttpReplyHandle::new(move |response: HttpServerResponseBuffers| {
            replies.lock().unwrap().push(response.into_parts());
        })
    };
    let headers = |verb: &str, path: &str| NetworkHttpServerHeaders {
        addr_text: "192.0.2.7:4000".to_string(),
        lines: vec![format!("{verb} {path} HTTP/1.1"), "Host: test".to_string()],
        verb: verb.to_string(),
        path: path.to_string(),
        path_no_slash: path.trim_start_matches('/').to_string(),
        search: None,
        content_length: None,
        accept_encoding: None,
        sec_websocket_key: None,
    };
    runtime.server_events.lock().unwrap().extend([
        NetworkHttpServerEvent::Get {
            headers: headers("GET", "/page"),
            reply: reply(),
        },
        NetworkHttpServerEvent::Post {
            headers: headers("POST", "/upload"),
            body: b"data".to_vec(),
            reply: reply(),
        },
    ]);
    let mut host = host(&runtime);

    let id = with_vm(&mut host.host_context(), |vm| {
        vm.eval(script! {
            use mod.net
            net.http_server(net.HttpServerOptions{listen: "127.0.0.1:0"}) do net.HttpServerEvents{
                on_get: |headers| headers.path
                on_post: |headers, body| net.HttpServerResponse{
                    header: headers.verb + " " + headers.path_no_slash + " " + headers.lines[1]
                    body: body
                }
            }
        })
    });
    assert!(!id.is_err() && !id.is_nil(), "http_server returns its id: {id:?}");
    assert_eq!(host.std.data.http_servers.len(), 1);
    assert!(replies.lock().unwrap().is_empty(), "nothing is answered before the pump");

    pump(&mut host.host_context());
    assert_eq!(
        *replies.lock().unwrap(),
        [
            // on_get gave no HttpServerResponse: the default page.
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n".to_string(),
                b"No body".to_vec()
            ),
            // on_post saw the headers and the body, and its response came back whole.
            ("POST upload Host: test".to_string(), b"data".to_vec()),
        ]
    );

    host.std.data.http_servers.clear();
    assert_eq!(
        *runtime.log.lock().unwrap(),
        ["listen 127.0.0.1:0 10485760", "server stopped"],
        "dropping the script server stops the runtime's"
    );
}
