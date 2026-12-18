//! Command-line options.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, value_parser};

use crate::checksum::Sha256Digest;
use crate::input;

/// Download files over HTTP(S), simply.
///
/// Files are saved in the current directory, under the name sent by the server or taken from the
/// URL. Redirects are followed, transient failures are retried, interrupted downloads resume where
/// they stopped, and HTTP errors make dlr fail. With several URLs, a few files download at once.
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

    /// Retries after a transient failure: network error, timeout, HTTP 408, 429 or 5xx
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
        if urls.is_empty() {
            return Err(error(ErrorKind::TooFewValues, "no URL to download"));
        }
        if urls.len() > 1 {
            let single_url = [
                (self.output.is_some(), "--output"),
                (self.sha256.is_some(), "--sha256"),
            ];
            if let Some((_, option)) = single_url.iter().find(|(used, _)| *used) {
                let message = format!("{option} accepts a single URL");
                return Err(error(ErrorKind::ArgumentConflict, &message));
            }
        }
        if self.connections > 1 && self.output.as_deref() == Some(Path::new("-")) {
            let message = "--connections needs a file: several connections cannot write to stdout";
            return Err(error(ErrorKind::ArgumentConflict, message));
        }
        Ok(())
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
