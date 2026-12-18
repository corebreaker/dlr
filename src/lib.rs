//! dlr: a command-line downloader, simpler than curl, written in 100% Rust.

mod checksum;
mod cli;
mod client;
mod download;
mod filename;
mod progress;
mod retry;
mod tls;

use anyhow::{Context, Result, bail};

pub use cli::Cli;

/// Downloads the URLs of the command line, one after the other.
///
/// With several URLs, each failure is reported on stderr as it happens and the others are still
/// attempted; the returned error then only counts the failures.
pub fn run(cli: &Cli) -> Result<()> {
    let agent = client::agent(cli.connect_timeout, cli.read_timeout);
    let options = download::Options::from(cli);
    if let [url] = cli.urls.as_slice() {
        return download::download(&agent, url, &options).with_context(|| url.clone());
    }
    let mut failed = 0;
    for url in &cli.urls {
        if let Err(err) = download::download(&agent, url, &options) {
            eprintln!("dlr: {url}: {err:#}");
            failed += 1;
        }
    }
    if failed > 0 {
        bail!("{failed} of {} downloads failed", cli.urls.len());
    }
    Ok(())
}
