//! Gateway configuration read from the environment (ARCHITECTURE section 18).

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;

/// Default bind address for development (ARCHITECTURE section 18, `YUYIN_BIND`).
pub const DEFAULT_BIND: &str = "127.0.0.1:8080";

/// Default voice catalogue path (`YUYIN_VOICES_FILE`).
pub const DEFAULT_VOICES_FILE: &str = "config/voices.toml";

/// Default directory of licence evidence files (`YUYIN_LICENCES_DIR`).
pub const DEFAULT_LICENCES_DIR: &str = "docs/licences";

/// Default public base URL, used to build voice `sample_url` values (`YUYIN_PUBLIC_BASE_URL`).
pub const DEFAULT_PUBLIC_BASE_URL: &str = "http://127.0.0.1:8080";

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
}
