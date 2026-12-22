//! Xu, the engine used by the terminal app and its JSONL host protocol.
//! The Rust API is experimental. Integrations should use the versioned stdio interface.
#![forbid(unsafe_code)]
#![cfg(unix)]

pub mod agent;
pub mod auth;
pub mod compact;
pub mod config;
mod credentials;
pub mod export;
mod images;
mod mcp;
pub mod message;
mod policy;
pub mod prompt;
mod provider;
pub mod rpc;
pub mod session;
mod state;
pub mod tools;
