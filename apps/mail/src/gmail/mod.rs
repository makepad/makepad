//! Gmail over its REST API: OAuth for a native app, quota and backoff, the
//! JSON and MIME-tree parsers, the HTTPS client and the mail source.
pub mod client;
pub mod encoding;
pub mod oauth;
pub mod parse;
pub mod rate_limit;
pub mod source;

/// Why a Gmail call did not produce its result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GmailError {
    /// The person has to sign in again; nothing retries until they do.
    AuthRequired(String),
    Cancelled,
    /// The saved history position is too old for an incremental sync.
    HistoryExpired,
    /// The message or attachment no longer exists.
    NotFound,
    /// The daily quota is used up; nothing is sent before `until`.
    QuotaPaused { until: std::time::Instant },
    /// Still rate-limited or unreachable after every retry.
    Unavailable(String),
    /// A request Google refuses for a reason retrying cannot fix.
    Terminal(String),
    /// A response this client cannot read.
    Protocol(String),
}

impl std::fmt::Display for GmailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GmailError::AuthRequired(text) => write!(f, "Sign in to Gmail again: {text}"),
            GmailError::Cancelled => f.write_str("Cancelled"),
            GmailError::HistoryExpired => f.write_str("Gmail's change history has expired"),
            GmailError::NotFound => f.write_str("Gmail no longer has this item"),
            GmailError::QuotaPaused { .. } => {
                f.write_str("Gmail's daily quota is used up; Mail will try again later")
            }
            GmailError::Unavailable(text) => write!(f, "Gmail is unreachable: {text}"),
            GmailError::Terminal(text) => f.write_str(text),
            GmailError::Protocol(text) => write!(f, "Unexpected answer from Gmail: {text}"),
        }
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    //! A scratch folder and a loopback HTTP server for tests. No test talks
    //! to Google or reads the machine's own credentials.
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };

    /// A folder under the system's temporary directory, removed on drop.
    pub struct TempDir(PathBuf);
    impl TempDir {
        pub fn new(name: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "makepad-mail-test-{}-{}-{name}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone, Debug)]
    pub struct MockRequest {
        pub method: String,
        /// Path with its query, as sent.
        pub target: String,
        /// Names in lower case.
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }
    impl MockRequest {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
        }
        pub fn path(&self) -> &str {
            self.target.split('?').next().unwrap_or("")
        }
        pub fn body_text(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }
        /// The decoded value of one query or form field.
        pub fn field(&self, name: &str) -> Option<String> {
            let query = self.target.split_once('?').map(|(_, query)| query.to_owned()).unwrap_or_default();
            let form = self.body_text();
            query
                .split('&')
                .chain(form.split('&'))
                .filter_map(|pair| pair.split_once('='))
                .find(|(key, _)| *key == name)
                .and_then(|(_, value)| crate::gmail::encoding::percent_decode_query(value).ok())
        }
    }

    pub struct MockResponse {
        pub status: u16,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }
    impl MockResponse {
        pub fn json(status: u16, body: &str) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: body.as_bytes().to_vec(),
            }
        }
        pub fn header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.into(), value.into()));
            self
        }
    }

    type Handler = dyn Fn(&MockRequest) -> MockResponse + Send + Sync;

    /// Answers each request on 127.0.0.1 with the handler's response and
    /// records what it was sent.
    pub struct MockServer {
        pub url: String,
        requests: Arc<Mutex<Vec<MockRequest>>>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl MockServer {
        pub fn start(handler: impl Fn(&MockRequest) -> MockResponse + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let (seen, stopped) = (requests.clone(), stop.clone());
            let handler: Arc<Handler> = Arc::new(handler);
            let thread = std::thread::spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let (seen, handler) = (seen.clone(), handler.clone());
                            // One thread per connection: clients may overlap.
                            std::thread::spawn(move || serve(stream, &seen, &*handler));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(2)),
                    }
                }
            });
            Self { url, requests, stop, thread: Some(thread) }
        }
        pub fn requests(&self) -> Vec<MockRequest> {
            self.requests.lock().unwrap().clone()
        }
        /// How many requests so far had this method and a path starting with `prefix`.
        pub fn count(&self, method: &str, prefix: &str) -> usize {
            self.requests()
                .iter()
                .filter(|request| request.method == method && request.target.starts_with(prefix))
                .count()
        }
    }
    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn serve(mut stream: TcpStream, seen: &Mutex<Vec<MockRequest>>, handler: &Handler) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(at) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                break at + 4;
            }
            match stream.read(&mut chunk) {
                Ok(n) if n > 0 => raw.extend_from_slice(&chunk[..n]),
                _ => return,
            }
        };
        let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
        let mut lines = head.lines();
        let mut first = lines.next().unwrap_or("").split(' ');
        let (method, target) = (first.next().unwrap_or("").to_owned(), first.next().unwrap_or("").to_owned());
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            .collect();
        let length = headers
            .iter()
            .find(|(name, _)| name == "content-length")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = raw[head_end..].to_vec();
        while body.len() < length {
            match stream.read(&mut chunk) {
                Ok(n) if n > 0 => body.extend_from_slice(&chunk[..n]),
                _ => return,
            }
        }
        let request = MockRequest { method, target, headers, body };
        let response = handler(&request);
        seen.lock().unwrap().push(request);
        let mut out = format!("HTTP/1.1 {} Mock\r\nContent-Length: {}\r\nConnection: close\r\n", response.status, response.body.len());
        for (name, value) in &response.headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        out.push_str("\r\n");
        let _ = stream.write_all(out.as_bytes());
        let _ = stream.write_all(&response.body);
        let _ = stream.flush();
    }
}
