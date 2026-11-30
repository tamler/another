//! Another daemon and CLI: MCP tools over the core store, served on stdio or loopback HTTP.

mod adapter_stdio;
mod bin_path;
pub mod cli;
pub mod daemon;
pub mod dashboard;
pub mod doctor;
pub mod fed;
pub mod hooks;
mod legacy_repair;
pub mod mcp;
mod native_hooks;
mod native_inbox;
mod native_outbox;
pub mod needs;
pub mod oauth_http;
mod output;
pub mod publish;
pub mod queue_cli;
pub mod reap;
pub mod remote;
pub mod scan;
pub mod serve;
pub mod templates;
pub mod transport;
pub mod wake;
