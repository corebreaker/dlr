//! Download of one URL, into a file or onto stdout.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use indicatif::ProgressBar;
use ureq::http::header::CONTENT_DISPOSITION;
use ureq::http::{Response, StatusCode, Uri};
use ureq::{Agent, Body, ResponseExt};

use crate::cli::Cli;
use crate::{filename, progress};

/// Size of the copy buffer: large enough for fast links, small enough to stay cheap.
const BUFFER_SIZE: usize = 128 * 1024;

/// What a download needs from the command line.
pub struct Options {
    output: Option<PathBuf>,
    dir: Option<PathBuf>,
    force: bool,
    quiet: bool,
}

impl From<&Cli> for Options {
    fn from(cli: &Cli) -> Self {
        Self {
            output: cli.output.clone(),
            dir: cli.dir.clone(),
            force: cli.force,
            quiet: cli.quiet,
        }
    }
}

/// Where the body of the response goes.
enum Destination {
    Stdout,
    File(PathBuf),
}

/// Downloads `url`. HTTP error statuses and incomplete transfers are errors.
pub fn download(agent: &Agent, url: &str, options: &Options) -> Result<()> {
    let uri = parse_url(url)?;
    let started = Instant::now();
    let mut response = agent.get(uri).call()?;
    let status = response.status();
    if !status.is_success() {
        bail!("server answered HTTP {}", describe(status));
    }
    let destination = destination(options, &response);
    let total = response.body().content_length();
    let mut body = response.body_mut().as_reader();
    match destination {
        Destination::Stdout => {
            let bar = progress::start(total, "stdout", options.quiet);
            let copied = copy(&mut body, &mut io::stdout().lock(), &bar, "stdout")?;
            bar.finish_and_clear();
            check_complete(copied, total)?;
            progress::summary("stdout", copied, started.elapsed(), options.quiet);
        }
        Destination::File(path) => {
            prepare(&path, options.force)?;
            let label = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy();
            let bar = progress::start(total, &label, options.quiet);
            let copied = save(&mut body, &path, total, &bar)?;
            bar.finish_and_clear();
            let elapsed = started.elapsed();
            progress::summary(&path.display().to_string(), copied, elapsed, options.quiet);
        }
    }
    Ok(())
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

/// Chooses the destination: `--output`, else a name derived from the response.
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
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    Ok(())
}

/// Streams the body into `<path>.part`, renamed to `path` once complete: `path` never holds a
/// partial file. The `.part` file is removed on failure.
fn save(body: &mut impl Read, path: &Path, total: Option<u64>, bar: &ProgressBar) -> Result<u64> {
    let part = part_path(path);
    let result = write_part(body, &part, total, bar).and_then(|copied| {
        fs::rename(&part, path)
            .with_context(|| format!("cannot rename {} to {}", part.display(), path.display()))?;
        Ok(copied)
    });
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

fn write_part(
    body: &mut impl Read,
    part: &Path,
    total: Option<u64>,
    bar: &ProgressBar,
) -> Result<u64> {
    let mut file =
        File::create(part).with_context(|| format!("cannot create {}", part.display()))?;
    let copied = copy(body, &mut file, bar, &part.display().to_string())?;
    check_complete(copied, total)?;
    file.sync_all()
        .with_context(|| format!("cannot write {}", part.display()))?;
    Ok(copied)
}

/// Copies `body` into `out` and returns the byte count; errors tell which side failed.
fn copy(
    body: &mut impl Read,
    out: &mut impl Write,
    bar: &ProgressBar,
    target: &str,
) -> Result<u64> {
    let mut buffer = vec![0; BUFFER_SIZE];
    let mut copied = 0;
    loop {
        let read = match body.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).context("transfer interrupted"),
        };
        out.write_all(&buffer[..read])
            .with_context(|| format!("cannot write {target}"))?;
        copied += read as u64;
        bar.inc(read as u64);
    }
    out.flush()
        .with_context(|| format!("cannot write {target}"))?;
    Ok(copied)
}

/// Fails when the server announced more bytes than it sent.
fn check_complete(copied: u64, total: Option<u64>) -> Result<()> {
    match total {
        Some(total) if copied != total => {
            bail!("transfer interrupted: received {copied} of {total} bytes")
        }
        _ => Ok(()),
    }
}

/// `<path>.part`, next to the final file.
fn part_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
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
    fn check_complete_compares_with_announced_size() {
        assert!(check_complete(10, Some(10)).is_ok());
        assert!(check_complete(10, None).is_ok());
        assert!(check_complete(9, Some(10)).is_err());
    }

    #[test]
    fn part_file_sits_next_to_the_target() {
        assert_eq!(
            part_path(Path::new("dir/a.iso")),
            PathBuf::from("dir/a.iso.part")
        );
    }
}
