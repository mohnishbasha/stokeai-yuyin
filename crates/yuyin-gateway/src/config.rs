//! Gateway configuration read from the environment (ARCHITECTURE section 18).

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use yuyin_engine::pool::{PoolConfig, PoolError};

/// Default bind address for development (ARCHITECTURE section 18, `YUYIN_BIND`).
pub const DEFAULT_BIND: &str = "127.0.0.1:8080";

/// Default voice catalogue path (`YUYIN_VOICES_FILE`).
pub const DEFAULT_VOICES_FILE: &str = "config/voices.toml";

/// Default directory of licence evidence files (`YUYIN_LICENCES_DIR`).
pub const DEFAULT_LICENCES_DIR: &str = "docs/licences";

/// Default public base URL, used to build voice `sample_url` values (`YUYIN_PUBLIC_BASE_URL`).
pub const DEFAULT_PUBLIC_BASE_URL: &str = "http://127.0.0.1:8080";

/// `YUYIN_ENV` value of local development (ARCHITECTURE section 18).
pub const ENVIRONMENT_DEV: &str = "dev";

/// Worker threads in dev when `YUYIN_WORKER_THREADS` is unset (ARCHITECTURE section 18).
pub const DEV_WORKER_THREADS: usize = 2;

/// Default text limit in code points (`YUYIN_MAX_TEXT_CHARS`, ARCHITECTURE sections 11.1 and 18).
pub const DEFAULT_MAX_TEXT_CHARS: usize = yuyin_text::DEFAULT_MAX_CHARS;

/// Default capacity file (`YUYIN_CAPACITY_FILE`). Written by the benchmark harness only.
pub const DEFAULT_CAPACITY_FILE: &str = "config/capacity.toml";

/// Synthesis engine selected by `YUYIN_ENGINE` (ARCHITECTURE section 18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EngineKind {
    /// Deterministic fake engine. Dev only.
    Fake,
    /// ONNX engine (S3-T01; not built yet).
    Onnx,
}

/// Settings for `serve`. Each field is also read from its environment variable.
#[derive(Debug, Clone, Parser)]
pub struct ServeConfig {
    /// Address the public API listens on.
    #[arg(long, env = "YUYIN_BIND", default_value = DEFAULT_BIND)]
    pub bind: SocketAddr,
    /// Voice catalogue file. A missing file serves an empty catalogue; an invalid one stops
    /// start-up.
    #[arg(long, env = "YUYIN_VOICES_FILE", default_value = DEFAULT_VOICES_FILE)]
    pub voices_file: PathBuf,
    /// Directory holding the licence evidence each voice cites.
    #[arg(long, env = "YUYIN_LICENCES_DIR", default_value = DEFAULT_LICENCES_DIR)]
    pub licences_dir: PathBuf,
    /// Public base URL of this deployment, used for voice sample URLs.
    #[arg(long, env = "YUYIN_PUBLIC_BASE_URL", default_value = DEFAULT_PUBLIC_BASE_URL)]
    pub public_base_url: String,
    /// Deployment environment (`dev`, `stage`, `prod`).
    #[arg(long, env = "YUYIN_ENV")]
    pub environment: Option<String>,
    /// Synthesis engine. Unset means `fake` in dev and `onnx` elsewhere.
    #[arg(long, env = "YUYIN_ENGINE", value_enum)]
    pub engine: Option<EngineKind>,
    /// Synthesis worker threads. Unset means 2 in dev and one per core elsewhere.
    #[arg(long, env = "YUYIN_WORKER_THREADS")]
    pub worker_threads: Option<String>,
    /// Longest accepted REST text, in code points.
    #[arg(long, env = "YUYIN_MAX_TEXT_CHARS", default_value_t = DEFAULT_MAX_TEXT_CHARS)]
    pub max_text_chars: usize,
    /// Measured capacities by instance class (written by the benchmark harness, never by hand).
    #[arg(long, env = "YUYIN_CAPACITY_FILE", default_value = DEFAULT_CAPACITY_FILE)]
    pub capacity_file: PathBuf,
    /// Instance class that keys `capacity_file`.
    #[arg(long, env = "YUYIN_INSTANCE_CLASS")]
    pub instance_class: Option<String>,
    /// Concurrent streams admitted. Replaces the measured value, never above it. Unset means the
    /// measured value, or 8 in dev (ARCHITECTURE section 18).
    #[arg(long, env = "YUYIN_CAPACITY_STREAMS")]
    pub capacity_streams: Option<String>,
    /// Seconds to wait for active streams after SIGTERM. Unset means 5 in dev and 120 elsewhere
    /// (ARCHITECTURE section 18, PRD NFR-004).
    #[arg(long, env = "YUYIN_DRAIN_TIMEOUT_SECS", value_parser = clap::value_parser!(u64).range(1..))]
    pub drain_timeout_secs: Option<u64>,
}

impl ServeConfig {
    /// Whether `YUYIN_ENV` is `dev`.
    #[must_use]
    pub fn is_dev(&self) -> bool {
        self.environment.as_deref() == Some(ENVIRONMENT_DEV)
    }

    /// The engine to run: the configured one, else `fake` in dev and `onnx` elsewhere.
    #[must_use]
    pub fn engine_kind(&self) -> EngineKind {
        self.engine.unwrap_or(if self.is_dev() {
            EngineKind::Fake
        } else {
            EngineKind::Onnx
        })
    }

    /// How long a drain waits for active streams before cutting them.
    #[must_use]
    pub fn drain_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.drain_timeout_secs.unwrap_or(if self.is_dev() {
            crate::drain::DEV_DRAIN_TIMEOUT_SECS
        } else {
            crate::drain::DEFAULT_DRAIN_TIMEOUT_SECS
        }))
    }

    /// Worker pool settings from `YUYIN_WORKER_THREADS`.
    ///
    /// # Errors
    ///
    /// [`PoolError::InvalidWorkerThreads`] when the value is not a positive integer.
    pub fn pool_config(&self) -> Result<PoolConfig, PoolError> {
        match (&self.worker_threads, self.is_dev()) {
            (None, true) => Ok(PoolConfig::new(DEV_WORKER_THREADS)),
            (value, _) => PoolConfig::from_env_value(value.as_deref()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(args: &[&str]) -> ServeConfig {
        let mut full = vec!["serve"];
        full.extend_from_slice(args);
        ServeConfig::parse_from(full)
    }

    #[test]
    fn unit_gateway_config_engine_defaultsbyenvironment() {
        assert_eq!(
            cfg(&["--environment", "dev"]).engine_kind(),
            EngineKind::Fake
        );
        assert_eq!(
            cfg(&["--environment", "prod"]).engine_kind(),
            EngineKind::Onnx
        );
        assert_eq!(
            cfg(&["--environment", "dev", "--engine", "onnx"]).engine_kind(),
            EngineKind::Onnx
        );
    }

    #[test]
    fn unit_gateway_config_workerthreads_devdefaultandexplicit() {
        let dev = cfg(&["--environment", "dev"]).pool_config();
        assert_eq!(dev.map(|c| c.workers.get()).ok(), Some(DEV_WORKER_THREADS));
        let explicit = cfg(&["--environment", "dev", "--worker-threads", "3"]).pool_config();
        assert_eq!(explicit.map(|c| c.workers.get()).ok(), Some(3));
        assert!(cfg(&["--worker-threads", "zero"]).pool_config().is_err());
    }

    #[test]
    fn unit_gateway_config_draintimeout_defaultsbyenvironmentandoverride() {
        use std::time::Duration;
        assert_eq!(cfg(&[]).drain_timeout(), Duration::from_secs(120));
        assert_eq!(
            cfg(&["--environment", "prod"]).drain_timeout(),
            Duration::from_secs(120)
        );
        assert_eq!(
            cfg(&["--environment", "dev"]).drain_timeout(),
            Duration::from_secs(5)
        );
        assert_eq!(
            cfg(&["--drain-timeout-secs", "7"]).drain_timeout(),
            Duration::from_secs(7)
        );
        assert!(ServeConfig::try_parse_from(["serve", "--drain-timeout-secs", "0"]).is_err());
        assert!(ServeConfig::try_parse_from(["serve", "--drain-timeout-secs", "x"]).is_err());
    }

    #[test]
    fn unit_gateway_config_maxtextchars_defaultandoverride() {
        assert_eq!(cfg(&["--max-text-chars", "10"]).max_text_chars, 10);
    }
}
