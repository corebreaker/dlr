//! End-to-end tests: the dlr binary against the local test server.

mod support;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use support::{Reply, TestServer};
use tempfile::TempDir;

fn dlr(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dlr"))
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run dlr")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Sorted names of the entries of `dir`.
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn saves_under_the_url_name() {
    let body = vec![7u8; 300_000];
    let server = TestServer::start(&[("/files/data.bin", Reply::ok(body.clone()))]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/files/data.bin");

    let out = dlr(tmp.path(), &[url.as_str()]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["data.bin"]);
    assert_eq!(fs::read(tmp.path().join("data.bin")).unwrap(), body);
}

#[test]
fn prefers_the_content_disposition_name() {
    let reply = Reply::ok("pdf").header(
        "Content-Disposition",
        r#"attachment; filename="report.pdf""#,
    );
    let server = TestServer::start(&[("/download", reply)]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/download");

    let out = dlr(tmp.path(), &[url.as_str()]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["report.pdf"]);
}

#[test]
fn never_writes_outside_the_target_directory() {
    let reply = Reply::ok("x").header(
        "Content-Disposition",
        r#"attachment; filename="../../escape.txt""#,
    );
    let server = TestServer::start(&[("/download", reply)]);
    let tmp = TempDir::new().unwrap();
    let inside = tmp.path().join("inside");
    fs::create_dir(&inside).unwrap();
    let url = server.url("/download");

    let out = dlr(&inside, &[url.as_str()]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(&inside), ["escape.txt"]);
    assert_eq!(entries(tmp.path()), ["inside"]);
}

#[test]
fn follows_redirects_and_names_after_the_final_url() {
    let server = TestServer::start(&[
        ("/latest", Reply::redirect("/releases/v2.tar.gz")),
        ("/releases/v2.tar.gz", Reply::ok("archive")),
    ]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/latest");

    let out = dlr(tmp.path(), &[url.as_str()]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["v2.tar.gz"]);
    assert_eq!(
        fs::read_to_string(tmp.path().join("v2.tar.gz")).unwrap(),
        "archive"
    );
}

#[test]
fn fails_on_http_errors_without_leaving_files() {
    let server = TestServer::start(&[]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/missing.txt");

    let out = dlr(tmp.path(), &[url.as_str()]);

    assert!(!out.status.success());
    assert!(stderr(&out).contains("404 Not Found"), "{}", stderr(&out));
    assert!(entries(tmp.path()).is_empty(), "{:?}", entries(tmp.path()));
}

#[test]
fn fails_on_cut_transfers_without_leaving_files() {
    let reply = Reply::ok(vec![1u8; 100_000]).cut_after(10_000);
    let server = TestServer::start(&[("/big.iso", reply)]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");

    let out = dlr(tmp.path(), &[url.as_str()]);

    assert!(!out.status.success(), "a cut transfer must fail");
    assert!(entries(tmp.path()).is_empty(), "{:?}", entries(tmp.path()));
}

#[test]
fn keeps_existing_files_unless_forced() {
    let server = TestServer::start(&[("/a.txt", Reply::ok("new"))]);
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("a.txt");
    fs::write(&file, "old").unwrap();
    let url = server.url("/a.txt");

    let out = dlr(tmp.path(), &[url.as_str()]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("--force"), "{}", stderr(&out));
    assert_eq!(fs::read_to_string(&file).unwrap(), "old");

    let out = dlr(tmp.path(), &["--force", url.as_str()]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fs::read_to_string(&file).unwrap(), "new");
}

#[test]
fn writes_to_stdout_with_a_dash() {
    let server = TestServer::start(&[("/hello", Reply::ok("hello world"))]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/hello");

    let out = dlr(tmp.path(), &["-o", "-", url.as_str()]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(out.stdout, b"hello world");
    assert!(entries(tmp.path()).is_empty());
}

#[test]
fn output_name_goes_into_the_directory_option() {
    let server = TestServer::start(&[("/x", Reply::ok("1")), ("/y.txt", Reply::ok("2"))]);
    let tmp = TempDir::new().unwrap();
    let (x, y) = (server.url("/x"), server.url("/y.txt"));

    let out = dlr(tmp.path(), &["-P", "sub", "-o", "named.bin", x.as_str()]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = dlr(tmp.path(), &["-P", "sub", y.as_str()]);
    assert!(out.status.success(), "{}", stderr(&out));

    assert_eq!(entries(&tmp.path().join("sub")), ["named.bin", "y.txt"]);
}

#[test]
fn downloads_every_url_and_counts_failures() {
    let server = TestServer::start(&[("/one.txt", Reply::ok("1")), ("/two.txt", Reply::ok("2"))]);
    let tmp = TempDir::new().unwrap();
    let urls = [
        server.url("/one.txt"),
        server.url("/missing"),
        server.url("/two.txt"),
    ];

    let out = dlr(
        tmp.path(),
        &urls.iter().map(String::as_str).collect::<Vec<_>>(),
    );

    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("1 of 3 downloads failed"),
        "{}",
        stderr(&out)
    );
    assert_eq!(entries(tmp.path()), ["one.txt", "two.txt"]);
}

#[test]
fn rejects_output_with_several_urls() {
    let tmp = TempDir::new().unwrap();

    let out = dlr(
        tmp.path(),
        &["-o", "f", "http://127.0.0.1:9/a", "http://127.0.0.1:9/b"],
    );

    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
}

#[test]
fn asks_for_the_resource_as_is() {
    // No compression is negotiated: the saved bytes must be those of the resource.
    let server = TestServer::start(&[("/f", Reply::ok("x"))]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/f");

    let out = dlr(tmp.path(), &[url.as_str()]);

    assert!(out.status.success(), "{}", stderr(&out));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].header("accept-encoding"), None);
    let agent = requests[0].header("user-agent").unwrap_or_default();
    assert!(agent.starts_with("dlr/"), "{agent}");
}
