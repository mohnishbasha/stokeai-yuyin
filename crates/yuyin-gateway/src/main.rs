//! Yuyin gateway entry point.
//!
//! `serve` answers `/healthz` and the `/v1` catalogue and normalise endpoints. The speech
//! endpoints arrive with the rest of Sprint 3.

#![forbid(unsafe_code)]

mod admission;
mod auth;
mod config;
mod drain;
mod errors;
mod metrics;
#[cfg(test)]
mod openapi_contract;
mod ratelimit;
mod rest;
mod speech;
mod usage;
mod voices;
mod ws;

use std::future::Future;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;
use yuyin_engine::fake::FakeEngine;
use yuyin_engine::pool::WorkerPool;
use yuyin_engine::registry::VoiceRegistry;
use yuyin_gateway::pipeline::{Pipeline, PipelineConfig};

/// Version and commit reported by `--version` (`YUYIN_GIT_SHA` is set at build time).
const LONG_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("YUYIN_GIT_SHA"), ")");

#[derive(Debug, Parser)]
#[command(name = "yuyin-gateway", version = LONG_VERSION, about = "Yuyin speech gateway")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the HTTP server (default).
    Serve(config::ServeConfig),
    /// Probe `/readyz` on the local server (port from `--bind` or `YUYIN_BIND`) and exit non-zero
    /// unless it answers 200.
    /// Used as the container health check because the image has no shell or curl.
    Healthcheck(config::ServeConfig),
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    let cli = Cli::parse();
    if let Some(Command::Healthcheck(cfg)) = &cli.command {
        return healthcheck(cfg.bind).await;
    }
    let shutdown = shutdown_signal()?;
    run(cli, shutdown).await
}

/// Seconds to wait for the health probe before reporting failure.
const HEALTHCHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Path the health check requests: readiness, so a draining or unwarmed node is unhealthy.
const HEALTHCHECK_PATH: &str = "/readyz";

/// Requests `/readyz` from the server bound to `bind` and succeeds only on a 200 response.
/// A wildcard bind address (0.0.0.0 or ::) is probed through loopback.
async fn healthcheck(bind: std::net::SocketAddr) -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut target = bind;
    if target.ip().is_unspecified() {
        target.set_ip(match target {
            std::net::SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
            std::net::SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
        });
    }
    let probe = async {
        let mut stream = tokio::net::TcpStream::connect(target).await?;
        stream
            .write_all(
                format!(
                    "GET {HEALTHCHECK_PATH} HTTP/1.1\r\nHost: healthcheck\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await?;
        anyhow::Ok(response)
    };
    let response = tokio::time::timeout(HEALTHCHECK_TIMEOUT, probe).await??;
    anyhow::ensure!(
        response.starts_with("HTTP/1.1 200"),
        "unhealthy: {}",
        response.lines().next().unwrap_or("empty response")
    );
    Ok(())
}

/// Logs to stderr, filtered by `RUST_LOG` (default `info`). A second call is a no-op.
fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .try_init();
}

/// Binds the configured address and serves until `shutdown` resolves.
async fn run(cli: Cli, shutdown: impl Future<Output = ()> + Send + 'static) -> anyhow::Result<()> {
    let cfg = serve_config(cli);
    let (state, pool) = load_state(&cfg)?;
    let listener = TcpListener::bind(cfg.bind).await?;
    let served = serve(listener, state, shutdown, cfg.drain_timeout()).await;
    if let Some(pool) = pool {
        // Joins the worker threads, so it must not run on the async runtime.
        let _ = tokio::task::spawn_blocking(move || pool.shutdown()).await;
    }
    served
}

/// Builds the handler state: the voice catalogue (empty when the file is absent, as in the
/// image, which ships no `config/`; an invalid file is an error) and the key verifier (the dev
/// key shim when it applies, otherwise nothing is accepted) and the synthesis engine.
///
/// `YUYIN_ENGINE=fake` starts a worker pool on `FakeEngine` and is refused outside dev, so a
/// deployment can never serve sine sweeps as speech. In dev it also lets `fake-` voices be
/// spoken. `onnx` starts no pool until S3-T01: `/v1/speech` answers 503 `engine_unavailable`.
/// The returned pool must be shut down after the server stops.
fn load_state(cfg: &config::ServeConfig) -> anyhow::Result<(rest::AppState, Option<WorkerPool>)> {
    let voices = if cfg.voices_file.exists() {
        VoiceRegistry::load(&cfg.voices_file, &cfg.licences_dir)?
    } else {
        tracing::warn!(path = %cfg.voices_file.display(), "voice catalogue not found, serving none");
        VoiceRegistry::default()
    };
    let verifier = auth::dev_verifier_from_env().unwrap_or_else(|| Arc::new(auth::DenyAll));
    let state = rest::AppState::new(voices, &cfg.public_base_url, verifier)
        .with_max_text_chars(cfg.max_text_chars)
        .with_admission(admission::Admission::from_config(cfg)?);
    match cfg.engine_kind() {
        config::EngineKind::Fake => {
            anyhow::ensure!(
                cfg.is_dev(),
                "YUYIN_ENGINE=fake is only allowed with YUYIN_ENV=dev"
            );
            let pool = WorkerPool::start(Arc::new(FakeEngine::default()), cfg.pool_config()?)?;
            let pipeline = Pipeline::new(pool.handle().clone(), PipelineConfig::default());
            tracing::info!(engine = "fake", "synthesis engine started");
            Ok((
                state.with_pipeline(pipeline).with_dev_voices(true),
                Some(pool),
            ))
        }
        config::EngineKind::Onnx => {
            tracing::warn!("the onnx engine is not available yet; /v1/speech answers 503");
            Ok((state, None))
        }
    }
}

/// How long open connections get to close once a drain has finished, before the process stops
/// waiting for them.
const CONNECTION_CLOSE_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Serves the router on `listener`. When `shutdown` resolves the node drains (S3-T10): the
/// listener stays open while `/readyz` answers 503 and new streams are refused, up to
/// `drain_timeout` for the active ones. Only then does the server stop accepting and close.
///
/// Axum's own graceful shutdown starts when the future handed to it resolves, and from then on
/// it refuses connections, so the whole drain runs inside that future. It also cannot see
/// upgraded `WebSockets`; the admission slots, which every stream holds, are what the drain counts.
async fn serve(
    listener: TcpListener,
    state: rest::AppState,
    shutdown: impl Future<Output = ()> + Send + 'static,
    drain_timeout: std::time::Duration,
) -> anyhow::Result<()> {
    tracing::info!(bind = %listener.local_addr()?, version = LONG_VERSION, "gateway listening");
    let drain = state.drain.clone();
    let admission = state.admission.clone();
    let (drained_tx, drained_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown_done = async move {
        shutdown.await;
        let active = || admission.as_ref().map_or(0, |a| a.snapshot().active);
        tracing::info!(
            streams = active(),
            timeout_secs = drain_timeout.as_secs(),
            "draining: readiness is now 503 and no new streams are admitted"
        );
        match drain.drain(active, drain_timeout).await {
            drain::DrainOutcome::Completed => tracing::info!("drain complete"),
            drain::DrainOutcome::Cut { streams } => {
                tracing::warn!(streams, "drain ended with streams cut");
            }
        }
        let _ = drained_tx.send(());
    };
    let app = axum::serve(listener, rest::router(state)).with_graceful_shutdown(shutdown_done);
    tokio::select! {
        result = app => result?,
        () = async {
            if drained_rx.await.is_ok() {
                tokio::time::sleep(CONNECTION_CLOSE_GRACE).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => tracing::warn!("connections still open after the drain, exiting"),
    }
    Ok(())
}

/// `serve` is the default subcommand.
fn serve_config(cli: Cli) -> config::ServeConfig {
    match cli.command {
        Some(Command::Serve(cfg) | Command::Healthcheck(cfg)) => cfg,
        None => config::ServeConfig::parse_from(["serve"]),
    }
}

/// Registers the Ctrl-C and SIGTERM handlers now and returns a future that resolves on
/// either. `serve` turns the signal into a drain.
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()>> {
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    Ok(async move {
        let ctrl_c = async {
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        #[cfg(unix)]
        let term = async move {
            term.recv().await;
        };
        #[cfg(not(unix))]
        let term = std::future::pending::<()>();
        tokio::select! {
            () = ctrl_c => {},
            () = term => {},
        }
        tracing::info!("shutdown signal received");
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

    #[test]
    fn test_main_version_includes_package_version() {
        assert!(LONG_VERSION.starts_with(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn test_main_cli_no_subcommand_parses() {
        let cli = Cli::try_parse_from(["yuyin-gateway"]).unwrap();
        assert!(cli.command.is_none());
    }

    #[test]
    fn test_main_serve_config_no_subcommand_uses_default_bind() {
        let cli = Cli::try_parse_from(["yuyin-gateway"]).unwrap();
        assert_eq!(serve_config(cli).bind.to_string(), config::DEFAULT_BIND);
    }

    #[test]
    fn test_main_serve_config_bind_flag_overrides_default() {
        let cli = Cli::try_parse_from(["yuyin-gateway", "serve", "--bind", "127.0.0.1:9"]).unwrap();
        assert_eq!(serve_config(cli).bind.to_string(), "127.0.0.1:9");
    }

    #[tokio::test]
    async fn test_main_serve_healthz_then_shutdown_returns_ok() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(
            listener,
            rest::test_support::state(),
            async {
                let _ = rx.await;
            },
            TEST_DRAIN_TIMEOUT,
        ));
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        tx.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_main_healthcheck_healthy_server_returns_ok() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(
            listener,
            rest::test_support::state(),
            async {
                let _ = rx.await;
            },
            TEST_DRAIN_TIMEOUT,
        ));
        healthcheck(addr).await.unwrap();
        tx.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_main_healthcheck_wildcard_bind_probes_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(
            listener,
            rest::test_support::state(),
            async {
                let _ = rx.await;
            },
            TEST_DRAIN_TIMEOUT,
        ));
        healthcheck(std::net::SocketAddr::from(([0, 0, 0, 0], port)))
            .await
            .unwrap();
        tx.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_main_healthcheck_wildcard_v6_bind_targets_v6_loopback() {
        // Nothing listens on the port, so the probe fails; the point is that it does not hang.
        let bind = std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 1));
        assert!(healthcheck(bind).await.is_err());
    }

    #[tokio::test]
    async fn test_main_healthcheck_nothing_listening_returns_error() {
        let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = taken.local_addr().unwrap();
        drop(taken);
        assert!(healthcheck(addr).await.is_err());
    }

    #[tokio::test]
    async fn test_main_healthcheck_non_200_returns_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 64];
            let _ = conn.read(&mut buf).await;
            conn.write_all(b"HTTP/1.1 503 Service Unavailable\r\n\r\n")
                .await
                .unwrap();
        });
        let err = healthcheck(addr).await.unwrap_err();
        assert!(err.to_string().contains("503"), "{err}");
    }

    #[tokio::test]
    async fn test_main_healthcheck_silent_server_returns_error() {
        use tokio::io::AsyncReadExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 64];
            let _ = conn.read(&mut buf).await;
        });
        let err = healthcheck(addr).await.unwrap_err();
        assert!(err.to_string().contains("empty response"), "{err}");
    }

    /// Serves one canned response per connection, recording the request line.
    async fn stub_server(
        status_line: &'static str,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let n = conn.read(&mut buf).await.unwrap();
            conn.write_all(format!("{status_line}\r\n\r\n").as_bytes())
                .await
                .unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn test_main_healthcheck_notready_exitsnonzero() {
        // unit_gateway_healthcheck_notready_exitsnonzero: a 503 from /readyz is an error,
        // which `main` turns into a non-zero exit status.
        let (addr, request) = stub_server("HTTP/1.1 503 Service Unavailable").await;
        assert!(healthcheck(addr).await.is_err());
        assert!(request.await.unwrap().starts_with("GET /readyz "));
    }

    #[tokio::test]
    async fn test_main_healthcheck_ready_requests_readyz_returns_ok() {
        let (addr, request) = stub_server("HTTP/1.1 200 OK").await;
        healthcheck(addr).await.unwrap();
        assert!(request.await.unwrap().starts_with("GET /readyz "));
    }

    #[test]
    fn test_main_cli_healthcheck_subcommand_parses_bind() {
        let cli =
            Cli::try_parse_from(["yuyin-gateway", "healthcheck", "--bind", "127.0.0.1:9"]).unwrap();
        assert_eq!(serve_config(cli).bind.to_string(), "127.0.0.1:9");
    }

    #[tokio::test]
    async fn test_main_run_shutdown_ready_returns_ok() {
        init_tracing();
        init_tracing();
        let cli = Cli::try_parse_from([
            "yuyin-gateway",
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--capacity-streams",
            "1",
        ])
        .unwrap();
        run(cli, std::future::ready(())).await.unwrap();
    }

    #[tokio::test]
    async fn test_main_run_address_in_use_returns_error() {
        let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = taken.local_addr().unwrap().to_string();
        let cli = Cli::try_parse_from(["yuyin-gateway", "serve", "--bind", &addr]).unwrap();
        assert!(run(cli, std::future::pending()).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_main_shutdown_signal_sigterm_resolves() {
        let shutdown = shutdown_signal().unwrap();
        let status = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        tokio::time::timeout(std::time::Duration::from_secs(5), shutdown)
            .await
            .unwrap();
    }
}
