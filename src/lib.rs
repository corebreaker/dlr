//! dlr: a command-line downloader, simpler than curl, written in 100% Rust.

mod checksum;
mod cli;
mod client;
mod download;
mod filename;
mod input;
mod interrupt;
mod jobs;
mod progress;
mod retry;
mod tls;

use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow};

pub use cli::Cli;
use progress::Display;

/// Downloads `urls`, up to `--jobs` files at once.
///
/// With several URLs, each failure is reported on stderr as it happens and the others are still
/// attempted; the returned error then only counts the failures. After Ctrl+C, this never returns:
/// the handler saves the downloads in progress, then ends the process.
pub fn run(cli: &Cli, urls: &[String]) -> Result<()> {
    let display = Display::new(cli.quiet);
    interrupt::install(display.clone());
    let agent = client::agent(cli.connect_timeout, cli.read_timeout);
    let options = download::Options::new(cli, display.clone());
    let result = if let [url] = urls {
        download::download(&agent, url, &options).with_context(|| url.clone())
    } else {
        let failed = AtomicUsize::new(0);
        jobs::for_each(urls, cli.jobs as usize, |url| {
            if let Err(err) = download::download(&agent, url, &options) {
                display.print(&format!("dlr: {url}: {err:#}"));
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
