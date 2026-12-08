//! Resume and unstable-connection tests.
//!
//! These run against a local server that misbehaves on purpose: it drops
//! connections mid-transfer, refuses ranges, or answers with an empty body.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use ytgrab::download::Downloader;

/// The bytes the fake server serves.
fn payload() -> Vec<u8> {
    (0..2 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect()
}

#[derive(Clone, Copy)]
enum Behaviour {
    /// Behave.
    Normal,
    /// Kill every n-th connection after a short burst.
    DropEvery(usize),
    /// Answer 416 for ranges that start at or beyond this offset.
    Reject416From(u64),
    /// Answer 206 with no body at all.
    EmptyBody,
    /// Answer 403 for ranges that start at or beyond this offset.
    ForbiddenFrom(u64),
}

struct FlakyServer {
    addr: SocketAddr,
    requests: Arc<AtomicUsize>,
}

async fn start_server(behaviour: Behaviour) -> FlakyServer {
    let data = payload();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));

    let counter = Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                continue;
            };
            let data = data.clone();
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                handle(&mut socket, &data, n, behaviour).await;
            });
        }
    });

    FlakyServer { addr, requests }
}

async fn handle(
    socket: &mut tokio::net::TcpStream,
    data: &[u8],
    request_number: usize,
    behaviour: Behaviour,
) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while socket.read(&mut byte).await.unwrap_or(0) > 0 {
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
        if head.len() > 16 * 1024 {
            return;
        }
    }
    let head = String::from_utf8_lossy(&head).to_string();

    let range = head
        .lines()
        .find_map(|l| {
            let lower = l.to_ascii_lowercase();
            lower.strip_prefix("range:").map(|v| v.trim().to_string())
        })
        .and_then(|v| {
            v.strip_prefix("bytes=").and_then(|s| {
                let mut parts = s.split('-');
                let start = parts.next()?.trim().parse::<usize>().ok()?;
                let end = parts.next().and_then(|e| e.trim().parse::<usize>().ok());
                Some((start, end))
            })
        });

    let Some((start, end)) = range else {
        // No range header: googlevideo answers 403.
        let _ = socket
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await;
        let _ = socket.flush().await;
        return;
    };

    let total = data.len();
    let start = start.min(total);
    let end = end.unwrap_or(total - 1).min(total - 1);

    match behaviour {
        Behaviour::Reject416From(offset) if start as u64 >= offset => {
            let _ = socket
                .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n")
                .await;
            let _ = socket.flush().await;
            return;
        }
        Behaviour::ForbiddenFrom(offset) if start as u64 >= offset => {
            let _ = socket
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await;
            let _ = socket.flush().await;
            return;
        }
        Behaviour::EmptyBody => {
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: 0\r\nContent-Range: bytes {start}-{start}/{total}\r\n\r\n"
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.flush().await;
            return;
        }
        _ => {}
    }

    let header = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\nAccept-Ranges: bytes\r\n\r\n",
        end - start + 1
    );
    let _ = socket.write_all(header.as_bytes()).await;

    // Every n-th connection dies after a short burst.
    let drop_after = match behaviour {
        Behaviour::DropEvery(every) if every > 0 && request_number.is_multiple_of(every) => 64 * 1024,
        _ => usize::MAX,
    };

    let mut sent = 0;
    let mut body = &data[start..=end];
    while !body.is_empty() {
        let take = body.len().min(16 * 1024).min(drop_after.saturating_sub(sent));
        if take == 0 {
            break;
        }
        if socket.write_all(&body[..take]).await.is_err() {
            return;
        }
        body = &body[take..];
        sent += take;
    }
    let _ = socket.flush().await;
    let _ = socket.shutdown().await;
}

fn temp_path(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ytgrab-test-{name}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    dir.join("video.mp4")
}

#[tokio::test]
async fn resumes_when_the_server_keeps_dropping_the_connection() {
    let server = start_server(Behaviour::DropEvery(3)).await;
    let dest = temp_path("flaky");
    let _ = std::fs::remove_file(&dest);
    let _ = std::fs::remove_file(dest.with_extension("mp4.part"));

    let downloader = Downloader::new("ytgrab-test").unwrap();
    let bar = indicatif::ProgressBar::hidden();
    let url = format!("http://{}/videoplayback", server.addr);

    let written = downloader
        .download(&url, &dest, &bar, Some(payload().len() as u64), 1, 137)
        .await
        .expect("the download should survive dropped connections");

    let got = std::fs::read(&dest).unwrap();
    assert_eq!(got.len(), payload().len(), "the file should be complete");
    assert_eq!(got, payload(), "the bytes should be in order");
    assert!(written > 0);
    assert!(
        server.requests.load(Ordering::SeqCst) > 1,
        "the client should have reconnected"
    );
}

#[tokio::test]
async fn always_sends_a_range_header() {
    // The server answers 403 to any request without a range header, the way
    // googlevideo does. The download has to work anyway.
    let server = start_server(Behaviour::Normal).await;
    let dest = temp_path("norange");
    let _ = std::fs::remove_file(&dest);

    let downloader = Downloader::new("ytgrab-test").unwrap();
    let bar = indicatif::ProgressBar::hidden();
    let url = format!("http://{}/videoplayback", server.addr);

    downloader
        .download(&url, &dest, &bar, Some(payload().len() as u64), 1, 137)
        .await
        .expect("the download should work");

    assert_eq!(std::fs::read(&dest).unwrap(), payload());
}

#[tokio::test]
async fn picks_up_where_a_previous_run_stopped() {
    let server = start_server(Behaviour::Normal).await;
    let dest = temp_path("resume");
    let _ = std::fs::remove_file(&dest);

    // Pretend a previous run got half way.
    let part = dest.with_extension("mp4.part");
    let data = payload();
    let half = data.len() / 2;
    std::fs::write(&part, &data[..half]).unwrap();

    let downloader = Downloader::new("ytgrab-test").unwrap();
    let bar = indicatif::ProgressBar::hidden();
    let url = format!("http://{}/videoplayback", server.addr);

    downloader
        .download(&url, &dest, &bar, Some(data.len() as u64), 1, 137)
        .await
        .expect("the download should resume");

    let got = std::fs::read(&dest).unwrap();
    assert_eq!(got, data, "the resumed file should match byte for byte");
    assert!(!part.exists(), "the partial file should be cleaned up");
}

#[tokio::test]
async fn parallel_segments_produce_the_same_bytes() {
    let server = start_server(Behaviour::Normal).await;
    let sequential = temp_path("seq");
    let parallel = temp_path("par");
    let _ = std::fs::remove_file(&sequential);
    let _ = std::fs::remove_file(&parallel);

    let downloader = Downloader::new("ytgrab-test").unwrap();
    let bar = indicatif::ProgressBar::hidden();
    let url = format!("http://{}/videoplayback", server.addr);

    downloader
        .download(&url, &sequential, &bar, Some(payload().len() as u64), 1, 137)
        .await
        .unwrap();
    downloader
        .download(&url, &parallel, &bar, Some(payload().len() as u64), 8, 137)
        .await
        .unwrap();

    assert_eq!(
        std::fs::read(&sequential).unwrap(),
        std::fs::read(&parallel).unwrap(),
        "parallel and sequential downloads must be identical"
    );
}

#[tokio::test]
async fn a_changed_fragment_count_does_not_corrupt_the_file() {
    let server = start_server(Behaviour::Normal).await;
    let dest = temp_path("layout");
    let _ = std::fs::remove_file(&dest);
    let part = dest.with_extension("mp4.part");

    // Leftovers from a run that used four fragments, with a matching layout.
    let data = payload();
    let span = data.len().div_ceil(4);
    for i in 0..4 {
        let start = i * span;
        let end = ((i + 1) * span).min(data.len());
        std::fs::write(part.with_extension(format!("mp4.part.seg{i}")), &data[start..end]).unwrap();
    }
    std::fs::write(
        part.with_extension("mp4.part.layout"),
        format!("4 {}", data.len()),
    )
    .unwrap();

    let downloader = Downloader::new("ytgrab-test").unwrap();
    let bar = indicatif::ProgressBar::hidden();
    let url = format!("http://{}/videoplayback", server.addr);

    // Now download with two fragments: the old segments are not valid for
    // this layout and must be thrown away.
    downloader
        .download(&url, &dest, &bar, Some(data.len() as u64), 2, 137)
        .await
        .expect("the download should work");

    assert_eq!(
        std::fs::read(&dest).unwrap(),
        data,
        "reusing segments from another layout corrupts the file"
    );
}

#[tokio::test]
async fn a_416_is_an_error_and_keeps_the_old_file() {
    let data = payload();
    let server = start_server(Behaviour::Reject416From(data.len() as u64 / 2)).await;
    let dest = temp_path("r416");
    let _ = std::fs::remove_file(&dest);

    // A previous attempt got half way, so the next request starts where the
    // server refuses to serve.
    let part = dest.with_extension("mp4.part");
    std::fs::write(&part, &data[..data.len() / 2]).unwrap();

    let good = b"the previous good file".to_vec();
    std::fs::write(&dest, &good).unwrap();

    let downloader = Downloader::new("ytgrab-test").unwrap();
    let bar = indicatif::ProgressBar::hidden();
    let url = format!("http://{}/videoplayback", server.addr);

    let result = downloader
        .download(&url, &dest, &bar, Some(data.len() as u64), 1, 137)
        .await;

    assert!(result.is_err(), "416 must fail, not report success");
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        good,
        "a failed download must not overwrite the good file"
    );
}

#[tokio::test]
async fn an_empty_answer_does_not_loop_forever() {
    let server = start_server(Behaviour::EmptyBody).await;
    let dest = temp_path("empty");
    let _ = std::fs::remove_file(&dest);

    let downloader = Downloader::new("ytgrab-test").unwrap();
    let mut downloader = downloader;
    downloader.retries = 1;
    let bar = indicatif::ProgressBar::hidden();
    let url = format!("http://{}/videoplayback", server.addr);

    let result = tokio::time::timeout(
        Duration::from_secs(20),
        downloader.download(&url, &dest, &bar, Some(payload().len() as u64), 1, 137),
    )
    .await;

    let result = result.expect("the downloader must not hang on an empty answer");
    assert!(result.is_err(), "an empty answer is not a finished download");
}

#[tokio::test]
async fn a_refused_range_does_not_outlive_the_call() {
    // One segment is refused while the others are still going. When the call
    // returns, no task may still be writing: the lock is released here.
    let data = payload();
    let server = start_server(Behaviour::ForbiddenFrom(data.len() as u64 / 2)).await;
    let dest = temp_path("abandon");
    let _ = std::fs::remove_file(&dest);

    let downloader = Downloader::new("ytgrab-test").unwrap();
    let bar = indicatif::ProgressBar::hidden();
    let url = format!("http://{}/videoplayback", server.addr);

    let result = downloader
        .download(&url, &dest, &bar, Some(data.len() as u64), 4, 137)
        .await;
    assert!(result.is_err());

    // Nothing may write to the destination any more, and the lock must be
    // gone so a second run can start immediately.
    let part = dest.with_extension("mp4.part");
    let read_total = || -> u64 {
        let mut total = 0;
        if let Ok(entries) = std::fs::read_dir(part.parent().unwrap()) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("video.mp4.part") {
                    total += entry.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
        }
        total
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let first = read_total();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(first, read_total(), "a segment was still writing after the return");

    // The lock must be gone, so a second run starts immediately and, going
    // from zero on one connection, succeeds.
    let second = downloader
        .download(&url, &dest, &bar, Some(data.len() as u64), 1, 137)
        .await;
    assert!(
        second.is_ok(),
        "a second run should get past the lock: {:?}",
        second.err()
    );
    assert_eq!(std::fs::read(&dest).unwrap(), data);
}
