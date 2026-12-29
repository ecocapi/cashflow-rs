//! HTTP API (axum). Routes live in `router`, payloads in `dto`.

pub mod cashflows;
pub mod dto;
pub mod portfolio;
pub mod router;

pub use router::{router, AppState};
