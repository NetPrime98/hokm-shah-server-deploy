//! `hokm_server` — online multiplayer server for Hokm (حکم), Shelem
//! (شلم) and Haft va Chahar (هفت و چهار).
//!
//! Tokio + Axum HTTP/WebSocket, one actor task per table, JWT auth,
//! repository traits with in-memory (tests/dev) and Postgres/Redis
//! (feature-gated) implementations. Server-authoritative: clients send
//! intents, the engine validates, and each seat receives only its own
//! projection. Design: `docs/server-design.md`, protocol:
//! `docs/protocol.md`.

pub mod app;
pub mod missions;
pub mod wheel;
pub mod auth;
pub mod chat;
pub mod client_logs;
pub mod config;
pub mod protocol;
pub mod ratelimit;
pub mod rating;
pub mod repo;
pub mod sync;
pub mod sync_store;
pub mod personas;
pub mod table;

#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "redis-backend")]
pub mod redis_store;

pub use app::{build_app, AppState};
pub use config::ServerConfig;
