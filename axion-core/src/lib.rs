//! Core runtime for the Axion Minecraft server.
//!
//! This crate owns the TCP accept loop, protocol state machine, tick loop, shared
//! player state and plugin managers. Wire-level encoding lives in `axion-protocol`;
//! the stable plugin surface lives in `axion-api`.

pub mod auth;
pub mod config;
pub mod console;
pub mod observability;
pub mod permissions;
pub mod persistence;
pub mod player;
pub mod plugins;
pub mod security;
pub mod server;
pub mod state;
pub mod world;

pub use config::{atomic_write, ServerConfig};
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
    ClientState, Connection, Lifecycle, LifecycleError, LifecycleState, PlayerProfile, SharedState,
};
