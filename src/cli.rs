//! Command-line options.

use std::path::PathBuf;

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};

/// Download files over HTTP(S), simply.
///
/// Files are saved in the current directory, under the name sent by the server or taken from the
/// URL. Redirects are followed, and HTTP errors make dlr fail.
#[derive(Debug, Parser)]
#[command(name = "dlr", version)]
pub struct Cli {
    /// URLs to download; `https://` is assumed when the scheme is missing
    #[arg(required = true, value_name = "URL")]
    pub urls: Vec<String>,

    /// Save to FILE instead of the automatic name; `-` writes to stdout (single URL only)
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Save into DIR, created if needed
    #[arg(short = 'P', long = "dir", value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Overwrite existing files
    #[arg(long)]
    pub force: bool,

    /// Show neither progress nor summary; errors are still reported
    #[arg(short, long)]
    pub quiet: bool,
}

impl Cli {
    /// Checks the constraints between options that the parser cannot express.
    pub fn validate(&self) -> Result<(), clap::Error> {
        if self.output.is_some() && self.urls.len() > 1 {
            return Err(
                Self::command().error(ErrorKind::ArgumentConflict, "--output accepts a single URL")
            );
        }
        Ok(())
    }
}
