//! Core runtime for the Axion Minecraft server.
//!
//! This crate owns the TCP accept loop, protocol state machine, tick loop, shared
//! player state and plugin managers. Wire-level encoding lives in `axion-protocol`;
//! the stable plugin surface lives in `axion-api`.

/// Axion crate version, sourced from `CARGO_PKG_VERSION`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Minecraft Java Edition version targeted by this build.
pub const GAME_VERSION: &str = axion_protocol::VERSION_NAME;

/// Minecraft Java Edition protocol number targeted by this build.
pub const PROTOCOL_VERSION: i32 = axion_protocol::PROTOCOL_VERSION;

pub mod auth;
pub mod config;
pub mod console;
mod metrics_endpoint;
pub mod observability;
pub mod permissions;
pub mod persistence;
pub mod player;
/// Host-side isolation for per-plugin data files.
pub mod plugin_data;
pub mod plugins;
pub mod security;
pub mod server;
pub mod state;
/// Startup and shutdown phase timing summaries.
pub mod timing;
/// Tick-loop heartbeat monitor.
pub mod watchdog;
pub mod world;

pub use config::{atomic_write, ReloadReport, ReloadableConfig, ServerConfig};
pub use console::{
    install_signal_handlers, CommandContext, CommandDispatcher, CommandOutcome, CommandSink,
    CommandSource,
};
pub use observability::{
    ColorMode, ColorTextFormatter, HealthMonitor, HealthSnapshot, HealthStatus, LogDestination,
    LogFormat, LogLevel, LogSink, LogWriter, MemoryWriter, Metrics, RotatingFileWriter,
    DEFAULT_LOG_KEEP, DEFAULT_LOG_MAX_BYTES,
};
pub use permissions::{
    AuditEntry, AuditLog, JsonValue, OperatorEntry, OperatorStore, PermissionDecision,
    PermissionGraph, PermissionState,
};
pub use persistence::{PlayerRecord, PlayerStore};
pub use plugins::{LoadedPlugin, PluginManager};
pub use security::{
    ConnectionLimit, ConnectionLimiter, ConnectionPermit, IdentityDecision, IdentityDenial,
    IdentityGate, LoginThrottle, ThrottleDecision,
};
pub use server::{
    Server, StartupError, StartupFailure, EXIT_BIND, EXIT_CONFIG, EXIT_DATA, EXIT_IO, EXIT_OK,
    EXIT_PLUGIN, EXIT_SMOKE,
};
pub use state::{
    ClientSettings, ClientState, Connection, Lifecycle, LifecycleError, LifecycleState,
    ParticleStatus, PlayerProfile, SharedState,
};
pub use timing::TimingSummary;
pub use watchdog::{ClientTaskPhase, StuckClient, TickPhase, Watchdog, WatchdogSnapshot};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_constants_match_protocol() {
        assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
        assert_eq!(GAME_VERSION, "26.3");
        assert_eq!(PROTOCOL_VERSION, 777);
    }
}
