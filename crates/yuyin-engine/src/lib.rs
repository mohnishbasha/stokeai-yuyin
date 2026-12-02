//! Speech engine abstraction, fake engine, worker pool.
//!
//! `traits` holds the engine contract, `fake` the deterministic test engine,
//! and `pool` the worker pool that runs synthesis on dedicated OS threads.

#![deny(unsafe_code)]

pub mod fake;
pub mod onnx;
pub mod pool;
pub mod registry;
pub mod traits;

/// Crate name, used by the scaffold placeholder test.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::CRATE_NAME;

    #[test]
    fn test_scaffold_crate_name_placeholder_matches_package() {
        assert_eq!(CRATE_NAME, "yuyin-engine");
    }
}
