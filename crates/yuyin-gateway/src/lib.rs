//! Library half of the gateway: the parts integration tests and the binary share.
//!
//! `pipeline` turns request text into a stream of PCM events on the worker pool
//! (docs/ARCHITECTURE.md sections 6 and 7).

#![forbid(unsafe_code)]

pub mod pipeline;
