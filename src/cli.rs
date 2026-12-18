//! Command-line options.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, value_parser};
use ureq::Proxy;
use ureq::http::header::{AUTHORIZATION, CONTENT_TYPE};
use ureq::http::{HeaderValue, Method};

use crate::checksum::Sha256Digest;
use crate::multipart::Field;
use crate::request::Header;
use crate::{client, input};

/// Download files over HTTP(S), simply.
///
/// Files are saved in the current directory, under the name sent by the server or taken from the
/// URL. Redirects are followed, transient failures are retried, interrupted downloads resume where
/// they stopped, and HTTP errors make dlr fail. With several URLs, a few files download at once.
///
/// With data to send or another method than GET, dlr makes a single request and prints the answer
/// on stdout, unless --output or --dir is given.
#[derive(Debug, Parser)]
#[command(name = "dlr", version)]
pub struct Cli {
    /// URLs to download; `https://` is assumed when the scheme is missing
    #[arg(value_name = "URL", required_unless_present = "input_file")]
    pub urls: Vec<String>,

    /// Also download the URLs listed in FILE, one per line; `-` reads them from stdin
    #[arg(short, long, value_name = "FILE")]
    pub input_file: Option<PathBuf>,

    /// Save to FILE instead of the automatic name; `-` writes to stdout (single URL only)
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Save into DIR, created if needed
    #[arg(short = 'P', long = "dir", value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Download up to N files at once
    #[arg(
        short,
        long,
        value_name = "N",
        default_value_t = 4,
        value_parser = value_parser!(u32).range(1..=32)
    )]
    pub jobs: u32,

    /// Fetch each file over up to N connections, when the server accepts range requests
    #[arg(
        short = 'n',
        long,
        value_name = "N",
        default_value_t = 1,
        value_parser = value_parser!(u32).range(1..=16)
    )]
    pub connections: u32,

    /// Overwrite existing files
    #[arg(long)]
    pub force: bool,

    /// Start over instead of resuming an interrupted download
    #[arg(long)]
    pub no_resume: bool,

    /// Check the download against this SHA-256 digest, in hexadecimal (single URL only)
    #[arg(long, value_name = "HEX", value_parser = Sha256Digest::parse)]
    pub sha256: Option<Sha256Digest>,

    /// Retries after a transient failure: network error, timeout, HTTP 408, 429 or 5xx; for a POST
    /// or a PATCH, only when the server cannot have handled the request
    #[arg(long, value_name = "N", default_value_t = 3)]
    pub retries: u32,

    /// Wait before the first retry, doubled for each next one up to 60 s; `Retry-After` wins
    #[arg(long, value_name = "SECONDS", default_value = "1", value_parser = seconds)]
    pub retry_delay: Duration,

    /// Give up connecting after this time; 0 waits forever
    #[arg(long, value_name = "SECONDS", default_value = "30", value_parser = seconds)]
    pub connect_timeout: Duration,

    /// Give up when the server stays silent this long; 0 waits forever
    #[arg(long, value_name = "SECONDS", default_value = "60", value_parser = seconds)]
    pub read_timeout: Duration,

    /// Show neither progress nor notices; errors are still reported
    #[arg(short, long)]
    pub quiet: bool,

    /// Show the requests and the headers of the answers on stderr, credentials hidden
    #[arg(short, long, conflicts_with = "quiet")]
    pub verbose: bool,

    /// Add a header to every request, as `Name: value`; may be repeated
    #[arg(short = 'H', long = "header", value_name = "NAME: VALUE", value_parser = Header::parse)]
    pub headers: Vec<Header>,

    /// Log in with HTTP Basic authentication; the password is asked for when missing
    #[arg(short, long, value_name = "USER[:PASSWORD]")]
    pub user: Option<String>,

    /// Send this token in an `Authorization: Bearer` header
    #[arg(long, value_name = "TOKEN", conflicts_with = "user", value_parser = token)]
    pub bearer: Option<String>,

    /// Go through this proxy: http://, https://, socks4://, socks4a://, socks5:// or socks5h://,
    /// with an optional user:password@. By default, ALL_PROXY, HTTPS_PROXY or HTTP_PROXY, and
    /// NO_PROXY, apply
    #[arg(short = 'x', long, value_name = "URL", value_parser = proxy)]
    pub proxy: Option<String>,

    /// Trust the certificate authorities of this PEM file instead of the usual ones
    #[arg(long, value_name = "FILE")]
    pub cacert: Option<PathBuf>,

    /// Do not check the certificate of the server: anyone on the way could read or change the
    /// transfer
    #[arg(short = 'k', long, conflicts_with = "cacert")]
    pub insecure: bool,

    /// Use this HTTP method, instead of GET, or of POST and PUT when sending data
    #[arg(short = 'X', long = "request", value_name = "METHOD", value_parser = method)]
    pub method: Option<Method>,

    /// Send DATA, as a form, with POST; @FILE sends the content of FILE, @- that of stdin. Several
    /// values are joined with &
    #[arg(short, long, value_name = "DATA")]
    pub data: Vec<String>,

    /// Send DATA as JSON, with POST; @FILE and @- as for --data
    #[arg(long, value_name = "DATA", conflicts_with = "data")]
    pub json: Option<String>,

    /// Send FILE, with PUT; - sends stdin
    #[arg(short = 'T', long, value_name = "FILE", conflicts_with_all = ["data", "json"])]
    pub upload_file: Option<PathBuf>,

    /// Send a field of a multipart form, with POST: name=value, or name=@FILE for a file, followed
    /// by ;type=MIME or ;filename=NAME if needed; may be repeated
    #[arg(
        short = 'F',
        long,
        value_name = "NAME=VALUE",
        value_parser = Field::parse,
        conflicts_with_all = ["data", "json", "upload_file"]
    )]
    pub form: Vec<Field>,
}

impl Cli {
    /// The URLs to download: those of the command line, then those of `--input-file`.
    pub fn all_urls(&self) -> anyhow::Result<Vec<String>> {
        let mut urls = self.urls.clone();
        if let Some(path) = &self.input_file {
            urls.extend(input::read(path)?);
        }
        Ok(urls)
    }

    /// Checks the constraints that the parser cannot express, against all the URLs.
    pub fn validate(&self, urls: &[String]) -> Result<(), clap::Error> {
        let error = |kind, message: &str| Self::command().error(kind, message);
        let conflict = |message: &str| error(ErrorKind::ArgumentConflict, message);
        if urls.is_empty() {
            return Err(error(ErrorKind::TooFewValues, "no URL to download"));
        }
        let request = self.request_option();
        if urls.len() > 1 {
            let single_url = [
                (self.output.is_some(), "--output"),
                (self.sha256.is_some(), "--sha256"),
                (request.is_some(), request.unwrap_or_default()),
            ];
            if let Some((_, option)) = single_url.iter().find(|(used, _)| *used) {
                return Err(conflict(&format!("{option} accepts a single URL")));
            }
        }
        if self.connections > 1 {
            if self.output.as_deref() == Some(Path::new("-")) {
                return Err(conflict(
                    "--connections needs a file: several connections cannot write to stdout",
                ));
            }
            if let Some(option) = request {
                return Err(conflict(&format!(
                    "--connections only applies to downloads, not to requests with {option}"
                )));
            }
        }
        let given = |name| self.headers.iter().any(|header| header.name == name);
        if given(AUTHORIZATION) && (self.user.is_some() || self.bearer.is_some()) {
            return Err(conflict(
                "--header Authorization cannot be combined with --user or --bearer",
            ));
        }
        if !self.form.is_empty() && given(CONTENT_TYPE) {
            return Err(conflict(
                "--form sets Content-Type itself, to tell the boundary between fields",
            ));
        }
        if self.stdin_readers() > 1 {
            return Err(conflict(
                "stdin can be read only once: by --input-file -, --data @-, --json @- or \
                 --upload-file -",
            ));
        }
        Ok(())
    }

    /// The option that makes dlr send a request rather than download a file, if any.
    fn request_option(&self) -> Option<&'static str> {
        if !self.data.is_empty() {
            Some("--data")
        } else if self.json.is_some() {
            Some("--json")
        } else if self.upload_file.is_some() {
            Some("--upload-file")
        } else if !self.form.is_empty() {
            Some("--form")
        } else if self
            .method
            .as_ref()
            .is_some_and(|method| *method != Method::GET)
        {
            Some("--request")
        } else {
            None
        }
    }

    /// How many options read stdin.
    fn stdin_readers(&self) -> usize {
        let list = self.input_file.as_deref() == Some(Path::new("-"));
        let data = self.data.iter().chain(&self.json);
        let data = data.filter(|data| data.as_str() == "@-").count();
        let upload = self.upload_file.as_deref() == Some(Path::new("-"));
        usize::from(list) + data + usize::from(upload)
    }
}

/// Parses an HTTP method, in capitals: `delete` is `DELETE`.
fn method(text: &str) -> Result<Method, String> {
    let method = text.trim().to_ascii_uppercase();
    Method::from_bytes(method.as_bytes()).map_err(|_| format!("`{text}` is not an HTTP method"))
}

/// Checks a token for `--bearer`.
fn token(text: &str) -> Result<String, String> {
    match HeaderValue::from_str(&format!("Bearer {text}")) {
        Ok(_) => Ok(text.to_owned()),
        Err(_) => Err("the token holds forbidden characters".to_owned()),
    }
}

/// Checks the URL of `--proxy`.
fn proxy(text: &str) -> Result<String, String> {
    match Proxy::new(&client::proxy_url(text)) {
        Ok(_) => Ok(text.to_owned()),
        Err(err) => Err(format!("invalid proxy: {err}")),
    }
}

/// Parses a duration in seconds, possibly fractional: `30`, `0.5`.
fn seconds(text: &str) -> Result<Duration, String> {
    let value: f64 = text
        .trim()
        .parse()
        .map_err(|_| format!("`{text}` is not a number of seconds"))?;
    Duration::try_from_secs_f64(value).map_err(|_| format!("`{text}` is not a valid duration"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_accepts_whole_and_fractional_values() {
        assert_eq!(seconds("30"), Ok(Duration::from_secs(30)));
        assert_eq!(seconds("0.25"), Ok(Duration::from_millis(250)));
        assert_eq!(seconds("0"), Ok(Duration::ZERO));
    }

    #[test]
    fn seconds_rejects_negative_and_garbage() {
        assert!(seconds("-1").is_err());
        assert!(seconds("ten").is_err());
        assert!(seconds("NaN").is_err());
    }

    #[test]
    fn options_are_consistent() {
        Cli::command().debug_assert();
    }
}
