//! The HTTP agent shared by all downloads.

use std::time::Duration;

use ureq::Agent;

/// Maximum number of redirects followed for one download.
const MAX_REDIRECTS: u32 = 10;

/// Builds the agent. A zero timeout means no timeout.
pub fn agent(connect_timeout: Duration, read_timeout: Duration) -> Agent {
    let config = Agent::config_builder()
        .tls_config(crate::tls::config())
        // The caller checks the status, to report it with its reason and to retry when useful.
        .http_status_as_error(false)
        .max_redirects(MAX_REDIRECTS)
        .user_agent(concat!("dlr/", env!("CARGO_PKG_VERSION")))
        .timeout_connect(nonzero(connect_timeout))
        // Each read: the TLS handshake, the headers, and every chunk of the body.
        .timeout_per_read(nonzero(read_timeout))
        .build();
    Agent::new_with_config(config)
}

fn nonzero(timeout: Duration) -> Option<Duration> {
    (!timeout.is_zero()).then_some(timeout)
}
