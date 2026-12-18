//! End-to-end tests of parallel downloads: URL lists, several files at once, several connections
//! per file, and Ctrl+C.

mod support;

use std::fs;
use std::path::Path;
#[cfg(unix)]
use std::process::Command;
use std::process::{Child, Output};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use support::{Reply, TestServer, dlr, dlr_with_stdin, entries, spawn_dlr, stderr};
use tempfile::TempDir;

const MIB: usize = 1024 * 1024;

/// Bytes that differ from one position to the next, so that a byte written at the wrong place
/// shows; a different seed gives different bytes.
fn data(len: usize, seed: u64) -> Vec<u8> {
    (0..len as u64)
        .map(|i| ((i ^ (seed << 40)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8)
        .collect()
}

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A resource with a strong ETag, on a server that honours ranges.
fn resumable(body: &[u8], etag: &str) -> Reply {
    Reply::ok(body.to_vec()).etag(etag).ranges()
}

/// The same, sent at about 6 MB/s per connection.
fn slow(body: &[u8], etag: &str) -> Reply {
    resumable(body, etag).throttle(32 * 1024, Duration::from_millis(5))
}

/// The same, sent at about 1.5 MB/s per connection: slow enough to be interrupted.
fn crawling(body: &[u8], etag: &str) -> Reply {
    resumable(body, etag).throttle(16 * 1024, Duration::from_millis(10))
}

/// Runs dlr with retries that hardly wait.
fn run(dir: &Path, args: &[&str]) -> Output {
    let mut all = vec!["--retry-delay", "0.01"];
    all.extend_from_slice(args);
    dlr(dir, &all)
}

fn read(dir: &Path, name: &str) -> Vec<u8> {
    fs::read(dir.join(name)).unwrap()
}

#[test]
fn reads_urls_from_a_file() {
    let server = TestServer::start(&[
        ("/a.txt", Reply::ok("a")),
        ("/b.txt", Reply::ok("b")),
        ("/c.txt", Reply::ok("c")),
    ]);
    let tmp = TempDir::new().unwrap();
    let list = format!(
        "\u{feff}# mirrors\n{}\n\n   {}  \n# {}\n",
        server.url("/b.txt"),
        server.url("/c.txt"),
        server.url("/missing")
    );
    fs::write(tmp.path().join("urls.txt"), list).unwrap();

    let out = dlr(tmp.path(), &["-i", "urls.txt", &server.url("/a.txt")]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["a.txt", "b.txt", "c.txt", "urls.txt"]);
    assert_eq!(server.requests().len(), 3, "comments are skipped");
}

#[test]
fn reads_urls_from_stdin() {
    let server = TestServer::start(&[("/a.txt", Reply::ok("a")), ("/b.txt", Reply::ok("b"))]);
    let tmp = TempDir::new().unwrap();
    let list = format!("{}\r\n{}\r\n", server.url("/a.txt"), server.url("/b.txt"));

    let out = dlr_with_stdin(tmp.path(), &["-i", "-"], &list);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["a.txt", "b.txt"]);
}

#[test]
fn an_empty_list_is_a_usage_error() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("urls.txt"), "# nothing yet\n").unwrap();

    let out = dlr(tmp.path(), &["-i", "urls.txt"]);

    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("no URL"), "{}", stderr(&out));
}

#[test]
fn downloads_a_few_files_at_once() {
    let names = ["/1.bin", "/2.bin", "/3.bin", "/4.bin", "/5.bin"];
    let body = data(512 * 1024, 1);
    let routes: Vec<_> = names
        .iter()
        .map(|name| (*name, slow(&body, "\"v1\"")))
        .collect();
    let server = TestServer::start(&routes);
    let tmp = TempDir::new().unwrap();
    let urls: Vec<String> = names.iter().map(|name| server.url(name)).collect();
    let mut args = vec!["-j", "2"];
    args.extend(urls.iter().map(String::as_str));

    let out = dlr(tmp.path(), &args);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        entries(tmp.path()),
        ["1.bin", "2.bin", "3.bin", "4.bin", "5.bin"]
    );
    assert_eq!(server.peak(), 2, "two downloads at once");
}

#[test]
fn splits_a_file_over_several_connections() {
    let body = data(8 * MIB, 2);
    let server = TestServer::start(&[("/big.bin", slow(&body, "\"v1\""))]);
    let tmp = TempDir::new().unwrap();
    let digest = sha256(&body);

    let out = run(
        tmp.path(),
        &["-n", "4", "--sha256", &digest, &server.url("/big.bin")],
    );

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["big.bin"]);
    assert!(read(tmp.path(), "big.bin") == body, "the file differs");
    let requests = server.requests();
    assert_eq!(requests[0].header("range"), None);
    let ranges: Vec<_> = requests[1..]
        .iter()
        .filter_map(|request| request.header("range"))
        .collect();
    assert!(ranges.len() >= 2, "{ranges:?}");
    assert!(
        ranges.iter().all(|range| !range.ends_with('-')),
        "bounded ranges: {ranges:?}"
    );
    assert!(
        requests[1..]
            .iter()
            .all(|request| request.header("if-range") == Some("\"v1\""))
    );
    assert!(server.peak() >= 2, "{}", server.peak());
}

#[test]
fn rejects_a_split_download_with_a_wrong_sha256() {
    let body = data(4 * MIB, 3);
    let server = TestServer::start(&[("/big.bin", slow(&body, "\"v1\""))]);
    let tmp = TempDir::new().unwrap();
    let wrong = sha256(b"something else");

    let out = run(
        tmp.path(),
        &["-n", "4", "--sha256", &wrong, &server.url("/big.bin")],
    );

    assert!(!out.status.success());
    let expected = format!("SHA-256 mismatch: expected {wrong}, got {}", sha256(&body));
    assert!(stderr(&out).contains(&expected), "{}", stderr(&out));
    assert!(entries(tmp.path()).is_empty(), "{:?}", entries(tmp.path()));
}

#[test]
fn uses_one_connection_when_the_server_cannot_split() {
    // Without `Accept-Ranges: bytes`.
    let body = data(3 * MIB, 4);
    let server = TestServer::start(&[("/big.bin", Reply::ok(body.clone()).etag("\"v1\""))]);
    let tmp = TempDir::new().unwrap();

    let out = run(tmp.path(), &["-n", "4", &server.url("/big.bin")]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("does not accept range requests: using one connection"),
        "{}",
        stderr(&out)
    );
    assert!(read(tmp.path(), "big.bin") == body, "the file differs");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn small_files_take_one_connection_silently() {
    let body = data(MIB, 5);
    let server = TestServer::start(&[("/small.bin", resumable(&body, "\"v1\""))]);
    let tmp = TempDir::new().unwrap();

    let out = run(tmp.path(), &["-n", "4", &server.url("/small.bin")]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!stderr(&out).contains("connection"), "{}", stderr(&out));
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn several_connections_cannot_write_to_stdout() {
    let tmp = TempDir::new().unwrap();

    let out = dlr(tmp.path(), &["-n", "2", "-o", "-", "http://127.0.0.1:9/x"]);

    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("--connections"), "{}", stderr(&out));
}

#[test]
fn starts_over_with_one_connection_when_the_file_changes() {
    let (old, new) = (data(8 * MIB, 6), data(8 * MIB, 7));
    let server =
        TestServer::scripted(&[("/big.bin", vec![slow(&old, "\"v1\""), slow(&new, "\"v2\"")])]);
    let tmp = TempDir::new().unwrap();

    let out = run(tmp.path(), &["-n", "4", &server.url("/big.bin")]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("changed on the server: restarting from the beginning"),
        "{}",
        stderr(&out)
    );
    assert_eq!(entries(tmp.path()), ["big.bin"]);
    assert!(read(tmp.path(), "big.bin") == new, "the file differs");
    let last = server.requests().pop().unwrap();
    assert_eq!(last.header("range"), None, "one connection from the start");
}

#[test]
fn goes_on_when_the_server_refuses_extra_connections() {
    let body = data(8 * MIB, 8);
    let server = TestServer::start(&[("/big.bin", slow(&body, "\"v1\""))]);
    server.limit(2);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.bin");

    let args = ["--retry-delay", "0.05", "-n", "4", &url];
    let out = dlr(tmp.path(), &args);

    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("503"), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["big.bin"]);
    assert!(read(tmp.path(), "big.bin") == body, "the file differs");
    assert_eq!(server.peak(), 2);
}

#[test]
fn resumes_a_split_download_with_another_number_of_connections() {
    let body = data(8 * MIB, 9);
    let server = TestServer::start(&[("/big.bin", slow(&body, "\"v1\"").cut_after(MIB / 2))]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.bin");

    let out = run(tmp.path(), &["-n", "4", "--retries", "0", &url]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("partial download kept in big.bin.part"),
        "{}",
        stderr(&out)
    );
    assert_eq!(entries(tmp.path()), ["big.bin.dlr", "big.bin.part"]);
    let control = fs::read_to_string(tmp.path().join("big.bin.dlr")).unwrap();
    assert!(control.starts_with("dlr-control 2\n"), "{control}");
    assert!(control.contains("\ndone 0-"), "{control}");

    // With one connection, the ranges still left are fetched one after the other.
    server.replace("/big.bin", vec![slow(&body, "\"v1\"")]);
    let first = server.requests().len();
    let out = run(tmp.path(), &["-n", "1", &url]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("resuming with"), "{}", stderr(&out));
    assert!(stderr(&out).contains("this run"), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["big.bin"]);
    assert!(read(tmp.path(), "big.bin") == body, "the file differs");
    let requests = server.requests();
    assert_eq!(
        requests[first].header("range"),
        None,
        "each run first asks for the whole file"
    );
    assert!(
        requests[first + 1..]
            .iter()
            .all(|request| request.header("range").is_some())
    );
}

#[test]
fn two_downloads_never_write_the_same_file() {
    let (one, two) = (data(MIB, 10), data(MIB, 11));
    let server = TestServer::start(&[
        ("/a/same.bin", slow(&one, "\"a\"")),
        ("/b/same.bin", slow(&two, "\"b\"")),
    ]);
    let tmp = TempDir::new().unwrap();
    let urls = [server.url("/a/same.bin"), server.url("/b/same.bin")];

    let out = run(tmp.path(), &["-j", "2", &urls[0], &urls[1]]);

    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("1 of 2 downloads failed"), "{err}");
    assert!(
        err.contains("same.bin.part is being written by another download")
            || err.contains("already exists"),
        "{err}"
    );
    assert_eq!(entries(tmp.path()), ["same.bin"]);
    let saved = read(tmp.path(), "same.bin");
    assert!(
        saved == one || saved == two,
        "the file mixes both downloads"
    );
}

/// Throughput over one and four connections, on loopback: first unlimited, where dlr and the disk
/// set the pace, then with each connection held to about 13 MB/s, as some servers do.
#[test]
#[ignore = "benchmark: cargo test --release --test parallel throughput -- --ignored --nocapture"]
fn throughput() {
    let body = data(128 * MIB, 15);
    let capped = &body[..32 * MIB];
    let server = TestServer::start(&[
        ("/free.bin", resumable(&body, "\"v1\"")),
        (
            "/capped.bin",
            resumable(capped, "\"v1\"").throttle(64 * 1024, Duration::from_millis(5)),
        ),
    ]);
    for (path, size) in [("/free.bin", body.len()), ("/capped.bin", capped.len())] {
        for connections in ["1", "4", "1", "4"] {
            let tmp = TempDir::new().unwrap();
            let started = Instant::now();
            let out = dlr(tmp.path(), &["-q", "-n", connections, &server.url(path)]);
            let seconds = started.elapsed().as_secs_f64();
            assert!(out.status.success(), "{}", stderr(&out));
            let name = &path[1..];
            assert_eq!(
                fs::metadata(tmp.path().join(name)).unwrap().len(),
                size as u64
            );
            let rate = size as f64 / seconds / 1e6;
            eprintln!("{path} -n {connections}: {rate:.0} MB/s in {seconds:.2} s");
        }
    }
}

#[test]
fn ctrl_c_keeps_a_download_that_can_resume() {
    let body = data(8 * MIB, 12);
    let server = TestServer::start(&[("/big.bin", crawling(&body, "\"v1\""))]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.bin");
    let part = tmp.path().join("big.bin.part");

    let started = || fs::metadata(&part).is_ok_and(|metadata| metadata.len() > 64 * 1024);
    let Some(out) = interrupt(tmp.path(), &[&url], started) else {
        return;
    };

    assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("dlr: interrupted"),
        "{}",
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("partial download kept in big.bin.part, run the same command"),
        "{}",
        stderr(&out)
    );
    assert_eq!(entries(tmp.path()), ["big.bin.dlr", "big.bin.part"]);

    server.replace("/big.bin", vec![resumable(&body, "\"v1\"")]);
    let out = run(tmp.path(), &[&url]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("resuming after"), "{}", stderr(&out));
    assert!(read(tmp.path(), "big.bin") == body, "the file differs");
}

#[test]
fn ctrl_c_records_the_ranges_of_a_split_download() {
    let body = data(8 * MIB, 13);
    let server = TestServer::start(&[("/big.bin", crawling(&body, "\"v1\""))]);
    let tmp = TempDir::new().unwrap();
    let url = server.url("/big.bin");

    // The `.part` file has its full size from the start: wait for the bytes instead.
    let started = || server.sent() > MIB as u64;
    let Some(out) = interrupt(tmp.path(), &["-n", "4", &url], started) else {
        return;
    };

    assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("partial download kept in big.bin.part"),
        "{}",
        stderr(&out)
    );
    let control = fs::read_to_string(tmp.path().join("big.bin.dlr")).unwrap();
    assert!(control.starts_with("dlr-control 2\n"), "{control}");
    assert!(control.contains("\ndone "), "{control}");

    server.replace("/big.bin", vec![resumable(&body, "\"v1\"")]);
    let out = run(tmp.path(), &["-n", "2", &url]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("resuming with"), "{}", stderr(&out));
    assert_eq!(entries(tmp.path()), ["big.bin"]);
    assert!(read(tmp.path(), "big.bin") == body, "the file differs");
}

#[test]
fn ctrl_c_removes_a_download_that_cannot_resume() {
    // Without a validator, nothing could prove the file unchanged in a later run.
    let body = data(8 * MIB, 14);
    let crawl = Reply::ok(body).throttle(16 * 1024, Duration::from_millis(10));
    let server = TestServer::start(&[("/big.bin", crawl)]);
    let tmp = TempDir::new().unwrap();
    let part = tmp.path().join("big.bin.part");

    let started = || fs::metadata(&part).is_ok_and(|metadata| metadata.len() > 64 * 1024);
    let Some(out) = interrupt(tmp.path(), &[&server.url("/big.bin")], started) else {
        return;
    };

    assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
    assert!(!stderr(&out).contains("kept"), "{}", stderr(&out));
    assert!(entries(tmp.path()).is_empty(), "{:?}", entries(tmp.path()));
}

/// Starts dlr with `args`, waits until `started` holds, then presses Ctrl+C, and returns the
/// output of dlr; `None` when Ctrl+C cannot be pressed from this process.
fn interrupt(dir: &Path, args: &[&str], started: impl Fn() -> bool) -> Option<Output> {
    if !can_press_ctrl_c() {
        eprintln!("skipped: no console to press Ctrl+C from");
        return None;
    }
    let mut child = spawn_dlr(dir, args);
    if !wait_until(Duration::from_secs(20), started) {
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        panic!("the download did not start: {}", stderr(&out));
    }
    if !press_ctrl_c(&child) {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("skipped: Ctrl+C could not be pressed");
        return None;
    }
    let stopped = wait_until(Duration::from_secs(20), || {
        child.try_wait().unwrap().is_some()
    });
    if !stopped {
        let _ = child.kill();
    }
    let out = child.wait_with_output().unwrap();
    assert!(stopped, "dlr did not stop after Ctrl+C: {}", stderr(&out));
    Some(out)
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while !condition() {
        if Instant::now() > deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Whether this process has a console to press Ctrl+Break in, with or without a window. Without
/// one, dlr would get a console of its own, out of reach.
#[cfg(windows)]
fn can_press_ctrl_c() -> bool {
    use windows_sys::Win32::System::Console::GetConsoleCP;
    // SAFETY: no argument, no precondition; 0 means that there is no console.
    unsafe { GetConsoleCP() != 0 }
}

#[cfg(unix)]
fn can_press_ctrl_c() -> bool {
    true
}

/// Presses Ctrl+Break for `child`: Ctrl+C is off in its process group, and both reach the same
/// handler.
#[cfg(windows)]
fn press_ctrl_c(child: &Child) -> bool {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    // SAFETY: `child` leads a process group of its own, so the event reaches no other process.
    unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) != 0 }
}

#[cfg(unix)]
fn press_ctrl_c(child: &Child) -> bool {
    Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .is_ok_and(|status| status.success())
}
