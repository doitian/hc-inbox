//! The message model, API types and client of hc-inbox, shared by the server, the CLI and the TUI.

pub mod api;
#[cfg(feature = "client")]
pub mod client;
pub mod endpoint;
pub mod json;
#[cfg(feature = "client")]
pub mod local;
pub mod machine;
pub mod model;
pub mod ops;
#[cfg(feature = "client")]
pub mod remote;
pub mod sse;
pub mod terminal;

pub use api::*;
#[cfg(feature = "client")]
pub use client::Client;
pub use endpoint::Endpoint;
pub use model::*;
pub use ops::Op;
