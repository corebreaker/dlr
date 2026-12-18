//! Credentials kept out of what dlr prints: passwords in URLs, values of `Authorization` headers.

use ureq::http::Uri;
use ureq::http::header::{AUTHORIZATION, HeaderName, HeaderValue, PROXY_AUTHORIZATION};

/// What replaces a secret.
const HIDDEN: &str = "***";

/// `url` as given, its password hidden: `https://alice:***@example.com/`. The user name stays, to
/// tell which account is used.
pub fn url(url: &str) -> String {
    // The authority runs from after `scheme://`, if any, to the first `/`, `?` or `#`.
    let start = url.find("://").map_or(0, |scheme| scheme + 3);
    let end = url[start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |end| start + end);
    let Some((userinfo, host)) = url[start..end].rsplit_once('@') else {
        return url.to_owned();
    };
    let Some((user, _password)) = userinfo.split_once(':') else {
        return url.to_owned();
    };
    format!("{}{user}:{HIDDEN}@{host}{}", &url[..start], &url[end..])
}

/// `uri` as text, its password hidden.
pub fn uri(uri: &Uri) -> String {
    url(&uri.to_string())
}

/// The value of a header as it may be shown: for `Authorization` and `Proxy-Authorization`, only
/// the scheme, such as `Basic ***`.
pub fn header(name: &HeaderName, value: &HeaderValue) -> String {
    let text = String::from_utf8_lossy(value.as_bytes());
    if name != AUTHORIZATION && name != PROXY_AUTHORIZATION {
        return text.into_owned();
    }
    match text.split_once(' ') {
        Some((scheme, _)) => format!("{scheme} {HIDDEN}"),
        None => HIDDEN.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use ureq::http::header::CONTENT_TYPE;

    use super::*;

    #[test]
    fn hides_passwords_in_urls() {
        assert_eq!(
            url("https://alice:s3cret@example.com/a?b#c"),
            "https://alice:***@example.com/a?b#c"
        );
        assert_eq!(url("alice:s3cret@example.com"), "alice:***@example.com");
        // A password may hold `@`: the host follows the last one.
        assert_eq!(url("http://a:p@ss@h:8080/x"), "http://a:***@h:8080/x");
    }

    #[test]
    fn leaves_urls_without_password_alone() {
        for unchanged in [
            "https://example.com/a@b",
            "https://alice@example.com/",
            "example.com/x?mail=a:b@c",
            "not a URL",
        ] {
            assert_eq!(url(unchanged), unchanged);
        }
    }

    #[test]
    fn hides_credentials_but_not_their_scheme() {
        let value = |text| HeaderValue::from_static(text);
        assert_eq!(
            header(&AUTHORIZATION, &value("Basic YWxpY2U6czNjcmV0")),
            "Basic ***"
        );
        assert_eq!(header(&PROXY_AUTHORIZATION, &value("token")), "***");
        assert_eq!(header(&CONTENT_TYPE, &value("text/plain")), "text/plain");
    }
}
