//! Offline HTTP regression fixtures for the report.
//!
//! TODO Reviewed ??-??-2026.

use std::io::BufRead as _;
use std::io::BufReader;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::*;

/// Serve redirects and changing responses, retaining timeout sockets until the test finishes.
fn fixture(listener: &TcpListener, stop: &AtomicBool) -> BTreeMap<String, usize> {
    let mut held = Vec::new();
    let mut counts = BTreeMap::new();
    listener.set_nonblocking(true).expect("nonblocking fixture");
    let start = std::time::Instant::now();
    while !stop.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(30) {
        let Ok((mut stream, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        stream.set_nonblocking(false).expect("blocking stream");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let mut reader = BufReader::new(&stream);
        let mut request = String::new();
        reader.read_line(&mut request).expect("request line");
        let path = request.split_whitespace().nth(1).expect("request target");
        for line in reader.lines() {
            if line.expect("header").is_empty() {
                break;
            }
        }
        let count = counts.entry(path.to_owned()).or_insert(0);
        *count += 1;
        let status: u16 = match path {
            "/known" if *count <= 2 => 404,
            "/known" => {
                held.push(stream);
                continue;
            }
            "/redirect" => 302,
            "/ok" => 200,
            "/changed" if *count > 2 => 200,
            "/changed" | "/old" => 404,
            "/limited" => 429,
            "/down" => 503,
            "/private" => 403,
            _ => 410,
        };
        write!(stream,"HTTP/1.1 {status} Fixture\r\nLocation: /ok\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").expect("respond");
    }
    assert_eq!(held.len(), 2);
    counts
}

/// Replay a revision with line movement, recovery, an outage and an unreadable chapter.
#[tokio::test]
async fn mixed_scan_preserves_regression_and_unknown_evidence() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let host = listener.local_addr().expect("local address");
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let server = std::thread::spawn(move || fixture(&listener, &flag));
    let temp = tempfile::tempdir().expect("workspace");
    let root = temp.path().join("src");
    fs::create_dir_all(&root).expect("source");
    let prior = temp.path().join("prior.json");
    let output = temp.path().join("result.json");
    let file = root.join("chapter.md");
    let checker = AsyncLinkChecker::with_timeout(Duration::from_secs(1)).expect("client");
    let scope = Scope::default();
    let first = format!(
        "[old](http://{host}/old) [slow](http://{host}/known) [fixed](http://{host}/changed)"
    );
    fs::write(&file, &first).expect("baseline chapter");
    let skipped = root.join("invalid.md");
    fs::write(&skipped, format!("[old](http://{host}/old)")).expect("second source");
    assert_eq!(
        run(&root, &prior, None, &scope, &checker)
            .await
            .expect("baseline"),
        2
    );
    let secret = format!("http://user:password@{host}/gone?token=hidden");
    let second = format!(
        "\n{first}\n\n[a]({secret}#one) [b]({secret}#two)\n\n[ok](http://{host}/redirect) [403](http://{host}/private) [429](http://{host}/limited) [503](http://{host}/down)"
    );
    fs::write(&file, &second).expect("changed chapter");
    fs::write(root.join("invalid.md"), [255]).expect("invalid UTF-8");
    let code = run(&root, &output, Some(&prior), &scope, &checker)
        .await
        .expect("report");
    stop.store(true, Ordering::Release);
    let counts = server.join().expect("fixture");
    assert_eq!(code, 4);
    let json = fs::read_to_string(&output).expect("JSON");
    for sensitive in ["password", "user:", "hidden", "token=", "#one", "#two"] {
        assert!(!json.contains(sensitive));
    }
    assert_eq!(fs::read_to_string(&file).expect("unchanged"), second);
    let report: Report = serde_json::from_str(&json).expect("report");
    for key in ["new", "known", "recovered"] {
        assert_eq!(report.counts.get(key), Some(&1));
    }
    assert!(report.skipped.contains("invalid.md"));
    assert!(
        report
            .changes
            .unverified
            .values()
            .any(|files| files.contains("invalid.md"))
    );
    assert!(
        report
            .changes
            .unverified
            .values()
            .any(|files| files.contains("chapter.md"))
    );
    assert_eq!(report.counts.get("unverified"), Some(&2));
    let gone = report
        .destinations
        .values()
        .find(|row| row.status == Some(410))
        .expect("gone");
    let locations = gone.sources.get("chapter.md").expect("chapter");
    assert_eq!(locations.len(), 2);
    assert!(locations.iter().all(|position| position.line == 4));
    assert!(
        report
            .destinations
            .values()
            .any(|row| row.display.ends_with("/redirect") && row.status == Some(200))
    );
    assert!(
        report
            .destinations
            .values()
            .any(|row| row.category == Category::Restricted)
    );
    assert!(report.destinations.values().any(|row| row.status.is_none()));
    for path in ["/limited", "/down"] {
        assert_eq!(counts.get(path), Some(&8));
    }
    assert_eq!(counts.get("/gone?token=hidden"), Some(&2));
    assert_eq!(
        serde_json::to_string_pretty(&report).expect("ordered"),
        json.trim_end()
    );
}

/// Reject unsafe paths and incompatible baselines before issuing any requests.
#[tokio::test]
async fn protects_source_and_baseline_and_distinguishes_incomplete_scan() {
    let temp = tempfile::tempdir().expect("workspace");
    let root = temp.path().join("src");
    fs::create_dir_all(&root).expect("source directory");
    let file = root.join("text.md");
    fs::write(&file, [255]).expect("invalid chapter");
    let scope = Scope::default();
    let output = temp.path().join("report.json");
    let alias = temp.path().join("alias.json");
    fs::hard_link(&file, &alias).expect("hard link");
    for path in [&file, &alias, &root.join("new.json")] {
        review(&root, path, None, &scope)
            .await
            .expect_err("reject unsafe output or incompatible baseline");
    }
    review(&root, &output, Some(&file), &scope)
        .await
        .expect_err("reject unsafe output or incompatible baseline");
    assert!(!output.exists());
    assert_eq!(
        review(&root, &output, None, &scope).await.expect("report"),
        3
    );
    review(&root, &output, None, &scope)
        .await
        .expect_err("reject unsafe output or incompatible baseline");
    assert_eq!(fs::read(&file).expect("unchanged"), [255]);
}
