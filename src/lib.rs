//! dlr: a command-line downloader, simpler than curl, written in 100% Rust.

mod checksum;
mod cli;
mod client;
mod download;
mod filename;
mod input;
mod interrupt;
mod jobs;
mod multipart;
mod progress;
mod redact;
mod request;
mod retry;
mod tls;
mod verbose;

use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow};

pub use cli::Cli;
use progress::Display;
use request::Request;

/// Downloads `urls`, up to `--jobs` files at once, or sends them the request of the command line.
///
/// With several URLs, each failure is reported on stderr as it happens and the others are still
/// attempted; the returned error then only counts the failures. After Ctrl+C, this never returns:
/// the handler saves the downloads in progress, then ends the process.
pub fn run(cli: &Cli, urls: &[String]) -> Result<()> {
    let display = Display::new(cli.quiet);
    // Before Ctrl+C is handled: until the downloads start, there is nothing to save, and its
    // usual effect ends a password prompt at once.
    let request = Request::from_cli(cli)?;
    let agent = client::agent(cli, &display)?;
    interrupt::install(display.clone());
    let options = download::Options::new(cli, request, display.clone());
    let result = if let [url] = urls {
        download::download(&agent, url, &options).with_context(|| redact::url(url))
    } else {
        let failed = AtomicUsize::new(0);
        jobs::for_each(urls, cli.jobs as usize, |url| {
            if let Err(err) = download::download(&agent, url, &options) {
                display.print(&format!("dlr: {}: {err:#}", redact::url(url)));
                failed.fetch_add(1, Ordering::Relaxed);
            }
        });
        match failed.into_inner() {
            0 => Ok(()),
            failed => Err(anyhow!("{failed} of {} downloads failed", urls.len())),
        }
    };
    if interrupt::requested() {
        interrupt::wait();
    }
    result
}
