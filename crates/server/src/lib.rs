//! HTTP API types, server configuration, metadata DB, and the OpenAPI document.
//!
//! [`config`] loads `ServerConfig` from defaults, `cetra.toml`, and `CETRA_*`
//! (spec 12). [`meta`] opens `meta.db` (spec 04). [`api`] holds the request and
//! response types for the observability read API (`docs/spec/09-api.md`).
//! [`api::openapi::openapi`] is the contract written to `crates/server/openapi.json`.
//! `http` is the axum router. [`serve`] binds it for `cetra serve` through `listen`.
//! [`observability`] holds cetra's own log export, its subscriber and its panic hook (track TL).

pub mod admin;
pub mod admin_socket;
pub(crate) mod agent_context;
pub(crate) mod alerts;
pub(crate) mod analytics;
pub mod api;
pub(crate) mod assistant;
pub(crate) mod audit;
pub(crate) mod auth;
pub mod backup;
pub(crate) mod bootstrap;
pub(crate) mod clock;
pub mod config;
pub(crate) mod crypto;
pub(crate) mod datasets;
pub(crate) mod deletion;
pub(crate) mod ee;
pub(crate) mod email;
pub(crate) mod entitlements;
pub(crate) mod eval;
pub(crate) mod experiments;
#[cfg(test)]
mod golden_tests;
pub(crate) mod http;
pub(crate) mod ingest;
pub(crate) mod issues;
pub(crate) mod listen;
pub(crate) mod live;
pub(crate) mod mcp;
pub(crate) mod meta;
pub mod observability;
pub(crate) mod prices;
pub(crate) mod prompts;
pub(crate) mod retention;
pub(crate) mod routes;
pub(crate) mod scores;
pub mod serve;
pub(crate) mod telemetry;
pub(crate) mod usage;

#[cfg(test)]
mod api_examples;
#[cfg(test)]
pub(crate) mod test_support;
