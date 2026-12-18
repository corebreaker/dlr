//! Test helpers: a runner for the dlr binary, and a minimal HTTP/1.1 server built on `std::net`
//! only.
//!
//! Each route of the server answers with a scripted sequence of [`Reply`] values, the last one
//! repeating, and every request is recorded so that tests can check what dlr sent.

#![allow(dead_code)] // each test binary uses a different subset

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Runs dlr in `dir` with `args`.
pub fn dlr(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dlr"))
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run dlr")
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
    body: Vec<u8>,
    etag: Option<String>,
    ranges: bool,
    /// Sends only this many bytes of the body, then closes: a connection cut mid-transfer.
    cut_after: Option<usize>,
    /// Sends this many bytes of the body, then stays silent for a while.
    stall: Option<(usize, Duration)>,
}

impl Reply {
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: body.into(),
            etag: None,
            ranges: false,
            cut_after: None,
            stall: None,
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

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Sends this strong ETag, and compares it with `If-Range`.
    pub fn etag(mut self, etag: &str) -> Self {
        self.etag = Some(etag.to_owned());
        self.header("ETag", etag)
    }

    /// Honours `Range: bytes=N-` requests, as servers that allow resuming do.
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
}

/// A request as the server received it.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// The replies of a path, and how many requests it served.
struct Route {
    replies: Vec<Reply>,
    served: usize,
}

type Routes = Mutex<HashMap<String, Route>>;

pub struct TestServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl TestServer {
    /// Starts a server where each path always gets the same reply; others get a 404.
    pub fn start(routes: &[(&str, Reply)]) -> Self {
        let scripted: Vec<(&str, Vec<Reply>)> = routes
            .iter()
            .map(|(path, reply)| (*path, vec![reply.clone()]))
            .collect();
        Self::scripted(&scripted)
    }

    /// Starts a server where each path answers with its replies in turn, the last one repeating.
    /// The server lives until the end of the test process.
    pub fn scripted(routes: &[(&str, Vec<Reply>)]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the test server");
        let addr = listener.local_addr().expect("test server address");
        let routes: Arc<Routes> = Arc::new(Mutex::new(
            routes
                .iter()
                .map(|(path, replies)| {
                    assert!(!replies.is_empty(), "no reply for {path}");
                    let route = Route {
                        replies: replies.clone(),
                        served: 0,
                    };
                    ((*path).to_owned(), route)
                })
                .collect(),
        ));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let routes = Arc::clone(&routes);
                let recorded = Arc::clone(&recorded);
                thread::spawn(move || {
                    let _ = serve(stream, &routes, &recorded);
                });
            }
        });
        Self { addr, requests }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

fn serve(
    stream: TcpStream,
    routes: &Routes,
    recorded: &Mutex<Vec<Request>>,
) -> std::io::Result<()> {
    let request = read_request(&stream)?;
    let reply = next_reply(routes, &request.path);
    recorded.lock().unwrap().push(request.clone());

    let (status, extra, body) = respond(&reply, &request);
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    for (name, value) in reply.headers.iter().chain(&extra) {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let mut out = stream;
    out.write_all(head.as_bytes())?;
    let body = &body[..reply.cut_after.unwrap_or(body.len()).min(body.len())];
    match reply.stall {
        Some((bytes, pause)) => {
            let (first, rest) = body.split_at(bytes.min(body.len()));
            out.write_all(first)?;
            out.flush()?;
            thread::sleep(pause);
            out.write_all(rest)?;
        }
        None => out.write_all(body)?,
    }
    out.flush()
}

fn read_request(stream: &TcpStream) -> std::io::Result<Request> {
    let mut reader = BufReader::new(stream.try_clone()?);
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
    Ok(Request {
        method,
        path,
        headers,
    })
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
    let start = request
        .header("range")
        .and_then(|range| range.strip_prefix("bytes="))
        .and_then(|range| range.strip_suffix('-'))
        .and_then(|start| start.parse::<usize>().ok());
    let unchanged = request
        .header("if-range")
        .is_none_or(|validator| reply.etag.as_deref() == Some(validator));
    let len = reply.body.len();
    match start {
        Some(start) if unchanged && start >= len => {
            extra.push(("Content-Range".to_owned(), format!("bytes */{len}")));
            (416, extra, &[])
        }
        Some(start) if unchanged => {
            let range = format!("bytes {start}-{}/{len}", len - 1);
            extra.push(("Content-Range".to_owned(), range));
            (206, extra, &reply.body[start..])
        }
        _ => (200, extra, &reply.body),
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}
