//! Requests beyond plain downloads: headers and credentials, methods and bodies, where the answers
//! go, which failures are retried, proxies, certificates and `--verbose`.

mod support;

use std::fs;
use std::process::Output;

use support::{Reply, Request, TestServer, command, data, dlr, dlr_with_stdin, entries, stderr};
use tempfile::TempDir;

const MIB: usize = 1024 * 1024;

/// `alice:s3cret` in base64.
const ALICE: &str = "Basic YWxpY2U6czNjcmV0";

/// Runs dlr quietly in a new directory, with quick retries; returns its output and the directory.
fn run(args: &[&str]) -> (Output, TempDir) {
    let tmp = TempDir::new().unwrap();
    let mut all = vec!["--quiet", "--retry-delay", "0.01"];
    all.extend_from_slice(args);
    (dlr(tmp.path(), &all), tmp)
}

fn succeeded(out: &Output) {
    assert!(out.status.success(), "{}", stderr(out));
}

/// The only request the server received.
fn only(server: &TestServer) -> Request {
    let mut requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:#?}");
    requests.remove(0)
}

#[test]
fn headers_go_with_every_request() {
    let body: Vec<u8> = (0..3 * MIB).map(|i| (i % 251) as u8).collect();
    let reply = Reply::ok(body.clone()).etag("\"v1\"").ranges();
    let server = TestServer::start(&[("/big.bin", reply)]);
    let url = server.url("/big.bin");
    let (out, tmp) = run(&[
        "-n",
        "2",
        "-H",
        "X-Api-Key: k1",
        "-H",
        "User-Agent: t/1",
        &url,
    ]);
    succeeded(&out);
    assert!(fs::read(tmp.path().join("big.bin")).unwrap() == body);
    let requests = server.requests();
    assert!(requests.len() >= 2, "{requests:#?}");
    for request in &requests {
        assert_eq!(request.header("x-api-key"), Some("k1"));
        assert_eq!(request.header("user-agent"), Some("t/1"));
        assert_eq!(request.count("user-agent"), 1);
    }
}

#[test]
fn usage_errors() {
    let url = "http://127.0.0.1:9/a";
    let cases: [(&[&str], &str); 10] = [
        (&["-H", "Range: bytes=0-9", url], "dlr sets Range itself"),
        (&["-H", "no colon", url], "Name: value"),
        (&["-d", "x", url, url], "--data accepts a single URL"),
        (
            &["-X", "delete", url, url],
            "--request accepts a single URL",
        ),
        (
            &["-n", "2", "-d", "x", url],
            "--connections only applies to downloads",
        ),
        (&["-i", "-", "-d", "@-", url], "stdin can be read only once"),
        (
            &["-u", "a:b", "-H", "Authorization: x", url],
            "cannot be combined",
        ),
        (
            &["-F", "a=b", "-H", "Content-Type: x", url],
            "--form sets Content-Type",
        ),
        (&["-v", "-q", url], "cannot be used with"),
        (&["-k", "--cacert", "ca.pem", url], "cannot be used with"),
    ];
    for (args, expected) in cases {
        let tmp = TempDir::new().unwrap();
        let out = dlr(tmp.path(), args);
        let error = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {error}");
        assert!(error.contains(expected), "{args:?}: {error}");
    }
}

#[test]
fn credentials_become_authorization_headers() {
    let server = TestServer::start(&[("/me", Reply::ok("hi"))]);
    let url = server.url("/me");
    succeeded(&run(&["-o", "-", "-u", "alice:s3cret", &url]).0);
    succeeded(&run(&["-o", "-", "--bearer", "t0k3n", &url]).0);
    let sent: Vec<Option<String>> = server
        .requests()
        .iter()
        .map(|request| request.header("authorization").map(str::to_owned))
        .collect();
    assert_eq!(
        sent,
        [Some(ALICE.to_owned()), Some("Bearer t0k3n".to_owned())]
    );
}

#[test]
fn credentials_in_the_url_are_sent_but_never_shown() {
    let server = TestServer::start(&[]);
    let url = server
        .url("/missing")
        .replace("http://", "http://alice:s3cret@");
    let (out, _tmp) = run(&["--retries", "0", &url]);
    assert!(!out.status.success());
    let error = stderr(&out);
    assert!(
        error.contains("alice:***@") && !error.contains("s3cret"),
        "{error}"
    );
    assert_eq!(only(&server).header("authorization"), Some(ALICE));
}

#[test]
fn credentials_follow_redirects_on_the_same_host() {
    let server = TestServer::start(&[
        ("/old", Reply::redirect("/new")),
        ("/new", Reply::ok("moved")),
    ]);
    let (out, _tmp) = run(&["-o", "-", "-u", "alice:s3cret", &server.url("/old")]);
    succeeded(&out);
    assert_eq!(out.stdout, b"moved");
    let requests = server.requests();
    let paths: Vec<&str> = requests
        .iter()
        .map(|request| request.path.as_str())
        .collect();
    assert_eq!(paths, ["/old", "/new"]);
    for request in &requests {
        assert_eq!(request.header("authorization"), Some(ALICE));
    }
}

#[test]
fn data_is_posted_as_a_form_and_the_answer_printed() {
    let server = TestServer::start(&[("/form", Reply::ok("created"))]);
    let (out, tmp) = run(&["-d", "name=dlr", "-d", "lang=rust", &server.url("/form")]);
    succeeded(&out);
    assert_eq!(out.stdout, b"created");
    assert!(entries(tmp.path()).is_empty());
    let request = only(&server);
    assert_eq!(request.method, "POST");
    assert_eq!(request.body, b"name=dlr&lang=rust");
    assert_eq!(
        request.header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
}

#[test]
fn data_from_files_and_stdin_is_sent_unchanged() {
    let server = TestServer::start(&[("/raw", Reply::ok(""))]);
    let tmp = TempDir::new().unwrap();
    let content = b"line 1\r\nline 2\n\x00\xff";
    fs::write(tmp.path().join("body.bin"), content).unwrap();
    let url = server.url("/raw");
    succeeded(&dlr(tmp.path(), &["-q", "-d", "@body.bin", &url]));
    let json = "{\"a\": 1}\n";
    succeeded(&dlr_with_stdin(
        tmp.path(),
        &["-q", "--json", "@-", &url],
        json,
    ));
    let bodies: Vec<Vec<u8>> = server.requests().into_iter().map(|r| r.body).collect();
    assert_eq!(bodies, [content.to_vec(), json.as_bytes().to_vec()]);
}

#[test]
fn json_sets_its_headers_unless_given() {
    let server = TestServer::start(&[("/api", Reply::ok("{}"))]);
    let url = server.url("/api");
    succeeded(&run(&["--json", "{\"q\":1}", &url]).0);
    succeeded(
        &run(&[
            "--json",
            "{}",
            "-H",
            "Accept: application/vnd.dlr+json",
            &url,
        ])
        .0,
    );
    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].body, b"{\"q\":1}");
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    assert_eq!(requests[0].header("accept"), Some("application/json"));
    assert_eq!(
        requests[1].header("accept"),
        Some("application/vnd.dlr+json")
    );
    assert_eq!(requests[1].count("accept"), 1);
}

#[test]
fn upload_file_puts_it_with_its_length() {
    let server = TestServer::start(&[("/dest/file.bin", Reply::status(201))]);
    let tmp = TempDir::new().unwrap();
    let content: Vec<u8> = (0..100_000).map(|i| (i % 253) as u8).collect();
    fs::write(tmp.path().join("file.bin"), &content).unwrap();
    let out = dlr(
        tmp.path(),
        &["-q", "-T", "file.bin", &server.url("/dest/file.bin")],
    );
    succeeded(&out);
    let request = only(&server);
    assert_eq!(request.method, "PUT");
    assert_eq!(request.header("content-length"), Some("100000"));
    assert!(request.body == content);
}

#[test]
fn upload_from_stdin_is_sent_in_chunks() {
    let server = TestServer::start(&[("/in", Reply::ok(""))]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/in");
    succeeded(&dlr_with_stdin(
        tmp.path(),
        &["-q", "-T", "-", &url],
        "from stdin",
    ));
    let request = only(&server);
    assert_eq!(request.method, "PUT");
    assert_eq!(request.header("transfer-encoding"), Some("chunked"));
    assert_eq!(request.body, b"from stdin");
}

#[test]
fn request_sets_the_method() {
    let server = TestServer::start(&[("/item", Reply::ok("done"))]);
    let url = server.url("/item");
    let (out, tmp) = run(&["-X", "delete", &url]);
    succeeded(&out);
    assert_eq!(out.stdout, b"done");
    assert!(entries(tmp.path()).is_empty());
    succeeded(&run(&["-X", "PATCH", "--json", "{}", &url]).0);
    let requests = server.requests();
    assert_eq!(requests[0].method, "DELETE");
    assert!(requests[0].body.is_empty());
    assert_eq!(requests[1].method, "PATCH");
    assert_eq!(requests[1].body, b"{}");
}

#[test]
fn form_sends_fields_and_files() {
    let server = TestServer::start(&[("/upload", Reply::ok("thanks"))]);
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("notes.txt"), "some notes").unwrap();
    fs::write(tmp.path().join("data.bin"), b"\x00\x01").unwrap();
    let raw = "raw=@data.bin;type=application/x-thing;filename=renamed.bin";
    let url = server.url("/upload");
    let args = [
        "-q",
        "-F",
        "name=dlr",
        "-F",
        "doc=@notes.txt",
        "-F",
        raw,
        url.as_str(),
    ];
    let out = dlr(tmp.path(), &args);
    succeeded(&out);
    assert_eq!(out.stdout, b"thanks");
    let request = only(&server);
    assert_eq!(request.method, "POST");
    let content_type = request.header("content-type").unwrap();
    let boundary = content_type
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let expected = format!(
        "--{boundary}\r\n\
         Content-Disposition: form-data; name=\"name\"\r\n\r\n\
         dlr\r\n\
         --{boundary}\r\n\
         Content-Disposition: form-data; name=\"doc\"; filename=\"notes.txt\"\r\n\
         Content-Type: text/plain\r\n\r\n\
         some notes\r\n\
         --{boundary}\r\n\
         Content-Disposition: form-data; name=\"raw\"; filename=\"renamed.bin\"\r\n\
         Content-Type: application/x-thing\r\n\r\n\
         \x00\x01\r\n\
         --{boundary}--\r\n"
    );
    assert_eq!(String::from_utf8_lossy(&request.body), expected);
    let length = expected.len().to_string();
    assert_eq!(request.header("content-length"), Some(length.as_str()));
}

#[test]
fn answers_go_to_a_file_with_output_or_dir() {
    let server = TestServer::start(&[("/answer", Reply::ok("saved"))]);
    let url = server.url("/answer");
    let (out, tmp) = run(&["-d", "x", "-o", "out.txt", &url]);
    succeeded(&out);
    assert!(out.stdout.is_empty());
    assert_eq!(
        fs::read_to_string(tmp.path().join("out.txt")).unwrap(),
        "saved"
    );
    let (out, tmp) = run(&["-d", "x", "-P", "kept", &url]);
    succeeded(&out);
    assert_eq!(entries(&tmp.path().join("kept")), ["answer"]);
    let saved = fs::read_to_string(tmp.path().join("kept").join("answer")).unwrap();
    assert_eq!(saved, "saved");
}

#[test]
fn a_post_is_not_retried_once_the_server_may_have_handled_it() {
    let replies = vec![Reply::status(500), Reply::ok("ok")];
    let server = TestServer::scripted(&[("/order", replies)]);
    let (out, _tmp) = run(&["--retries", "2", "-d", "item=1", &server.url("/order")]);
    assert!(!out.status.success());
    let error = stderr(&out);
    let expected = "not retried: the server may have handled the POST request";
    assert!(error.contains(expected), "{error}");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_post_is_retried_when_the_server_did_not_handle_it() {
    let replies = vec![Reply::status(503), Reply::ok("ok")];
    let server = TestServer::scripted(&[("/order", replies)]);
    let (out, _tmp) = run(&["--retries", "2", "-d", "item=1", &server.url("/order")]);
    succeeded(&out);
    assert_eq!(out.stdout, b"ok");
    let bodies: Vec<Vec<u8>> = server.requests().into_iter().map(|r| r.body).collect();
    assert_eq!(bodies, [b"item=1".to_vec(), b"item=1".to_vec()]);
}

#[test]
fn a_put_is_retried_like_a_download() {
    let replies = vec![Reply::status(500), Reply::ok("stored")];
    let server = TestServer::scripted(&[("/doc", replies)]);
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("doc.txt"), "content").unwrap();
    let url = server.url("/doc");
    succeeded(&dlr(
        tmp.path(),
        &["-q", "--retry-delay", "0.01", "-T", "doc.txt", &url],
    ));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(
            (request.method.as_str(), &request.body[..]),
            ("PUT", &b"content"[..])
        );
    }
}

#[test]
fn error_answers_are_quoted_when_they_are_text() {
    let json = Reply::ok(r#"{"error": "the email is invalid"}"#)
        .with_status(422)
        .header("Content-Type", "application/json");
    let html = Reply::ok("<html><body>Oops</body></html>")
        .with_status(400)
        .header("Content-Type", "text/html");
    let server = TestServer::start(&[("/json", json), ("/html", html)]);
    let (out, _tmp) = run(&["--json", "{}", &server.url("/json")]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let error = stderr(&out);
    let quote = r#"HTTP 422 Unprocessable Entity: {"error": "the email is invalid"}"#;
    assert!(error.contains(quote), "{error}");
    let (out, _tmp) = run(&["-d", "x", &server.url("/html")]);
    let error = stderr(&out);
    assert!(
        error.contains("HTTP 400 Bad Request") && !error.contains("Oops"),
        "{error}"
    );
}

#[test]
fn proxy_option_tunnels_requests() {
    let proxy = TestServer::start(&[("/file.txt", Reply::ok("through the proxy"))]);
    let (out, tmp) = run(&["-x", &proxy.address(), "http://example.test/file.txt"]);
    succeeded(&out);
    let saved = fs::read_to_string(tmp.path().join("file.txt")).unwrap();
    assert_eq!(saved, "through the proxy");
    let requests = proxy.requests();
    let lines: Vec<String> = requests
        .iter()
        .map(|request| format!("{} {}", request.method, request.path))
        .collect();
    assert_eq!(lines, ["CONNECT example.test:80", "GET /file.txt"]);
    assert_eq!(requests[1].header("host"), Some("example.test"));
}

#[test]
fn proxy_comes_from_the_environment() {
    let proxy = TestServer::start(&[("/env.txt", Reply::ok("from the environment"))]);
    let tmp = TempDir::new().unwrap();
    let mut command = command(
        tmp.path(),
        &["-q", "-o", "-", "http://example.test/env.txt"],
    );
    for name in [
        "ALL_PROXY",
        "all_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "no_proxy",
        "NO_PROXY",
    ] {
        command.env_remove(name);
    }
    let proxy_url = format!("http://{}", proxy.address());
    let out = command.env("HTTP_PROXY", proxy_url).output().unwrap();
    succeeded(&out);
    assert_eq!(out.stdout, b"from the environment");
    assert_eq!(proxy.requests()[0].method, "CONNECT");
}

#[test]
fn cacert_trusts_a_private_authority() {
    let server = TestServer::start_https(&[("/secure.txt", Reply::ok("secret data"))]);
    let url = server.url("/secure.txt");
    let (out, _tmp) = run(&["-o", "-", &url]);
    assert!(!out.status.success());
    let error = stderr(&out);
    assert!(
        error.contains("not signed by a trusted authority"),
        "{error}"
    );
    let ca = data("ca.pem");
    let (out, _tmp) = run(&["-o", "-", "--cacert", ca.to_str().unwrap(), &url]);
    succeeded(&out);
    assert_eq!(out.stdout, b"secret data");
}

#[test]
fn insecure_skips_the_check_with_a_warning() {
    let server = TestServer::start_https(&[("/secure.txt", Reply::ok("secret data"))]);
    let tmp = TempDir::new().unwrap();
    let out = dlr(tmp.path(), &["-k", "-o", "-", &server.url("/secure.txt")]);
    succeeded(&out);
    assert_eq!(out.stdout, b"secret data");
    assert!(
        stderr(&out).contains("warning: --insecure"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn cacert_needs_certificates() {
    // A key is no certificate.
    let key = data("server.key");
    let (out, _tmp) = run(&["--cacert", key.to_str().unwrap(), "https://127.0.0.1:9/"]);
    assert_eq!(out.status.code(), Some(1));
    let error = stderr(&out);
    assert!(error.contains("server.key holds no certificate"), "{error}");
}

#[test]
fn verbose_shows_the_exchange_without_secrets() {
    let server = TestServer::start(&[
        ("/old", Reply::redirect("/new")),
        (
            "/new",
            Reply::ok("hello").header("Content-Type", "text/plain"),
        ),
    ]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/old");
    let out = dlr(tmp.path(), &["-v", "-o", "-", "-u", "alice:s3cret", &url]);
    succeeded(&out);
    assert_eq!(out.stdout, b"hello");
    let error = stderr(&out);
    for expected in [
        format!("> GET {}", server.url("/old")),
        "> authorization: Basic ***".to_owned(),
        "> user-agent: dlr/".to_owned(),
        format!("* redirected to {}", server.url("/new")),
        "< HTTP/1.1 200 OK".to_owned(),
        "< content-type: text/plain".to_owned(),
    ] {
        assert!(
            error.contains(&expected),
            "`{expected}` missing from:\n{error}"
        );
    }
    assert!(!error.contains("YWxpY2U6czNjcmV0"), "{error}");
}
