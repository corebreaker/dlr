//! Download of one URL, into a file or onto stdout.
//!
//! A download is a series of attempts. Transient failures (network errors, timeouts, HTTP 408,
//! 429 and 5xx) are retried after a growing delay; the count of retries starts over whenever the
//! download gets further than ever. When the server gives a validator, a strong ETag or a
//! modification date, an interrupted transfer resumes with a `Range` request guarded by
//! `If-Range`: within a run, or in a later run thanks to the control file kept next to the
//! `.part` file. With `--connections`, a large file is fetched over several connections at once
//! (see [`segments`]).

mod part;
mod ranges;
mod resume;
mod segments;
mod sink;

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use indicatif::HumanBytes;
use ureq::http::header::{ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_RANGE, IF_RANGE, RANGE};
use ureq::http::{HeaderMap, Response, StatusCode, Uri};
use ureq::{Agent, Body, ResponseExt};

use self::ranges::RangeSet;
use self::resume::{ContentRange, Progress, Resource, Validator};
use self::segments::{Outcome, Segmented, Settings};
use self::sink::Sink;
use crate::checksum::Sha256Digest;
use crate::cli::Cli;
use crate::progress::{self, Display};
use crate::{filename, interrupt, retry, tls};

/// Size of the copy buffer: large enough for fast links, small enough to stay cheap.
const BUFFER_SIZE: usize = 128 * 1024;

/// New requests allowed in a row without waiting, to resume or to start over: a safety net
/// against a server whose answers keep changing.
const MAX_IMMEDIATE: u32 = 3;

/// What a download needs from the command line.
pub struct Options {
    output: Option<PathBuf>,
    dir: Option<PathBuf>,
    force: bool,
    resume: bool,
    sha256: Option<Sha256Digest>,
    retries: u32,
    retry_delay: Duration,
    connections: u32,
    display: Display,
}

impl Options {
    pub fn new(cli: &Cli, display: Display) -> Self {
        Self {
            output: cli.output.clone(),
            dir: cli.dir.clone(),
            force: cli.force,
            resume: !cli.no_resume,
            sha256: cli.sha256,
            retries: cli.retries,
            retry_delay: cli.retry_delay,
            connections: cli.connections,
            display,
        }
    }
}

/// Downloads `url`, retrying transient failures. HTTP error statuses, incomplete transfers and
/// digest mismatches are errors.
pub fn download(agent: &Agent, url: &str, options: &Options) -> Result<()> {
    let mut transfer = Transfer::new(parse_url(url)?, options);
    let mut retries = 0;
    let mut immediate = 0;
    // The most bytes held so far: getting further starts the count of retries over.
    let mut furthest = 0;
    loop {
        if interrupt::requested() {
            interrupt::wait();
        }
        match transfer.attempt(agent) {
            Ok(Step::Done) => return Ok(()),
            Ok(Step::Again) if immediate < MAX_IMMEDIATE => immediate += 1,
            Ok(Step::Again) => {
                return Err(transfer.abandon(anyhow!("the server keeps changing its answers")));
            }
            Err(Failure::Transient { error, wait }) => {
                if transfer.held() > furthest {
                    furthest = transfer.held();
                    retries = 0;
                }
                if retries >= options.retries {
                    return Err(transfer.abandon(error));
                }
                let delay = retry::delay(options.retry_delay, retries, wait);
                retries += 1;
                immediate = 0;
                let delay_text = progress::duration(delay);
                let total = options.retries;
                transfer.notify(&format!(
                    "{error:#}; retrying in {delay_text} ({retries} of {total})"
                ));
                thread::sleep(delay);
            }
            Err(Failure::Permanent(error)) => return Err(transfer.abandon(error)),
        }
    }
}

/// What an attempt achieved.
enum Step {
    Done,
    /// Another request is needed at once, without counting as a retry.
    Again,
}

/// How the first successful answer opened the output.
enum Start {
    Fresh,
    /// A partial file from an earlier run matches: request the rest.
    Resume,
    /// A partial file from an earlier run is already complete.
    Complete,
    /// Several connections, to `path`, of which `done` is already there.
    Segmented {
        path: PathBuf,
        done: RangeSet,
    },
}

/// Why an attempt failed.
enum Failure {
    /// May succeed if tried again, after `wait` when the server asked for one.
    Transient {
        error: anyhow::Error,
        wait: Option<Duration>,
    },
    Permanent(anyhow::Error),
}

impl Failure {
    fn transient(error: anyhow::Error) -> Self {
        Self::Transient { error, wait: None }
    }

    /// A request that got no answer.
    fn request(err: ureq::Error) -> Self {
        if let Some(tls) = tls::find(&err) {
            return Self::Permanent(anyhow!("TLS: {}", tls::explain(tls)));
        }
        if retry::is_transient(&err) {
            Self::transient(err.into())
        } else {
            Self::Permanent(err.into())
        }
    }

    /// A failure while reading the body of an answer.
    fn body(err: io::Error) -> Self {
        if let Some(tls) = tls::find_in_io(&err) {
            return Self::Permanent(anyhow!("TLS: {}", tls::explain(tls)));
        }
        let transient = retry::is_transient_io(&err);
        let error = anyhow::Error::new(err).context("transfer interrupted");
        if transient {
            Self::transient(error)
        } else {
            Self::Permanent(error)
        }
    }

    /// An answer with an error status.
    fn status(status: StatusCode, headers: &HeaderMap) -> Self {
        let error = anyhow!("server answered HTTP {}", describe(status));
        if retry::is_transient_status(status) {
            let wait = retry::retry_after(headers);
            Self::Transient { error, wait }
        } else {
            Self::Permanent(error)
        }
    }
}

/// The state of one download across its attempts.
struct Transfer<'a> {
    uri: Uri,
    options: &'a Options,
    started: Instant,
    /// The name of the download in notices: the URL, then the file name once known.
    label: String,
    /// Where the bytes go over one connection, opened by the first successful answer.
    sink: Option<Sink>,
    /// Validator and size of the resource the output receives.
    validator: Option<Validator>,
    total: Option<u64>,
    /// Whether several connections may still be used: not after they failed to fit the server.
    may_split: bool,
}

impl<'a> Transfer<'a> {
    fn new(uri: Uri, options: &'a Options) -> Self {
        Self {
            label: uri.to_string(),
            uri,
            options,
            started: Instant::now(),
            sink: None,
            validator: None,
            total: None,
            may_split: true,
        }
    }

    fn attempt(&mut self, agent: &Agent) -> Result<Step, Failure> {
        let resume_at = self.resume_point();
        let mut request = agent.get(self.uri.clone());
        if let (Some(at), Some(validator)) = (resume_at, &self.validator) {
            request = request
                .header(RANGE, format!("bytes={at}-"))
                .header(IF_RANGE, validator.value());
        }
        let mut response = request.call().map_err(Failure::request)?;
        let skip = match response.status() {
            StatusCode::PARTIAL_CONTENT => {
                let Some(at) = resume_at else {
                    return Err(Failure::Permanent(anyhow!(
                        "the server sent part of the file when asked for all of it"
                    )));
                };
                let range = content_range(response.headers());
                let Some(range) = range.filter(|range| self.continues(range, at)) else {
                    return self.restart("the server sent an unexpected range");
                };
                if self.total.is_none() && range.total.is_some() {
                    self.total = range.total;
                    self.sink_mut().set_total(range.total);
                }
                0
            }
            StatusCode::RANGE_NOT_SATISFIABLE if resume_at.is_some() => {
                return self.unsatisfiable(&response);
            }
            status if status.is_success() => {
                if self.sink.is_some() {
                    self.restart_or_skip(&response)?
                } else {
                    match self.start(&response)? {
                        Start::Fresh => 0,
                        Start::Resume => return Ok(Step::Again),
                        Start::Complete => return self.finish().map(|()| Step::Done),
                        Start::Segmented { path, done } => {
                            return self.segmented(agent, &path, done, response);
                        }
                    }
                }
            }
            status => return Err(Failure::status(status, response.headers())),
        };
        self.receive(&mut response.body_mut().as_reader(), skip)?;
        self.finish()?;
        Ok(Step::Done)
    }

    /// Where a resumed request starts: after the bytes the sink holds, when a validator can
    /// guard the request.
    fn resume_point(&self) -> Option<u64> {
        let written = self.sink.as_ref()?.written();
        (written > 0 && self.validator.is_some()).then_some(written)
    }

    /// Bytes held so far.
    fn held(&self) -> u64 {
        self.sink.as_ref().map_or(0, Sink::written)
    }

    /// Opens the output on the first successful answer, resuming an earlier run when the
    /// partial file it left still matches the resource.
    fn start(&mut self, response: &Response<Body>) -> Result<Start, Failure> {
        self.validator = Validator::of(response.headers());
        self.total = response.body().content_length();
        let options = self.options;
        let hash = options.sha256.is_some();
        let display = &options.display;
        let path = match destination(options, response) {
            Destination::Stdout => {
                self.label = "stdout".to_owned();
                self.sink = Some(Sink::stdout(self.total, hash, display));
                return Ok(Start::Fresh);
            }
            Destination::File(path) => path,
        };
        prepare(&path, options.force).map_err(Failure::Permanent)?;
        self.label = label(&path);
        let resource = self.resource();
        let previous = options
            .resume
            .then(|| resume::previous(&path, &resource))
            .flatten();
        let length = match previous {
            Some(Progress::Segmented(done)) if self.may_split => {
                return Ok(Start::Segmented { path, done });
            }
            Some(Progress::Sequential(length)) => length,
            _ if self.split(response.headers()) => {
                let done = RangeSet::default();
                return Ok(Start::Segmented { path, done });
            }
            _ => {
                let sink = Sink::create(&path, &resource, hash, display);
                self.sink = Some(sink.map_err(Failure::Permanent)?);
                return Ok(Start::Fresh);
            }
        };
        let sink = Sink::reopen(&path, length, self.total, hash, display);
        self.sink = Some(sink.map_err(Failure::Permanent)?);
        if self.total == Some(length) {
            return Ok(Start::Complete);
        }
        self.notify(&format!("resuming after {}", HumanBytes(length)));
        Ok(Start::Resume)
    }

    /// Whether to fetch the file over several connections, as asked; tells why not when the
    /// server is the reason.
    fn split(&self, headers: &HeaderMap) -> bool {
        if self.options.connections < 2 || !self.may_split {
            return false;
        }
        if self.total.is_some_and(|size| size <= segments::MIN_SIZE) {
            return false;
        }
        let obstacle = if !accepts_ranges(headers) {
            "the server does not accept range requests"
        } else if self.total.is_none() {
            "the server does not tell the size of the file"
        } else if self.validator.is_none() {
            "the server sends neither ETag nor Last-Modified"
        } else {
            return true;
        };
        self.notify(&format!("{obstacle}: using one connection"));
        false
    }

    /// Fetches the file over several connections; `response`, the answer to the first request,
    /// serves the start of the file.
    fn segmented(
        &mut self,
        agent: &Agent,
        path: &Path,
        done: RangeSet,
        response: Response<Body>,
    ) -> Result<Step, Failure> {
        let options = self.options;
        let resumed = done.covered();
        let output = Segmented::open(path, self.resource(), done, &self.label, &options.display)
            .map_err(Failure::Permanent)?;
        if resumed > 0 && self.total != Some(resumed) {
            let resumed = HumanBytes(resumed);
            self.notify(&format!("resuming with {resumed} already downloaded"));
        }
        let settings = Settings {
            agent,
            uri: &self.uri,
            connections: options.connections,
            retries: options.retries,
            retry_delay: options.retry_delay,
            display: &options.display,
            label: &self.label,
        };
        match output.run(&settings, response) {
            Outcome::Done => output
                .finish(options.sha256.as_ref(), self.started.elapsed())
                .map(|()| Step::Done)
                .map_err(Failure::Permanent),
            Outcome::Restart(reason) => {
                output.discard();
                self.may_split = false;
                self.notify(&format!(
                    "{reason}: restarting from the beginning with one connection"
                ));
                Ok(Step::Again)
            }
            Outcome::Failed(error) => Err(Failure::Permanent(kept(error, output.abandon()))),
        }
    }

    /// Whether the range of a 206 answer continues the resource exactly where the sink stopped.
    fn continues(&self, range: &ContentRange, at: u64) -> bool {
        let same_size = match (self.total, range.total) {
            (Some(known), Some(announced)) => known == announced,
            _ => true,
        };
        range.start == Some(at) && same_size
    }

    /// A 416 answer to a resumed request: the partial file is either complete already, or does
    /// not fit the resource, and the download starts over.
    fn unsatisfiable(&mut self, response: &Response<Body>) -> Result<Step, Failure> {
        let size = content_range(response.headers()).and_then(|range| range.total);
        let written = self.sink_mut().written();
        if size == Some(written) && self.total.is_none_or(|total| total == written) {
            self.total = size;
            self.finish()?;
            return Ok(Step::Done);
        }
        self.restart("the partial download does not match the file on the server")
    }

    /// A complete answer while the sink is open. If the sink holds the start of the same
    /// resource, the server ignored the range: skip what is there. Otherwise start over.
    fn restart_or_skip(&mut self, response: &Response<Body>) -> Result<u64, Failure> {
        let validator = Validator::of(response.headers());
        let written = self.sink_mut().written();
        if written > 0 && validator.is_some() && validator == self.validator {
            let size = HumanBytes(written);
            self.notify(&format!(
                "the server cannot resume: skipping the {size} already there"
            ));
            return Ok(written);
        }
        self.validator = validator;
        self.total = response.body().content_length();
        self.start_over("the file may have changed on the server")?;
        Ok(0)
    }

    /// Starts over, then asks for the resource again.
    fn restart(&mut self, reason: &str) -> Result<Step, Failure> {
        self.start_over(reason)?;
        Ok(Step::Again)
    }

    /// Empties the sink to receive the resource from its start; `reason` tells why, when bytes
    /// are lost.
    fn start_over(&mut self, reason: &str) -> Result<(), Failure> {
        let resource = self.resource();
        let sink = self.sink_mut();
        let (written, stdout) = (sink.written(), sink.is_stdout());
        if written > 0 {
            if stdout {
                return Err(Failure::Permanent(anyhow!(
                    "cannot restart the output to stdout: {reason}"
                )));
            }
            self.notify(&format!("{reason}: restarting from the beginning"));
        }
        self.sink_mut()
            .restart(&resource)
            .map_err(Failure::Permanent)
    }

    /// Streams the body into the sink, after skipping `skip` bytes the sink already holds.
    fn receive(&mut self, body: &mut impl Read, skip: u64) -> Result<(), Failure> {
        if skip > 0 {
            let skipped =
                io::copy(&mut body.by_ref().take(skip), &mut io::sink()).map_err(Failure::body)?;
            if skipped < skip {
                return Err(Failure::transient(anyhow!("transfer interrupted")));
            }
        }
        let sink = self.sink_mut();
        let mut buffer = vec![0; BUFFER_SIZE];
        loop {
            let read = match body.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(read) => read,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(Failure::body(err)),
            };
            sink.write(&buffer[..read]).map_err(Failure::Permanent)?;
        }
    }

    /// Completes the download once the sink holds every byte.
    fn finish(&mut self) -> Result<(), Failure> {
        let written = self.sink_mut().written();
        if let Some(total) = self.total.filter(|&total| total != written) {
            return Err(Failure::transient(anyhow!(
                "transfer interrupted: received {written} of {total} bytes"
            )));
        }
        let sink = self.sink.take().expect("the sink is open");
        let expected = self.options.sha256.as_ref();
        sink.finish(expected, self.started.elapsed())
            .map_err(Failure::Permanent)
    }

    /// Gives up after `error`, keeping a partial file that a later run can resume.
    fn abandon(&mut self, error: anyhow::Error) -> anyhow::Error {
        kept(error, self.sink.take().and_then(Sink::abandon))
    }

    /// Prints a notice above the progress bars, unless quiet.
    fn notify(&self, message: &str) {
        let label = &self.label;
        self.options
            .display
            .notice(&format!("dlr: {label}: {message}"));
    }

    /// The resource being received, as the control file records it.
    fn resource(&self) -> Resource {
        Resource {
            url: self.uri.to_string(),
            validator: self.validator.clone(),
            size: self.total,
        }
    }

    fn sink_mut(&mut self) -> &mut Sink {
        self.sink.as_mut().expect("the sink is open")
    }
}

/// `error`, telling where the partial download was kept, if it was.
fn kept(error: anyhow::Error, part: Option<PathBuf>) -> anyhow::Error {
    match part {
        Some(part) => anyhow!(
            "{error:#}; partial download kept in {}, run the same command again to resume",
            part.display()
        ),
        None => error,
    }
}

fn content_range(headers: &HeaderMap) -> Option<ContentRange> {
    ContentRange::parse(headers.get(CONTENT_RANGE)?.to_str().ok()?)
}

/// Whether the server announces that it accepts byte ranges.
fn accepts_ranges(headers: &HeaderMap) -> bool {
    headers
        .get_all(ACCEPT_RANGES)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|unit| unit.trim().eq_ignore_ascii_case("bytes"))
}

/// The name shown for a download to `path`.
fn label(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Parses `raw` as an http or https URL; `https://` is assumed when the scheme is missing.
fn parse_url(raw: &str) -> Result<Uri> {
    let raw = raw.trim();
    let text = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    let uri: Uri = text
        .parse()
        .with_context(|| format!("invalid URL `{raw}`"))?;
    match uri.scheme_str() {
        Some("http" | "https") => Ok(uri),
        Some(other) => bail!("unsupported scheme `{other}`: only http and https are supported"),
        None => bail!("invalid URL `{raw}`"),
    }
}

/// `404 Not Found`, or only the code when it has no standard reason.
fn describe(status: StatusCode) -> String {
    match status.canonical_reason() {
        Some(reason) => format!("{} {reason}", status.as_u16()),
        None => status.as_u16().to_string(),
    }
}

/// Where the body of the answer goes.
enum Destination {
    Stdout,
    File(PathBuf),
}

/// Chooses the destination: `--output`, else a name derived from the answer.
///
/// `--dir` applies in both cases; an absolute `--output` ignores it.
fn destination(options: &Options, response: &Response<Body>) -> Destination {
    let path = match &options.output {
        Some(path) if path.as_os_str() == "-" => return Destination::Stdout,
        Some(path) => path.clone(),
        None => {
            // Some servers send raw UTF-8 in this header: decode it rather than reject it.
            let disposition = response
                .headers()
                .get(CONTENT_DISPOSITION)
                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
            let url_path = response.get_uri().path();
            PathBuf::from(filename::from_response(disposition.as_deref(), url_path))
        }
    };
    Destination::File(match &options.dir {
        Some(dir) => dir.join(path),
        None => path,
    })
}

/// Checks that `path` can receive the download, and creates its directory.
fn prepare(path: &Path, force: bool) -> Result<()> {
    if path.is_dir() {
        bail!("{} is a directory", path.display());
    }
    if path.exists() && !force {
        bail!(
            "{} already exists; use --force to overwrite it",
            path.display()
        );
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ureq::http::HeaderValue;

    use super::*;

    #[test]
    fn parse_url_assumes_https() {
        let uri = parse_url("example.com/a.txt").unwrap();
        assert_eq!(uri.to_string(), "https://example.com/a.txt");
        assert_eq!(
            parse_url(" http://example.com/ ").unwrap().scheme_str(),
            Some("http")
        );
    }

    #[test]
    fn parse_url_rejects_other_schemes_and_garbage() {
        assert!(parse_url("ftp://example.com/file").is_err());
        assert!(parse_url("https://exa mple.com/").is_err());
    }

    #[test]
    fn describe_status() {
        assert_eq!(describe(StatusCode::NOT_FOUND), "404 Not Found");
        assert_eq!(describe(StatusCode::from_u16(599).unwrap()), "599");
    }

    #[test]
    fn accept_ranges_lists_units() {
        let headers = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT_RANGES, HeaderValue::from_str(value).unwrap());
            headers
        };
        assert!(accepts_ranges(&headers("bytes")));
        assert!(accepts_ranges(&headers("pages, Bytes")));
        assert!(!accepts_ranges(&headers("none")));
        assert!(!accepts_ranges(&HeaderMap::new()));
    }
}
