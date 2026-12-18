//! hc-inbox-webhook: a Cloudflare Worker that keeps webhook bodies in a SQLite-backed Durable
//! Object until hc-inbox-server, subscribed over a hibernating WebSocket, acknowledges them.
//!
//! The protocol and verification are plain Rust, tested natively; the Worker itself is built
//! for `wasm32-unknown-unknown` only.

pub mod channel;
pub mod protocol;

#[cfg(target_arch = "wasm32")]
mod worker;
