//! The HTTP agent shared by all downloads.

use std::time::Duration;

use ureq::Agent;

/// Maximum time to establish a TCP connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum silence of the server, TLS handshake included: past it, the transfer is given up.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum number of redirects followed for one download.
const MAX_REDIRECTS: u32 = 10;

pub fn agent() -> Agent {
    let config = Agent::config_builder()
        .tls_config(crate::tls::config())
        // The caller checks the status, to report it with its reason.
        .http_status_as_error(false)
        .max_redirects(MAX_REDIRECTS)
        .user_agent(concat!("dlr/", env!("CARGO_PKG_VERSION")))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_per_read(Some(READ_TIMEOUT))
        .build();
    Agent::new_with_config(config)
}
