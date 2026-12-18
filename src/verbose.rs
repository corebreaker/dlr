//! `--verbose`: each request and the head of its answer on stderr, credentials hidden.
//!
//! The lines come from a middleware of the agent, which sees every request: those of downloads,
//! of resumed transfers and of each connection. It sees the headers that dlr sets, not those that
//! ureq adds while sending, such as `Host`; redirects are followed inside it, so it lists the
//! URLs they went through.

use ureq::http::header::USER_AGENT;
use ureq::http::{Request, Response};
use ureq::middleware::MiddlewareNext;
use ureq::{Body, ResponseExt, SendBody};

use crate::download::describe;
use crate::progress::Display;
use crate::redact;

/// A middleware printing the requests and the head of their answers.
pub fn middleware(
    display: Display,
    user_agent: &'static str,
) -> impl Fn(Request<SendBody>, MiddlewareNext) -> Result<Response<Body>, ureq::Error>
+ Send
+ Sync
+ 'static {
    move |request, next| {
        display.print(&request_lines(&request, user_agent));
        let response = next.handle(request)?;
        display.print(&response_lines(&response));
        Ok(response)
    }
}

fn request_lines(request: &Request<SendBody>, user_agent: &str) -> String {
    let uri = redact::uri(request.uri());
    let mut lines = vec![format!("> {} {uri}", request.method())];
    for (name, value) in request.headers() {
        lines.push(format!("> {name}: {}", redact::header(name, value)));
    }
    if !request.headers().contains_key(USER_AGENT) {
        lines.push(format!("> {USER_AGENT}: {user_agent}"));
    }
    lines.join("\n")
}

fn response_lines(response: &Response<Body>) -> String {
    // The history starts with the URL first asked for.
    let history = response.get_redirect_history().unwrap_or_default();
    let mut lines: Vec<String> = history
        .iter()
        .skip(1)
        .map(|uri| format!("* redirected to {}", redact::uri(uri)))
        .collect();
    let status = describe(response.status());
    lines.push(format!("< {:?} {status}", response.version()));
    for (name, value) in response.headers() {
        lines.push(format!("< {name}: {}", redact::header(name, value)));
    }
    lines.join("\n")
}
