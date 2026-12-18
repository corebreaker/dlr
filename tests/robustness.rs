//! End-to-end tests of retries, resuming, timeouts and SHA-256 checks.

mod support;

use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use support::{Reply, TestServer, dlr, entries, stderr};
use tempfile::TempDir;

/// Where the first answer of the scripted servers below breaks off.
const CUT: usize = 40_000;

/// A body large enough to be cut, different for each seed at every byte.
fn body(seed: u8) -> Vec<u8> {
    (0..100_000_u32).map(|i| (i % 251) as u8 ^ seed).collect()
}

/// A resource with a strong ETag, on a server that honours ranges.
fn resumable(body: &[u8], etag: &str) -> Reply {
    Reply::ok(body.to_vec()).etag(etag).ranges()
}

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Runs dlr with retries that hardly wait.
fn run(dir: &Path, args: &[&str]) -> Output {
    let mut all = vec!["--retry-delay", "0.01"];
    all.extend_from_slice(args);
    dlr(dir, &all)
}

#[test]
fn resumes_a_cut_transfer_where_it_stopped() {
    let data = body(1);
    let server = TestServer::scripted(&[(
        "/big.iso",
        vec![
            resumable(&data, "\"v1\"").cut_after(CUT),
            resumable(&data, "\"v1\""),
        ],
    )]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");

    let out = run(tmp.path(), &[&url]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("retrying in"), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["big.iso"]);
    assert_eq!(fs::read(tmp.path().join("big.iso")).unwrap(), data);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].header("range"), None);
    assert_eq!(requests[1].header("range"), Some("bytes=40000-"));
    assert_eq!(requests[1].header("if-range"), Some("\"v1\""));
}

#[test]
fn skips_what_it_has_when_the_server_ignores_ranges() {
    let data = body(2);
    let whole = Reply::ok(data.clone()).etag("\"v1\"");
    let server = TestServer::scripted(&[("/big.iso", vec![whole.clone().cut_after(CUT), whole])]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");

    let out = run(tmp.path(), &[&url]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("skipping"), "{}", stderr(&out));
    assert_eq!(fs::read(tmp.path().join("big.iso")).unwrap(), data);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("range"), Some("bytes=40000-"));
}

#[test]
fn starts_over_without_a_validator() {
    // Nothing tells whether the resource changed between two requests: no range is asked for.
    let data = body(3);
    let whole = Reply::ok(data.clone());
    let server = TestServer::scripted(&[("/big.iso", vec![whole.clone().cut_after(CUT), whole])]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");

    let out = run(tmp.path(), &[&url]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fs::read(tmp.path().join("big.iso")).unwrap(), data);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("range"), None);
}

#[test]
fn starts_over_when_the_file_changes_during_the_download() {
    let (old, new) = (body(4), body(5));
    let server = TestServer::scripted(&[(
        "/big.iso",
        vec![
            resumable(&old, "\"v1\"").cut_after(CUT),
            resumable(&new, "\"v2\""),
        ],
    )]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");

    let out = run(tmp.path(), &[&url]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("restarting"), "{}", stderr(&out));
    assert_eq!(fs::read(tmp.path().join("big.iso")).unwrap(), new);
    let requests = server.requests();
    assert_eq!(
        requests.len(),
        2,
        "the answer to the range request carries the new file"
    );
    assert_eq!(requests[1].header("if-range"), Some("\"v1\""));
}

#[test]
fn resumes_in_a_later_run() {
    let data = body(6);
    let server = TestServer::scripted(&[(
        "/big.iso",
        vec![
            resumable(&data, "\"v1\"").cut_after(CUT),
            resumable(&data, "\"v1\""),
        ],
    )]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");

    let out = run(tmp.path(), &["--retries", "0", &url]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("partial download kept in big.iso.part, run the same command"),
        "{}",
        stderr(&out)
    );
    assert_eq!(entries(tmp.path()), ["big.iso.dlr", "big.iso.part"]);
    assert_eq!(
        fs::metadata(tmp.path().join("big.iso.part")).unwrap().len(),
        CUT as u64
    );

    let out = run(tmp.path(), &[&url]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("resuming after"), "{}", stderr(&out));
    assert!(stderr(&out).contains("this run"), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["big.iso"]);
    assert_eq!(fs::read(tmp.path().join("big.iso")).unwrap(), data);
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[1].header("range"),
        None,
        "each run first asks for the whole file"
    );
    assert_eq!(requests[2].header("range"), Some("bytes=40000-"));
}

#[test]
fn starts_over_when_the_file_changed_between_runs() {
    let (old, new) = (body(7), body(8));
    let server = TestServer::scripted(&[(
        "/big.iso",
        vec![
            resumable(&old, "\"v1\"").cut_after(CUT),
            resumable(&new, "\"v2\""),
        ],
    )]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");

    let out = run(tmp.path(), &["--retries", "0", &url]);
    assert!(!out.status.success());
    assert_eq!(entries(tmp.path()), ["big.iso.dlr", "big.iso.part"]);

    let out = run(tmp.path(), &[&url]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["big.iso"]);
    assert_eq!(fs::read(tmp.path().join("big.iso")).unwrap(), new);
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn no_resume_starts_over() {
    let data = body(9);
    let server = TestServer::scripted(&[(
        "/big.iso",
        vec![
            resumable(&data, "\"v1\"").cut_after(CUT),
            resumable(&data, "\"v1\""),
        ],
    )]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");

    let out = run(tmp.path(), &["--retries", "0", &url]);
    assert!(!out.status.success());

    let out = run(tmp.path(), &["--no-resume", &url]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["big.iso"]);
    assert_eq!(fs::read(tmp.path().join("big.iso")).unwrap(), data);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("range"), None);
}

#[test]
fn completes_a_partial_download_that_is_already_whole() {
    // A run stopped between the last byte and the rename: nothing is left to fetch.
    let data = body(10);
    let server = TestServer::start(&[("/big.iso", resumable(&data, "\"v1\""))]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");
    fs::write(tmp.path().join("big.iso.part"), &data).unwrap();
    let control = format!(
        "dlr-control 1\nurl {url}\netag \"v1\"\nsize {}\n",
        data.len()
    );
    fs::write(tmp.path().join("big.iso.dlr"), control).unwrap();

    let out = run(tmp.path(), &[&url]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["big.iso"]);
    assert_eq!(fs::read(tmp.path().join("big.iso")).unwrap(), data);
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn honours_retry_after() {
    let busy = Reply::status(503).header("Retry-After", "1");
    let server = TestServer::scripted(&[("/busy", vec![busy, Reply::ok("done")])]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/busy");

    let started = Instant::now();
    let out = run(tmp.path(), &["-o", "-", &url]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(out.stdout, b"done");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(900),
        "waited only {elapsed:?}"
    );
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn gives_up_after_the_last_retry() {
    let server = TestServer::start(&[("/busy", Reply::status(503))]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/busy");

    let out = run(tmp.path(), &["--retries", "2", &url]);

    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("503 Service Unavailable"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        server.requests().len(),
        3,
        "the first request and two retries"
    );
    assert!(entries(tmp.path()).is_empty(), "{:?}", entries(tmp.path()));
}

#[test]
fn quiet_hides_the_notices() {
    let server = TestServer::scripted(&[("/flaky", vec![Reply::status(503), Reply::ok("done")])]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/flaky");

    let out = run(tmp.path(), &["-q", "-o", "-", &url]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(out.stdout, b"done");
    assert_eq!(stderr(&out), "");
}

#[test]
fn retries_after_a_read_timeout() {
    let data = body(11);
    let stalled = resumable(&data, "\"v1\"").stall_after(CUT, Duration::from_secs(5));
    let server = TestServer::scripted(&[("/slow.bin", vec![stalled, resumable(&data, "\"v1\"")])]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/slow.bin");

    let started = Instant::now();
    let out = run(tmp.path(), &["--read-timeout", "0.3", &url]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("timeout"), "{}", stderr(&out));
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
    assert_eq!(fs::read(tmp.path().join("slow.bin")).unwrap(), data);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].header("range"), Some("bytes=40000-"));
}

#[test]
fn accepts_a_matching_sha256() {
    let data = body(12);
    let server = TestServer::start(&[("/data.bin", Reply::ok(data.clone()))]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/data.bin");
    let digest = format!("sha256:{}", sha256(&data).to_uppercase());

    let out = run(tmp.path(), &["--sha256", &digest, &url]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["data.bin"]);
}

#[test]
fn rejects_a_wrong_sha256_and_removes_the_download() {
    let data = body(13);
    let server = TestServer::start(&[("/data.bin", resumable(&data, "\"v1\""))]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/data.bin");
    let wrong = sha256(b"something else");

    let out = run(tmp.path(), &["--sha256", &wrong, &url]);

    assert!(!out.status.success());
    let expected = format!("SHA-256 mismatch: expected {wrong}, got {}", sha256(&data));
    assert!(stderr(&out).contains(&expected), "{}", stderr(&out));
    assert!(entries(tmp.path()).is_empty(), "{:?}", entries(tmp.path()));
}

#[test]
fn checks_the_sha256_of_a_download_resumed_in_a_later_run() {
    let data = body(14);
    let server = TestServer::scripted(&[(
        "/big.iso",
        vec![
            resumable(&data, "\"v1\"").cut_after(CUT),
            resumable(&data, "\"v1\""),
        ],
    )]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");
    let digest = sha256(&data);

    let out = run(tmp.path(), &["--retries", "0", "--sha256", &digest, &url]);
    assert!(!out.status.success());

    let out = run(tmp.path(), &["--sha256", &digest, &url]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["big.iso"]);
    assert_eq!(server.requests()[2].header("range"), Some("bytes=40000-"));
}

#[test]
fn rejects_a_malformed_sha256() {
    let tmp = TempDir::new().unwrap();

    let out = dlr(tmp.path(), &["--sha256", "12ab", "http://127.0.0.1:9/x"]);

    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("64 hexadecimal digits"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn resumes_onto_stdout() {
    let data = body(15);
    let server = TestServer::scripted(&[(
        "/big.iso",
        vec![
            resumable(&data, "\"v1\"").cut_after(CUT),
            resumable(&data, "\"v1\""),
        ],
    )]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");

    let out = run(tmp.path(), &["-o", "-", &url]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(out.stdout == data, "stdout differs from the resource");
    assert_eq!(server.requests()[1].header("range"), Some("bytes=40000-"));
    assert!(entries(tmp.path()).is_empty());
}

#[test]
fn stdout_cannot_start_over() {
    // The bytes already written to stdout cannot be taken back.
    let (old, new) = (body(16), body(17));
    let server = TestServer::scripted(&[(
        "/big.iso",
        vec![
            resumable(&old, "\"v1\"").cut_after(CUT),
            resumable(&new, "\"v2\""),
        ],
    )]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.iso");

    let out = run(tmp.path(), &["-o", "-", &url]);

    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("cannot restart the output to stdout"),
        "{}",
        stderr(&out)
    );
    assert!(
        out.stdout == old[..CUT],
        "stdout holds the start of the first version"
    );
}
