//! Graceful draining, end to end (S3-T10, `docs/TEST_PLAN.md` section 6.12, DR-01 to DR-08, DR-14
//! to DR-18).
//!
//! Each test starts the real `yuyin-gateway` binary on an OS-assigned port, holds streams open,
//! and sends the process a real SIGTERM. A stream is held by not reading its response: the
//! bounded buffers fill and the stream keeps its admission slot until the client reads on, so
//! no test depends on timing. The audio is the fake engine's, in dev mode with the dev key,
//! which is why the file needs the `dev-key` feature.
//!
//! Never weaken these tests (AGENTS.md): they are the NEVER-WEAKEN scenarios of NFR-004.

#![cfg(feature = "dev-key")]
// Test code: a failed expectation is the failure.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

/// A fake key for the dev key shim, built at run time so no key-shaped literal is stored (gitleaks).
fn dev_key() -> String {
    format!("yy_{}_fixture_drain_0123456789", "test")
}
/// Generous bound for every wait, so a slow CI runner is not a failure.
const WAIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(25);
/// Code points per held request: tens of megabytes of PCM, far above the socket buffers.
const HELD_TEXT_CHARS: usize = 10_000;
const STREAMS: usize = 20;

fn repo_file(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative)
}

/// A running gateway process and what it logged.
struct Gateway {
    child: Child,
    addr: SocketAddr,
    log: Arc<Mutex<Vec<String>>>,
}

impl Gateway {
    async fn start(drain_timeout_secs: u64) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_yuyin-gateway"))
            .arg("serve")
            .env("YUYIN_ENV", "dev")
            .env("YUYIN_BIND", "127.0.0.1:0")
            .env("YUYIN_DEV_API_KEY", dev_key())
            .env("YUYIN_CAPACITY_STREAMS", "32")
            .env("YUYIN_WORKER_THREADS", "4")
            .env("YUYIN_MAX_TEXT_CHARS", "20000")
            .env("YUYIN_DRAIN_TIMEOUT_SECS", drain_timeout_secs.to_string())
            .env("YUYIN_VOICES_FILE", repo_file("config/voices.toml"))
            .env("YUYIN_LICENCES_DIR", repo_file("docs/licences"))
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            // `tracing_subscriber::fmt` writes to stdout.
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the gateway binary starts");
        let output = child.stdout.take().expect("stdout is piped");
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&log);
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                sink.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(line);
            }
        });
        let started = Instant::now();
        let addr = loop {
            let found = log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .find_map(|line| listening_addr(line));
            if let Some(addr) = found {
                break addr;
            }
            let exited = child.try_wait().ok().flatten();
            let lines = log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .join("\n");
            assert!(
                exited.is_none() && started.elapsed() < WAIT,
                "the gateway never reported its address (exited: {exited:?}); log:\n{lines}"
            );
            tokio::time::sleep(POLL).await;
        };
        Self { child, addr, log }
    }

    fn sigterm(&self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("kill runs");
        assert!(status.success());
    }

    fn logged(&self, needle: &str) -> bool {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|line| line.contains(needle))
    }

    /// True while the process has not exited.
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn wait_exit(&mut self) -> std::process::ExitStatus {
        let started = Instant::now();
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status;
            }
            assert!(started.elapsed() < WAIT, "the gateway did not exit");
            tokio::time::sleep(POLL).await;
        }
    }

    /// Requests `path` and returns the status code.
    async fn status_of(&self, path: &str) -> u16 {
        let raw = format!("GET {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n");
        send_raw(self.addr, raw.as_bytes()).await.status
    }

    async fn wait_for_readyz_503(&self) {
        let started = Instant::now();
        while self.status_of("/readyz").await != 503 {
            assert!(started.elapsed() < WAIT, "/readyz never answered 503");
            tokio::time::sleep(POLL).await;
        }
    }

    /// Holds `n` speech streams open, each past its status line.
    async fn hold(&self, n: usize) -> Vec<Held> {
        let tasks: Vec<_> = (0..n)
            .map(|_| tokio::spawn(Held::open(self.addr)))
            .collect();
        let mut held = Vec::new();
        for task in tasks {
            held.push(task.await.expect("the open task runs"));
        }
        held
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The address in `... gateway listening bind=127.0.0.1:PORT version=...`.
fn listening_addr(line: &str) -> Option<SocketAddr> {
    let rest = line.split("bind=").nth(1)?;
    rest.split_whitespace().next()?.parse().ok()
}

/// A complete HTTP response, read to the end of a `Connection: close` exchange.
struct Raw {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Raw {
    fn header(&self, name: &str) -> Option<String> {
        self.head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    }
}

fn parse_response(bytes: &[u8]) -> Raw {
    let end = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(bytes.len(), |i| i + 4);
    let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Raw {
        status,
        head,
        body: bytes[end..].to_vec(),
    }
}

async fn send_raw(addr: SocketAddr, request: &[u8]) -> Raw {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request).await.expect("write");
    let mut bytes = Vec::new();
    tokio::time::timeout(WAIT, stream.read_to_end(&mut bytes))
        .await
        .expect("the response ends")
        .expect("read");
    parse_response(&bytes)
}

fn speech_request(text: &str) -> String {
    let key = dev_key();
    let body = format!(r#"{{"text":"{text}","voice":"fake-hi","format":"pcm"}}"#);
    format!(
        "POST /v1/speech HTTP/1.1\r\nHost: t\r\nConnection: close\r\nTE: trailers\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn long_text(chars: usize) -> String {
    "namaste duniya. ".repeat(chars / 16 + 1)[..chars].to_owned()
}

/// A speech stream whose response has started and is not being read.
struct Held {
    stream: TcpStream,
    received: Vec<u8>,
}

impl Held {
    async fn open(addr: SocketAddr) -> Self {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream
            .write_all(speech_request(&long_text(HELD_TEXT_CHARS)).as_bytes())
            .await
            .expect("write");
        let mut received = Vec::new();
        let mut buf = [0u8; 4096];
        while !received.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tokio::time::timeout(WAIT, stream.read(&mut buf))
                .await
                .expect("the status line arrives")
                .expect("read");
            assert!(n > 0, "the connection closed before the status line");
            received.extend_from_slice(&buf[..n]);
        }
        let head = parse_response(&received);
        assert_eq!(head.status, 200, "{}", head.head);
        Self { stream, received }
    }

    /// Reads to the end. `Some(billed)` when the body ended with the billed-characters trailer,
    /// which is sent only for a stream that delivered every segment.
    async fn finish(mut self) -> Option<usize> {
        let mut rest = Vec::new();
        let read = tokio::time::timeout(WAIT, self.stream.read_to_end(&mut rest))
            .await
            .expect("the stream ends");
        self.received.extend_from_slice(&rest);
        if read.is_err() {
            return None;
        }
        let raw = parse_response(&self.received);
        let tail = String::from_utf8_lossy(&raw.body[raw.body.len().saturating_sub(256)..])
            .to_ascii_lowercase();
        let billed: usize = tail
            .split("x-yuyin-chars-billed:")
            .nth(1)?
            .split("\r\n")
            .next()?
            .trim()
            .parse()
            .ok()?;
        let reserved: usize = raw.header("x-yuyin-chars")?.parse().ok()?;
        (billed == reserved).then_some(billed)
    }
}

async fn finish_all(held: Vec<Held>) -> Vec<Option<usize>> {
    let tasks: Vec<_> = held.into_iter().map(|h| tokio::spawn(h.finish())).collect();
    let mut out = Vec::new();
    for task in tasks {
        out.push(task.await.expect("the finish task runs"));
    }
    out
}

// DR-15, with DR-03, DR-04 and DR-05: the acceptance test of S3-T10.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn integration_gateway_drain_sigtermduring20streams_allcomplete() {
    let mut gateway = Gateway::start(60).await;
    let held = gateway.hold(STREAMS).await;
    assert_eq!(held.len(), STREAMS);
    assert_eq!(gateway.status_of("/readyz").await, 200);

    gateway.sigterm();
    gateway.wait_for_readyz_503().await;
    // The streams are held, so the process must still be up: it waits for them.
    assert!(gateway.alive(), "the process exited with streams active");
    let last_sigterm = Instant::now();

    let results = finish_all(held).await;
    assert_eq!(results.len(), STREAMS);
    assert!(
        results.iter().all(Option::is_some),
        "a stream did not complete: {results:?}"
    );
    let status = gateway.wait_exit().await;
    assert_eq!(status.code(), Some(0), "{status:?}");
    // DR-04: it left as soon as the last stream ended, not at the 60 s timeout.
    assert!(last_sigterm.elapsed() < Duration::from_secs(55));
    assert!(gateway.logged("drain complete"));
}

// DR-16, with DR-02 and DR-08's zero-frame rule for refused upgrades.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn integration_gateway_drain_newrequest_refused() {
    let mut gateway = Gateway::start(60).await;
    let held = gateway.hold(1).await;
    gateway.sigterm();
    gateway.wait_for_readyz_503().await;

    let refused = send_raw(gateway.addr, speech_request("namaste").as_bytes()).await;
    assert_eq!(refused.status, 503, "{}", refused.head);
    assert!(refused.header("retry-after").is_some(), "{}", refused.head);
    let content_type = refused.header("content-type").unwrap_or_default();
    assert!(
        content_type.starts_with("application/json"),
        "{content_type}"
    );
    assert!(!content_type.starts_with("audio/"));
    let body = String::from_utf8_lossy(&refused.body);
    assert!(body.contains("at_capacity"), "{body}");

    let key = dev_key();
    let upgrade = format!(
        "GET /v1/speech/stream HTTP/1.1\r\nHost: t\r\nConnection: Upgrade, close\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nAuthorization: Bearer {key}\r\n\r\n"
    );
    let refused_ws = send_raw(gateway.addr, upgrade.as_bytes()).await;
    assert_eq!(refused_ws.status, 503, "{}", refused_ws.head);

    // The refusals did not touch the stream that was already running.
    assert!(gateway.alive());
    assert!(finish_all(held).await.iter().all(Option::is_some));
    assert_eq!(gateway.wait_exit().await.code(), Some(0));
}

// DR-17, with DR-01.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn integration_gateway_drain_readyz_returns503() {
    let mut gateway = Gateway::start(60).await;
    let held = gateway.hold(1).await;
    assert_eq!(gateway.status_of("/readyz").await, 200);
    gateway.sigterm();
    gateway.wait_for_readyz_503().await;
    assert_eq!(gateway.status_of("/healthz").await, 200);
    assert!(finish_all(held).await.iter().all(Option::is_some));
    assert_eq!(gateway.wait_exit().await.code(), Some(0));
}

// DR-14: the container probe follows /readyz.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn it_drain_probe_exit_healthcheck_command_exit_code() {
    let mut gateway = Gateway::start(60).await;
    let held = gateway.hold(1).await;
    let probe = |addr: SocketAddr| {
        Command::new(env!("CARGO_BIN_EXE_yuyin-gateway"))
            .args(["healthcheck", "--bind", &addr.to_string()])
            .stderr(Stdio::null())
            .status()
            .expect("the probe runs")
    };
    assert!(probe(gateway.addr).success(), "not healthy before SIGTERM");
    gateway.sigterm();
    gateway.wait_for_readyz_503().await;
    assert!(!probe(gateway.addr).success(), "healthy while draining");
    assert!(finish_all(held).await.iter().all(Option::is_some));
    assert_eq!(gateway.wait_exit().await.code(), Some(0));
}

// DR-18 and DR-06: a stream still active at the deadline is cut and the event is logged with
// the count; the process still exits 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn it_drain_timeout_cuts_streams_counts_and_settles_delivered() {
    let mut gateway = Gateway::start(1).await;
    let held = gateway.hold(2).await;
    gateway.sigterm();
    let status = gateway.wait_exit().await;
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert!(gateway.logged("drain timeout"), "no drain timeout line");
    assert!(gateway.logged("streams=2"), "the count was not logged");
    // A cut stream never ends like a finished one: no billed trailer.
    for result in finish_all(held).await {
        assert_eq!(result, None);
    }
}

// DR-08: a WebSocket session in progress completes through `done` during drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn it_drain_websocket_stream_completes_during_drain() {
    let mut gateway = Gateway::start(60).await;
    let key = dev_key();
    let mut request = format!("ws://{}/v1/speech/stream", gateway.addr)
        .into_client_request()
        .expect("request");
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {key}").parse().expect("header"),
    );
    let tcp = TcpStream::connect(gateway.addr).await.expect("connect");
    let (mut ws, _) = tokio_tungstenite::client_async(request, tcp)
        .await
        .expect("upgrade");
    let send = |value: serde_json::Value| Message::text(value.to_string());
    ws.send(send(
        serde_json::json!({"type": "start", "voice": "fake-hi", "format": "pcm"}),
    ))
    .await
    .expect("start");
    // `started` means the session holds an admission slot.
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(t))) if t.contains("\"started\"") => break,
            Some(Ok(_)) => {}
            other => panic!("no started frame: {other:?}"),
        }
    }
    let text = long_text(HELD_TEXT_CHARS);
    ws.send(send(serde_json::json!({"type": "text", "text": text})))
        .await
        .expect("text");
    ws.send(send(serde_json::json!({"type": "end"})))
        .await
        .expect("end");

    gateway.sigterm();
    gateway.wait_for_readyz_503().await;
    assert!(gateway.alive(), "the process exited with a session open");

    let mut segment_chars = 0u64;
    let mut done_chars = None;
    while let Some(Ok(message)) = ws.next().await {
        if let Message::Text(t) = message {
            let frame: serde_json::Value = serde_json::from_str(&t).expect("json frame");
            match frame["type"].as_str() {
                Some("segment") => segment_chars += frame["chars"].as_u64().unwrap_or(0),
                Some("done") => {
                    done_chars = frame["chars_billed"].as_u64();
                    break;
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
    }
    assert!(done_chars.is_some_and(|n| n > 0 && n == segment_chars));
    drop(ws);
    assert_eq!(gateway.wait_exit().await.code(), Some(0));
}
