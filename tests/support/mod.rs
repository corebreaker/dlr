//! Test helpers: runners for the dlr binary, and a minimal HTTP/1.1 server built on `std::net`,
//! with rustls for its HTTPS variant.
//!
//! Each route of the server answers with a scripted sequence of [`Reply`] values, the last one
//! repeating, and every request is recorded, body included, so that tests can check what dlr
//! sent. The server also counts the answers it sends at once, can refuse those above a limit, and
//! acts as a proxy: it accepts a `CONNECT`, then serves the request sent through the tunnel.

#![allow(dead_code)] // each test binary uses a different subset

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

/// Runs dlr in `dir` with `args`.
pub fn dlr(dir: &Path, args: &[&str]) -> Output {
    command(dir, args).output().expect("run dlr")
}

/// The command that runs dlr in `dir` with `args`, for a test to adjust.
pub fn command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dlr"));
    command.current_dir(dir).args(args);
    command
}

/// Runs dlr in `dir` with `args`, feeding `input` to its stdin.
pub fn dlr_with_stdin(dir: &Path, args: &[&str], input: impl AsRef<[u8]>) -> Output {
    let mut child = command(dir, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run dlr");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin.write_all(input.as_ref()).expect("write to dlr");
    drop(stdin);
    child.wait_with_output().expect("run dlr")
}

/// A file of `tests/data`.
pub fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join(name)
}

/// Starts dlr in `dir` with `args`, its stderr piped. On Windows, it gets a process group of its
/// own, so that Ctrl+Break can reach it alone.
pub fn spawn_dlr(dir: &Path, args: &[&str]) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dlr"));
    command
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    command.spawn().expect("run dlr")
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Sorted names of the entries of `dir`.
pub fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// What the server answers to one request.
#[derive(Clone, Debug)]
pub struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    /// Shared: each request gets a copy of the reply, not of the body.
    body: Arc<[u8]>,
    etag: Option<String>,
    ranges: bool,
    /// Sends only this many bytes of the body, then closes: a connection cut mid-transfer.
    cut_after: Option<usize>,
    /// Sends this many bytes of the body, then stays silent for a while.
    stall: Option<(usize, Duration)>,
    /// Sends the body in pieces of this many bytes, pausing after each: a slow link.
    throttle: Option<(usize, Duration)>,
}

impl Reply {
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        let body: Vec<u8> = body.into();
        Self {
            status: 200,
            headers: Vec::new(),
            body: body.into(),
            etag: None,
            ranges: false,
            cut_after: None,
            stall: None,
            throttle: None,
        }
    }

    pub fn status(status: u16) -> Self {
        Self {
            status,
            ..Self::ok(format!("status {status}"))
        }
    }

    pub fn redirect(location: &str) -> Self {
        Self::status(302).header("Location", location)
    }

    /// The same reply, with another status.
    pub fn with_status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Sends this strong ETag, and compares it with `If-Range`.
    pub fn etag(mut self, etag: &str) -> Self {
        self.etag = Some(etag.to_owned());
        self.header("ETag", etag)
    }

    /// Honours `Range: bytes=FIRST-` and `bytes=FIRST-LAST` requests, as servers that allow
    /// resuming do.
    pub fn ranges(mut self) -> Self {
        self.ranges = true;
        self
    }

    pub fn cut_after(mut self, bytes: usize) -> Self {
        self.cut_after = Some(bytes);
        self
    }

    pub fn stall_after(mut self, bytes: usize, pause: Duration) -> Self {
        self.stall = Some((bytes, pause));
        self
    }

    pub fn throttle(mut self, piece: usize, pause: Duration) -> Self {
        self.throttle = Some((piece, pause));
        self
    }
}

/// A request as the server received it.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    /// Sent with a `Content-Length`, or in chunks.
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// How many times the header `name` was sent.
    pub fn count(&self, name: &str) -> usize {
        self.headers
            .iter()
            .filter(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .count()
    }
}

/// The replies of a path, and how many requests it served.
struct Route {
    replies: Vec<Reply>,
    served: usize,
}

type Routes = Mutex<HashMap<String, Route>>;

/// The answers being sent, and the most sent at once.
#[derive(Default)]
struct Load {
    active: usize,
    peak: usize,
    /// Above this many answers at once, requests get a 503.
    limit: Option<usize>,
    /// Body bytes sent so far.
    sent: u64,
}

pub struct TestServer {
    addr: SocketAddr,
    routes: Arc<Routes>,
    requests: Arc<Mutex<Vec<Request>>>,
    load: Arc<Mutex<Load>>,
    https: bool,
}

impl TestServer {
    /// Starts a server where each path always gets the same reply; others get a 404.
    pub fn start(routes: &[(&str, Reply)]) -> Self {
        Self::scripted(&always(routes))
    }

    /// Starts a server where each path answers with its replies in turn, the last one repeating.
    /// The server lives until the end of the test process.
    pub fn scripted(routes: &[(&str, Vec<Reply>)]) -> Self {
        Self::spawn(routes, None)
    }

    /// Starts an HTTPS server, where each path always gets the same reply. Its certificate, for
    /// 127.0.0.1, is signed by the authority of `tests/data/ca.pem`.
    pub fn start_https(routes: &[(&str, Reply)]) -> Self {
        Self::spawn(&always(routes), Some(tls_config()))
    }

    fn spawn(routes: &[(&str, Vec<Reply>)], tls: Option<Arc<ServerConfig>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the test server");
        let addr = listener.local_addr().expect("test server address");
        let server = Self {
            addr,
            routes: Arc::default(),
            requests: Arc::default(),
            load: Arc::default(),
            https: tls.is_some(),
        };
        for (path, replies) in routes {
            server.replace(path, replies.clone());
        }
        let (routes, requests, load) = (
            Arc::clone(&server.routes),
            Arc::clone(&server.requests),
            Arc::clone(&server.load),
        );
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (routes, requests, load) = (
                    Arc::clone(&routes),
                    Arc::clone(&requests),
                    Arc::clone(&load),
                );
                let tls = tls.clone();
                thread::spawn(move || {
                    let _ = match tls {
                        None => serve(stream, &routes, &requests, &load),
                        Some(config) => serve_tls(stream, config, &routes, &requests, &load),
                    };
                });
            }
        });
        server
    }

    pub fn url(&self, path: &str) -> String {
        let scheme = if self.https { "https" } else { "http" };
        format!("{scheme}://{}{path}", self.addr)
    }

    /// `host:port`, for a proxy URL.
    pub fn address(&self) -> String {
        self.addr.to_string()
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    /// Gives `path` new replies, served from the first one.
    pub fn replace(&self, path: &str, replies: Vec<Reply>) {
        assert!(!replies.is_empty(), "no reply for {path}");
        let route = Route { replies, served: 0 };
        self.routes.lock().unwrap().insert(path.to_owned(), route);
    }

    /// Answers 503 to the requests above `limit` answers at once.
    pub fn limit(&self, limit: usize) {
        self.load.lock().unwrap().limit = Some(limit);
    }

    /// The most answers sent at once.
    pub fn peak(&self) -> usize {
        self.load.lock().unwrap().peak
    }

    /// Body bytes sent so far.
    pub fn sent(&self) -> u64 {
        self.load.lock().unwrap().sent
    }
}

fn always<'a>(routes: &[(&'a str, Reply)]) -> Vec<(&'a str, Vec<Reply>)> {
    routes
        .iter()
        .map(|(path, reply)| (*path, vec![reply.clone()]))
        .collect()
}

/// The TLS configuration of the HTTPS server, with the crypto provider of dlr.
fn tls_config() -> Arc<ServerConfig> {
    let chain = CertificateDer::pem_file_iter(data("server.pem"))
        .expect("read server.pem")
        .collect::<Result<Vec<_>, _>>()
        .expect("parse server.pem");
    let key = PrivateKeyDer::from_pem_file(data("server.key")).expect("read server.key");
    let provider = Arc::new(rustls_rustcrypto::provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .expect("server certificate");
    Arc::new(config)
}

fn serve_tls(
    stream: TcpStream,
    config: Arc<ServerConfig>,
    routes: &Routes,
    recorded: &Mutex<Vec<Request>>,
    load: &Mutex<Load>,
) -> io::Result<()> {
    let connection = ServerConnection::new(config).map_err(io::Error::other)?;
    let mut tls = StreamOwned::new(connection, stream);
    let result = serve(&mut tls, routes, recorded, load);
    tls.conn.send_close_notify();
    let _ = tls.flush();
    result
}

fn serve<S: Read + Write>(
    stream: S,
    routes: &Routes,
    recorded: &Mutex<Vec<Request>>,
    load: &Mutex<Load>,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request = read_request(&mut reader)?;
    if request.method == "CONNECT" {
        // As a proxy: open the tunnel, then serve the request sent through it.
        recorded.lock().unwrap().push(request);
        let out = reader.get_mut();
        out.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
        out.flush()?;
        request = read_request(&mut reader)?;
    }
    let stream = reader.get_mut();
    let reply = next_reply(routes, &request.path);
    recorded.lock().unwrap().push(request.clone());

    let admitted = {
        let mut load = load.lock().unwrap();
        let full = load.limit.is_some_and(|limit| load.active >= limit);
        if !full {
            load.active += 1;
            load.peak = load.peak.max(load.active);
        }
        !full
    };
    if !admitted {
        return send(stream, &Reply::status(503), &request, load);
    }
    let result = send(stream, &reply, &request, load);
    load.lock().unwrap().active -= 1;
    result
}

fn send(
    out: &mut impl Write,
    reply: &Reply,
    request: &Request,
    load: &Mutex<Load>,
) -> io::Result<()> {
    let (status, extra, body) = respond(reply, request);
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    for (name, value) in reply.headers.iter().chain(&extra) {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    out.write_all(head.as_bytes())?;
    let body = &body[..reply.cut_after.unwrap_or(body.len()).min(body.len())];
    match reply.stall {
        Some((bytes, pause)) => {
            let (first, rest) = body.split_at(bytes.min(body.len()));
            write_body(out, first, reply.throttle, load)?;
            out.flush()?;
            thread::sleep(pause);
            write_body(out, rest, reply.throttle, load)?;
        }
        None => write_body(out, body, reply.throttle, load)?,
    }
    out.flush()
}

fn write_body(
    out: &mut impl Write,
    body: &[u8],
    throttle: Option<(usize, Duration)>,
    load: &Mutex<Load>,
) -> io::Result<()> {
    let (piece, pause) = throttle.unwrap_or((body.len().max(1), Duration::ZERO));
    let mut chunks = body.chunks(piece).peekable();
    while let Some(chunk) = chunks.next() {
        out.write_all(chunk)?;
        load.lock().unwrap().sent += chunk.len() as u64;
        // No pause after the last piece: the answer ends as soon as the client has it all.
        if chunks.peek().is_some() && !pause.is_zero() {
            thread::sleep(pause);
        }
    }
    Ok(())
}

fn read_request(reader: &mut impl BufRead) -> io::Result<Request> {
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or("/").to_owned();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let mut request = Request {
        method,
        path,
        headers,
        body: Vec::new(),
    };
    let length = request.header("content-length").map(str::parse::<u64>);
    let chunked = request
        .header("transfer-encoding")
        .is_some_and(|coding| coding.eq_ignore_ascii_case("chunked"));
    if let Some(length) = length {
        let length = length.map_err(io::Error::other)?;
        reader.take(length).read_to_end(&mut request.body)?;
    } else if chunked {
        request.body = read_chunks(reader)?;
    }
    Ok(request)
}

/// A body sent in chunks, up to the empty line after the last one.
fn read_chunks(reader: &mut impl BufRead) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let size = line.trim().split(';').next().unwrap_or_default();
        let size = usize::from_str_radix(size, 16).map_err(io::Error::other)?;
        if size == 0 {
            // Trailers, if any, up to the empty line.
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
                    return Ok(body);
                }
            }
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader.read_exact(&mut body[start..])?;
        let mut end = [0; 2];
        reader.read_exact(&mut end)?;
    }
}

fn next_reply(routes: &Routes, path: &str) -> Reply {
    let mut routes = routes.lock().unwrap();
    let Some(route) = routes.get_mut(path) else {
        return Reply::status(404);
    };
    let index = route.served.min(route.replies.len() - 1);
    route.served += 1;
    route.replies[index].clone()
}

/// Status, extra headers and body of the answer, applying `Range` and `If-Range` when the reply
/// honours ranges.
fn respond<'r>(reply: &'r Reply, request: &Request) -> (u16, Vec<(String, String)>, &'r [u8]) {
    let mut extra = Vec::new();
    if !reply.ranges || reply.status != 200 {
        return (reply.status, extra, &reply.body);
    }
    extra.push(("Accept-Ranges".to_owned(), "bytes".to_owned()));
    let range = request.header("range").and_then(parse_range);
    let unchanged = request
        .header("if-range")
        .is_none_or(|validator| reply.etag.as_deref() == Some(validator));
    let len = reply.body.len();
    match range {
        Some((first, _)) if unchanged && first >= len => {
            extra.push(("Content-Range".to_owned(), format!("bytes */{len}")));
            (416, extra, &[])
        }
        Some((first, last)) if unchanged => {
            let last = last.map_or(len - 1, |last| last.min(len - 1));
            extra.push((
                "Content-Range".to_owned(),
                format!("bytes {first}-{last}/{len}"),
            ));
            (206, extra, &reply.body[first..=last])
        }
        _ => (200, extra, &reply.body),
    }
}

/// `bytes=FIRST-` or `bytes=FIRST-LAST`.
fn parse_range(value: &str) -> Option<(usize, Option<usize>)> {
    let (first, last) = value.strip_prefix("bytes=")?.split_once('-')?;
    let first = first.parse().ok()?;
    let last = match last {
        "" => None,
        last => Some(last.parse().ok().filter(|&last| last >= first)?),
    };
    Some((first, last))
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        307 => "Temporary Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        408 => "Request Timeout",
        416 => "Range Not Satisfiable",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}
