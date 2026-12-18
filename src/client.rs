//! The HTTP agent shared by all downloads.

use std::time::Duration;

use anyhow::{Context, Result};
use ureq::config::RedirectAuthHeaders;
use ureq::{Agent, Proxy};

use crate::cli::Cli;
use crate::progress::Display;
use crate::tls::{self, Trust};
use crate::verbose;

/// Maximum number of redirects followed for one download.
const MAX_REDIRECTS: u32 = 10;

/// The `User-Agent` header, unless `--header` gives another one.
pub const USER_AGENT: &str = concat!("dlr/", env!("CARGO_PKG_VERSION"));

/// Builds the agent from the command line: timeouts, certificates, proxy and `--verbose`.
pub fn agent(cli: &Cli, display: &Display) -> Result<Agent> {
    let trust = if cli.insecure {
        display.notice("dlr: warning: --insecure: the certificates of servers are not checked");
        Trust::Anyone
    } else if let Some(path) = &cli.cacert {
        Trust::Authorities(tls::authorities(path)?)
    } else {
        Trust::Mozilla
    };
    let mut config = Agent::config_builder()
        .tls_config(tls::config(trust))
        // The caller checks the status, to report it with its reason and to retry when useful.
        .http_status_as_error(false)
        .max_redirects(MAX_REDIRECTS)
        // Credentials follow a redirect to the same host, from http to https too, but never to
        // another host, nor from https to http.
        .redirect_auth_headers(RedirectAuthHeaders::SameHost)
        .user_agent(USER_AGENT)
        // A zero timeout means no timeout.
        .timeout_connect(nonzero(cli.connect_timeout))
        // Each read: the TLS handshake, the headers, and every chunk of the body.
        .timeout_per_read(nonzero(cli.read_timeout));
    // Without --proxy, ureq takes the proxy from ALL_PROXY, HTTPS_PROXY or HTTP_PROXY, and skips
    // the hosts of NO_PROXY.
    if let Some(proxy) = &cli.proxy {
        let proxy =
            Proxy::new(&proxy_url(proxy)).with_context(|| format!("invalid proxy {proxy}"))?;
        config = config.proxy(Some(proxy));
    }
    if cli.verbose {
        let middleware = verbose::middleware(display.clone(), USER_AGENT);
        config = config.save_redirect_history(true).middleware(middleware);
    }
    Ok(Agent::new_with_config(config.build()))
}

/// The URL of `--proxy`: `http://` is assumed when the scheme is missing.
pub fn proxy_url(proxy: &str) -> String {
    if proxy.contains("://") {
        proxy.to_owned()
    } else {
        format!("http://{proxy}")
    }
}

fn nonzero(timeout: Duration) -> Option<Duration> {
    (!timeout.is_zero()).then_some(timeout)
}
