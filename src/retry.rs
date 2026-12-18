//! When to try again, and after how long.

use std::io::{self, ErrorKind};
use std::time::{Duration, SystemTime};

use ureq::http::header::RETRY_AFTER;
use ureq::http::{HeaderMap, StatusCode};

/// Longest wait between two attempts when backing off, unless the base delay is longer.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Longest wait accepted from a `Retry-After` header.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);

/// Delay before retry number `retry`, counted from 0: `base`, doubled for each retry, at most one
/// minute. A wait requested by the server wins, up to five minutes.
pub fn delay(base: Duration, retry: u32, requested: Option<Duration>) -> Duration {
    match requested {
        Some(wait) => wait.min(MAX_RETRY_AFTER),
        None => base
            .saturating_mul(2_u32.saturating_pow(retry))
            .min(MAX_BACKOFF.max(base)),
    }
}

/// The wait requested by a `Retry-After` header, given in seconds or as an HTTP date.
pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(SystemTime::now()).unwrap_or_default())
}

/// Whether a status announces a temporary problem.
pub fn is_transient_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
}

/// Whether an error status tells that the server did not handle the request: it waited too long
/// for it (408), refuses so many requests (429), or cannot serve any for now (503).
pub fn is_unhandled_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 503)
}

/// Whether a request error happened before the server could receive the request.
pub fn is_unsent(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::ConnectionFailed | ureq::Error::HostNotFound => true,
        ureq::Error::Timeout(timeout) => matches!(
            timeout,
            ureq::Timeout::Resolve | ureq::Timeout::Connect | ureq::Timeout::SendRequest
        ),
        ureq::Error::Io(err) => err.kind() == ErrorKind::ConnectionRefused,
        _ => false,
    }
}

/// Whether a request error may go away by trying again: network failures and timeouts may; TLS
/// errors, unknown hosts and invalid requests will not.
pub fn is_transient(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::Timeout(_) | ureq::Error::ConnectionFailed | ureq::Error::BodyStalled => true,
        ureq::Error::Io(err) => is_transient_io(err),
        _ => false,
    }
}

/// Same as [`is_transient`], for the I/O errors met while reading a body.
pub fn is_transient_io(err: &io::Error) -> bool {
    if let Some(inner) = err.get_ref() {
        if let Some(err) = inner.downcast_ref::<ureq::Error>() {
            return is_transient(err);
        }
        if inner.is::<rustls::Error>() {
            return false;
        }
    }
    matches!(
        err.kind(),
        ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
            | ErrorKind::BrokenPipe
            | ErrorKind::TimedOut
            | ErrorKind::UnexpectedEof
            | ErrorKind::Interrupted
            | ErrorKind::NetworkDown
            | ErrorKind::NetworkUnreachable
            | ErrorKind::HostUnreachable
    )
}

#[cfg(test)]
mod tests {
    use ureq::http::HeaderValue;

    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn delay_doubles_up_to_a_minute() {
        let delays: Vec<_> = (0..8).map(|retry| delay(SECOND, retry, None)).collect();
        let seconds: Vec<_> = delays.iter().map(Duration::as_secs).collect();
        assert_eq!(seconds, [1, 2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(delay(SECOND, u32::MAX, None), MAX_BACKOFF);
        assert_eq!(
            delay(Duration::from_secs(90), 3, None),
            Duration::from_secs(90)
        );
        assert_eq!(delay(Duration::ZERO, 5, None), Duration::ZERO);
    }

    #[test]
    fn delay_follows_the_server_within_reason() {
        assert_eq!(
            delay(SECOND, 0, Some(Duration::from_secs(7))),
            Duration::from_secs(7)
        );
        assert_eq!(
            delay(SECOND, 0, Some(Duration::from_secs(3600))),
            MAX_RETRY_AFTER
        );
    }

    fn headers(retry_after: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(retry_after).unwrap());
        headers
    }

    #[test]
    fn retry_after_in_seconds_or_as_a_date() {
        assert_eq!(retry_after(&headers("120")), Some(Duration::from_secs(120)));
        let past = "Sun, 06 Nov 1994 08:49:37 GMT";
        assert_eq!(retry_after(&headers(past)), Some(Duration::ZERO));
        let soon = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(30));
        let wait = retry_after(&headers(&soon)).unwrap();
        assert!(
            wait > Duration::from_secs(25) && wait <= Duration::from_secs(30),
            "{wait:?}"
        );
        assert_eq!(retry_after(&headers("soon")), None);
        assert_eq!(retry_after(&HeaderMap::new()), None);
    }

    #[test]
    fn transient_statuses() {
        for code in [408, 429, 500, 502, 503, 504] {
            assert!(
                is_transient_status(StatusCode::from_u16(code).unwrap()),
                "{code}"
            );
        }
        for code in [400, 401, 403, 404, 410, 501] {
            assert!(
                !is_transient_status(StatusCode::from_u16(code).unwrap()),
                "{code}"
            );
        }
    }

    #[test]
    fn some_failures_leave_the_request_unhandled() {
        let unhandled: Vec<u16> = [400, 408, 429, 500, 502, 503, 504]
            .into_iter()
            .filter(|&code| is_unhandled_status(StatusCode::from_u16(code).unwrap()))
            .collect();
        assert_eq!(unhandled, [408, 429, 503]);
        assert!(is_unsent(&ureq::Error::ConnectionFailed));
        assert!(is_unsent(&ureq::Error::Timeout(ureq::Timeout::Connect)));
        let refused = io::Error::from(ErrorKind::ConnectionRefused);
        assert!(is_unsent(&ureq::Error::Io(refused)));
        assert!(!is_unsent(&ureq::Error::Timeout(ureq::Timeout::PerRead)));
        let reset = io::Error::from(ErrorKind::ConnectionReset);
        assert!(!is_unsent(&ureq::Error::Io(reset)));
    }

    #[test]
    fn transient_errors() {
        let timeout = ureq::Error::Timeout(ureq::Timeout::PerRead);
        assert!(is_transient(&timeout));
        assert!(is_transient(&ureq::Error::ConnectionFailed));
        assert!(!is_transient(&ureq::Error::HostNotFound));
        let reset = io::Error::from(ErrorKind::ConnectionReset);
        assert!(is_transient(&ureq::Error::Io(reset)));
        // While reading a body, ureq wraps its own errors in I/O errors.
        assert!(is_transient_io(&io::Error::other(timeout)));
        let tls = rustls::Error::InvalidCertificate(rustls::CertificateError::Expired);
        assert!(!is_transient_io(&io::Error::new(
            ErrorKind::InvalidData,
            tls
        )));
        assert!(!is_transient_io(&io::Error::from(
            ErrorKind::PermissionDenied
        )));
    }
}
