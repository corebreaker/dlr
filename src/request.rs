//! What dlr sends: the method, the headers and the body, from the command line.
//!
//! A GET without a body is a download, with all that goes with it: a file named after the
//! resource, resuming, several connections. Any other request targets a single URL over one
//! connection, without resuming, and its answer goes to stdout unless `--output` or `--dir` says
//! otherwise.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use indicatif::ProgressBar;
use ureq::http::header::{
    ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, IF_RANGE, RANGE, TRANSFER_ENCODING,
};
use ureq::http::{self, HeaderName, HeaderValue, Method, Response, Uri};
use ureq::{Agent, Body, SendBody};

use crate::cli::Cli;
use crate::multipart::Form;
use crate::progress::Display;

/// Headers that dlr sets itself, refused in `--header`.
const RESERVED: [(HeaderName, &str); 4] = [
    (RANGE, "Range"),
    (IF_RANGE, "If-Range"),
    (CONTENT_LENGTH, "Content-Length"),
    (TRANSFER_ENCODING, "Transfer-Encoding"),
];

/// A header given with `--header`.
#[derive(Clone, Debug)]
pub struct Header {
    pub name: HeaderName,
    pub value: HeaderValue,
}

impl Header {
    /// Parses `Name: value`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (name, value) = text
            .split_once(':')
            .ok_or_else(|| format!("`{text}` is not of the form `Name: value`"))?;
        let name = name.trim();
        let parsed = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("`{name}` is not a valid header name"))?;
        if let Some((_, reserved)) = RESERVED.iter().find(|(header, _)| *header == parsed) {
            return Err(format!("dlr sets {reserved} itself"));
        }
        let value = HeaderValue::from_bytes(value.trim().as_bytes())
            .map_err(|_| format!("the value of {name} holds forbidden characters"))?;
        Ok(Self {
            name: parsed,
            value,
        })
    }
}

/// The body of a request.
enum Payload {
    /// In memory: `--data` and `--json`.
    Bytes(Vec<u8>),
    /// A file sent as it is: `--upload-file FILE`.
    File(PathBuf),
    /// Stdin, read as it is sent: `--upload-file -`. It cannot be sent twice.
    Stdin,
    Form(Form),
}

/// What dlr sends to each URL.
pub struct Request {
    method: Method,
    headers: Vec<(HeaderName, HeaderValue)>,
    payload: Option<Payload>,
}

impl Request {
    /// The request described by the command line. Reads the data of `@FILE` and `@-`, and asks
    /// for the password that `--user` lacks.
    pub fn from_cli(cli: &Cli) -> Result<Self> {
        let fixed = |name: HeaderName, value| (name, HeaderValue::from_static(value));
        let mut headers = Vec::new();
        let payload = if !cli.data.is_empty() {
            headers.push(fixed(CONTENT_TYPE, "application/x-www-form-urlencoded"));
            let parts = cli.data.iter().map(|data| read_data(data));
            let parts = parts.collect::<Result<Vec<_>>>()?;
            Some(Payload::Bytes(parts.join(&b'&')))
        } else if let Some(json) = &cli.json {
            headers.push(fixed(CONTENT_TYPE, "application/json"));
            headers.push(fixed(ACCEPT, "application/json"));
            Some(Payload::Bytes(read_data(json)?))
        } else if let Some(path) = &cli.upload_file {
            if path.as_os_str() == "-" {
                Some(Payload::Stdin)
            } else {
                let metadata = fs::metadata(path)
                    .with_context(|| format!("cannot read {}", path.display()))?;
                if metadata.is_dir() {
                    bail!("{} is a directory", path.display());
                }
                Some(Payload::File(path.clone()))
            }
        } else if !cli.form.is_empty() {
            let form = Form::new(cli.form.clone())?;
            headers.push((CONTENT_TYPE, HeaderValue::from_str(&form.content_type())?));
            Some(Payload::Form(form))
        } else {
            None
        };
        let method = match (&cli.method, &payload) {
            (Some(method), _) => method.clone(),
            (None, None) => Method::GET,
            (None, Some(Payload::File(_) | Payload::Stdin)) => Method::PUT,
            (None, Some(_)) => Method::POST,
        };
        if let Some(user) = &cli.user {
            headers.push((AUTHORIZATION, basic(user)?));
        }
        if let Some(token) = &cli.bearer {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
            value.set_sensitive(true);
            headers.push((AUTHORIZATION, value));
        }
        // The headers of the command line replace those of the same name set above.
        headers.retain(|(name, _)| cli.headers.iter().all(|header| header.name != name));
        let given = cli.headers.iter();
        headers.extend(given.map(|header| (header.name.clone(), header.value.clone())));
        Ok(Self {
            method,
            headers,
            payload,
        })
    }

    pub fn method(&self) -> &Method {
        &self.method
    }

    /// Whether this is a download: a GET without a body.
    pub fn is_download(&self) -> bool {
        self.method == Method::GET && self.payload.is_none()
    }

    /// Whether sending the request again does no more harm than sending it once (RFC 9110,
    /// section 9.2.2). Methods unknown to the RFC are assumed not to be.
    pub fn is_idempotent(&self) -> bool {
        [
            Method::GET,
            Method::HEAD,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
            Method::TRACE,
        ]
        .contains(&self.method)
    }

    /// Whether the request can be sent again: not when its body is read from stdin as it goes.
    pub fn can_resend(&self) -> bool {
        !matches!(self.payload, Some(Payload::Stdin))
    }

    /// Sends the request to `uri`, with `extra` headers such as `Range`. A body read from a file
    /// or from stdin moves a progress bar of its own while it is sent.
    pub fn send(
        &self,
        agent: &Agent,
        uri: &Uri,
        extra: &[(HeaderName, String)],
        display: &Display,
    ) -> Result<Response<Body>, ureq::Error> {
        let mut builder = http::Request::builder()
            .method(self.method.clone())
            .uri(uri.clone());
        for (name, value) in &self.headers {
            builder = builder.header(name, value);
        }
        for (name, value) in extra {
            builder = builder.header(name, value.as_str());
        }
        match &self.payload {
            None => agent.run(builder.body(())?),
            Some(Payload::Bytes(bytes)) => agent.run(builder.body(bytes.as_slice())?),
            Some(Payload::File(path)) => {
                let unreadable = |err: io::Error| {
                    let message = format!("cannot read {}: {err}", path.display());
                    ureq::Error::Io(io::Error::new(err.kind(), message))
                };
                let file = File::open(path).map_err(unreadable)?;
                let size = file.metadata().map_err(unreadable)?.len();
                let bar = display.bar(Some(size), 0, &format!("sending {}", name(path)));
                // `take`: a file that grows meanwhile cannot overflow the announced length.
                let body = SendBody::from_owned_reader(Sending::new(file.take(size), bar));
                agent.run(builder.header(CONTENT_LENGTH, size).body(body)?)
            }
            Some(Payload::Stdin) => {
                let bar = display.bar(None, 0, "sending stdin");
                let body = SendBody::from_owned_reader(Sending::new(io::stdin(), bar));
                agent.run(builder.body(body)?)
            }
            Some(Payload::Form(form)) => {
                let (body, size) = form.open().map_err(ureq::Error::Io)?;
                let bar = display.bar(Some(size), 0, "sending the form");
                let body = SendBody::from_owned_reader(Sending::new(body, bar));
                agent.run(builder.header(CONTENT_LENGTH, size).body(body)?)
            }
        }
    }
}

/// The data of `--data` or `--json`: as given, or the content of FILE for `@FILE`, of stdin for
/// `@-`. Unlike curl, dlr sends it as it is, line breaks included.
fn read_data(text: &str) -> Result<Vec<u8>> {
    match text.strip_prefix('@') {
        Some("-") => {
            let mut data = Vec::new();
            io::stdin()
                .read_to_end(&mut data)
                .context("cannot read stdin")?;
            Ok(data)
        }
        Some(path) => fs::read(path).with_context(|| format!("cannot read {path}")),
        None => Ok(text.as_bytes().to_vec()),
    }
}

/// The `Authorization` value for `--user USER[:PASSWORD]`. Without a password, asks for it on the
/// terminal.
fn basic(user: &str) -> Result<HeaderValue> {
    let credentials = if user.contains(':') {
        user.to_owned()
    } else {
        let password =
            rpassword::prompt_password(format!("Password for {user}: ")).with_context(|| {
                format!("cannot ask for the password of {user}; give it as --user {user}:PASSWORD")
            })?;
        format!("{user}:{password}")
    };
    let mut value =
        HeaderValue::from_str(&format!("Basic {}", BASE64_STANDARD.encode(credentials)))?;
    value.set_sensitive(true);
    Ok(value)
}

/// The file name of `path`, for a progress bar.
fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// A body being sent, which moves its progress bar, and clears it once sent.
struct Sending<R> {
    inner: R,
    bar: ProgressBar,
}

impl<R> Sending<R> {
    fn new(inner: R, bar: ProgressBar) -> Self {
        Self { inner, bar }
    }
}

impl<R: Read> Read for Sending<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        if read == 0 && !buffer.is_empty() {
            self.bar.finish_and_clear();
        } else {
            self.bar.inc(read as u64);
        }
        Ok(read)
    }
}

impl<R> Drop for Sending<R> {
    fn drop(&mut self) {
        self.bar.finish_and_clear();
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    fn request(args: &[&str]) -> Request {
        let cli = Cli::try_parse_from(std::iter::once("dlr").chain(args.iter().copied())).unwrap();
        Request::from_cli(&cli).unwrap()
    }

    fn header<'r>(request: &'r Request, name: &HeaderName) -> Vec<&'r str> {
        request
            .headers
            .iter()
            .filter(|(candidate, _)| candidate == name)
            .map(|(_, value)| value.to_str().unwrap())
            .collect()
    }

    #[test]
    fn parses_headers() {
        let header = Header::parse("X-Token:  a b ").unwrap();
        assert_eq!(header.name, "x-token");
        assert_eq!(header.value, "a b");
        assert_eq!(Header::parse("X-Empty:").unwrap().value, "");
    }

    #[test]
    fn rejects_malformed_and_reserved_headers() {
        for (text, expected) in [
            ("NoColon", "is not of the form"),
            ("Bad Name: x", "not a valid header name"),
            ("X-Line: a\nb", "forbidden characters"),
            ("range: bytes=0-1", "dlr sets Range itself"),
            ("Content-Length: 3", "dlr sets Content-Length itself"),
        ] {
            let err = Header::parse(text).unwrap_err();
            assert!(err.contains(expected), "{text}: {err}");
        }
    }

    #[test]
    fn a_plain_get_is_a_download() {
        let get = request(&["u"]);
        assert!(get.is_download() && get.is_idempotent() && get.can_resend());
        assert!(request(&["-X", "get", "u"]).is_download());
        assert!(!request(&["-X", "HEAD", "u"]).is_download());
    }

    #[test]
    fn data_implies_post_and_files_put() {
        assert_eq!(*request(&["-d", "a", "u"]).method(), Method::POST);
        assert_eq!(*request(&["--json", "{}", "u"]).method(), Method::POST);
        let patch = request(&["-X", "patch", "-d", "a", "u"]);
        assert_eq!(patch.method().as_str(), "PATCH");
        assert!(!request(&["-d", "a", "u"]).is_idempotent());
        let put = request(&["-T", "-", "u"]);
        assert_eq!(*put.method(), Method::PUT);
        assert!(put.is_idempotent() && !put.can_resend());
    }

    #[test]
    fn data_values_are_joined_with_ampersands() {
        let request = request(&["-d", "a=1", "-d", "b=2", "u"]);
        assert!(matches!(&request.payload, Some(Payload::Bytes(bytes)) if bytes == b"a=1&b=2"));
        assert_eq!(
            header(&request, &CONTENT_TYPE),
            ["application/x-www-form-urlencoded"]
        );
    }

    #[test]
    fn given_headers_replace_the_defaults() {
        let request = request(&["--json", "{}", "-H", "Accept: text/plain", "u"]);
        assert_eq!(header(&request, &ACCEPT), ["text/plain"]);
        assert_eq!(header(&request, &CONTENT_TYPE), ["application/json"]);
    }

    #[test]
    fn credentials_become_authorization_headers() {
        let basic = request(&["-u", "alice:s3cret:x", "u"]);
        // `alice:s3cret:x` in base64: the password holds a colon.
        assert_eq!(
            header(&basic, &AUTHORIZATION),
            ["Basic YWxpY2U6czNjcmV0Ong="]
        );
        let bearer = request(&["--bearer", "t0k3n", "u"]);
        assert_eq!(header(&bearer, &AUTHORIZATION), ["Bearer t0k3n"]);
    }
}
