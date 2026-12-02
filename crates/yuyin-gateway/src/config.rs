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

/// Default bind address of the internal metrics listener (`YUYIN_METRICS_BIND`).
pub const DEFAULT_METRICS_BIND: &str = "127.0.0.1:9090";

/// `YUYIN_ENV` value of the staging environment.
pub const ENVIRONMENT_STAGE: &str = "stage";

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
    /// Address of the internal metrics listener (`/metrics`). Never the public API address.
    #[arg(long, env = "YUYIN_METRICS_BIND", default_value = DEFAULT_METRICS_BIND)]
    pub metrics_bind: SocketAddr,
    /// OTLP/HTTP endpoint that receives traces. Unset exports nothing.
    #[arg(long, env = "YUYIN_OTLP_ENDPOINT")]
    pub otlp_endpoint: Option<String>,
    /// Log request text at debug level. Refused unless `YUYIN_ENV` is `dev` or `stage`.
    #[arg(long, env = "YUYIN_DEBUG_LOG_TEXT", default_value_t = false, action = clap::ArgAction::Set)]
    pub debug_log_text: bool,
}

/// A setting that the deployment profile does not allow.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// `YUYIN_DEBUG_LOG_TEXT=true` outside dev and stage.
    #[error("YUYIN_DEBUG_LOG_TEXT=true is refused unless YUYIN_ENV is dev or stage")]
    DebugLogTextRefused,
}

impl ServeConfig {
    /// Whether `YUYIN_ENV` is `dev`.
    #[must_use]
    pub fn is_dev(&self) -> bool {
        self.environment.as_deref() == Some(ENVIRONMENT_DEV)
    }

    /// Rejects settings the profile does not allow. Fails closed: an unset or unknown
    /// `YUYIN_ENV` is treated like prod.
    ///
    /// # Errors
    ///
    /// [`ConfigError::DebugLogTextRefused`] when `YUYIN_DEBUG_LOG_TEXT=true` outside dev and
    /// stage.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let text_allowed = matches!(
            self.environment.as_deref(),
            Some(ENVIRONMENT_DEV | ENVIRONMENT_STAGE)
        );
        if self.debug_log_text && !text_allowed {
            return Err(ConfigError::DebugLogTextRefused);
        }
        Ok(())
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
    fn unit_gateway_config_debuglogtext_prodprofile_refused() {
        let prod = cfg(&["--environment", "prod", "--debug-log-text", "true"]);
        assert_eq!(prod.validate(), Err(ConfigError::DebugLogTextRefused));
        // Fail closed: no profile and an unknown profile are treated like prod.
        assert!(cfg(&["--debug-log-text", "true"]).validate().is_err());
        assert!(cfg(&["--environment", "qa", "--debug-log-text", "true"])
            .validate()
            .is_err());
        for env in ["dev", "stage"] {
            assert!(cfg(&["--environment", env, "--debug-log-text", "true"])
                .validate()
                .is_ok());
        }
    }

    #[test]
    fn unit_gateway_config_debuglogtext_defaultoff_validinprod() {
        let prod = cfg(&["--environment", "prod"]);
        assert!(!prod.debug_log_text);
        assert!(prod.validate().is_ok());
        let explicit_off = cfg(&["--environment", "prod", "--debug-log-text", "false"]);
        assert!(explicit_off.validate().is_ok());
    }

    #[test]
    fn unit_gateway_config_metricsbind_defaultsinternal() {
        let config = cfg(&[]);
        assert_eq!(config.metrics_bind.to_string(), DEFAULT_METRICS_BIND);
        assert_ne!(config.metrics_bind, config.bind);
        assert!(config.metrics_bind.ip().is_loopback());
    }

    #[test]
    fn unit_gateway_config_maxtextchars_defaultandoverride() {
        assert_eq!(cfg(&["--max-text-chars", "10"]).max_text_chars, 10);
    }
}
