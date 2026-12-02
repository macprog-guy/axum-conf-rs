//! FluentRouter and middleware configuration.
//!
//! This module provides the main router builder and all middleware setup methods.
//! The functionality is split across submodules for maintainability:
//!
//! - `router` - Core [`FluentRouter`] struct and initialization
//! - `auth` - Authentication (OIDC, Basic Auth, user span)
//! - `observability` - Logging, metrics, OpenTelemetry
//! - `request` - Request handling (payload, concurrency, dedup, request ID)
//! - `features` - Features (routing, compression, CORS, Helmet, sessions, health)
//! - `control` - Traffic control (rate limiting, panic catching)
//! - `builder` - Orchestration (setup_middleware, start, router delegation)
//! - `shutdown` - Graceful shutdown notifications and cancellation

// Internal submodules (not part of the old public API, stay private)
#[cfg(feature = "basic-auth")]
mod basic_auth;
#[cfg(feature = "keycloak")]
mod browser_redirect;
#[cfg(feature = "deduplication")]
mod dedup;
#[cfg(feature = "session")]
mod memory_store;
#[cfg(feature = "keycloak")]
mod oidc_bearer;
#[cfg(feature = "keycloak")]
mod oidc_flow;
mod proxy_oidc;
#[cfg(feature = "session")]
mod session_layer;
#[cfg(any(feature = "session-postgres", feature = "session-redis"))]
mod session_store;
mod user_span;

// New submodules containing split implementation
mod allowed_hosts;
mod auth;
mod builder;
mod client_ip;
mod control;
mod features;
mod hooks;
pub(crate) mod observability;
mod readiness;
mod request;
mod router;
mod shutdown;
mod stream_cutoff;

// Re-export FluentRouter - the main public type
pub(crate) use allowed_hosts::HostPattern;
pub use client_ip::ClientIp;
pub use hooks::MiddlewareSlot;
pub use router::FluentRouter;
pub use stream_cutoff::LongLivedStream;

// Re-export the application readiness hook types
pub use readiness::Readiness;

// Re-export shutdown types for public API
pub use shutdown::{ShutdownNotifier, ShutdownPhase};

#[cfg(test)]
mod tests;
