//! Core runtime for the Axion Minecraft server.
//!
//! This crate owns the TCP accept loop, protocol state machine, tick loop, shared
//! player state and plugin managers. Wire-level encoding lives in `axion-protocol`;
//! the stable plugin surface lives in `axion-api`.

pub mod auth;
pub mod config;
pub mod player;
pub mod plugins;
pub mod server;
pub mod state;
pub mod world;

pub use config::ServerConfig;
pub use plugins::{LoadedPlugin, PluginManager};
pub use server::Server;
pub use state::{ClientState, Connection, PlayerProfile, SharedState};
