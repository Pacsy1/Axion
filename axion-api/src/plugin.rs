//! The native Rust plugin API: implement [`Plugin`] and use [`PluginContext`].

use crate::command::CommandRegistrar;
use crate::event::EventRegistry;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Human-readable information about a plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginMeta {
    /// Short, unique plugin id.
    pub name: String,
    /// Plugin version string.
    pub version: String,
    /// Optional one-line description.
    pub description: String,
    /// Optional list of authors.
    pub authors: Vec<String>,
}

impl PluginMeta {
    /// Creates metadata with empty description and author list.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            description: String::new(),
            authors: Vec::new(),
        }
    }

    /// Builder-style description setter.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// Builder-style author appender.
    pub fn with_author(mut self, author: impl Into<String>) -> Self {
        self.authors.push(author.into());
        self
    }
}

/// Error returned from plugin lifecycle hooks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginError {
    message: String,
}

impl PluginError {
    /// Creates an error with a human-readable message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the error message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PluginError {}

impl From<&str> for PluginError {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for PluginError {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// A native Rust plugin. Instances must be usable from any dispatch thread.
pub trait Plugin: Send + Sync + 'static {
    /// Returns metadata describing this plugin.
    fn meta(&self) -> PluginMeta;

    /// Called once after the host API table is available.
    fn on_load(&self, ctx: &PluginContext) -> Result<(), PluginError> {
        let _ = ctx;
        Ok(())
    }

    /// Called when the server is ready to accept plugin activity.
    fn on_enable(&self, ctx: &PluginContext) -> Result<(), PluginError> {
        let _ = ctx;
        Ok(())
    }

    /// Called when the plugin should stop activity.
    fn on_disable(&self) {}
}

/// Host services exposed to native plugins.
///
/// The host may provide richer extension APIs via the ABI's `get_api`; this
/// trait is the minimum portable surface needed by plugins.
pub trait PluginServices: Send + Sync {
    /// Writes a log line at `level` (host-defined severity).
    fn log(&self, level: u32, msg: &str);
    /// Returns the current server tick.
    fn tick(&self) -> u64;
    /// Resolves a player name, if the player is online.
    fn player_name(&self, player: u64) -> Option<String>;
    /// Sends a chat/message to a player. Returns `false` on failure.
    fn send_message(&self, player: u64, msg: &str) -> bool;
    /// Disconnects a player with a reason. Returns `false` on failure.
    fn disconnect(&self, player: u64, reason: &str) -> bool;
}

/// A no-op [`PluginServices`] implementation, useful for tests and embedding.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopServices;

impl PluginServices for NoopServices {
    fn log(&self, _level: u32, _msg: &str) {}
    fn tick(&self) -> u64 {
        0
    }
    fn player_name(&self, _player: u64) -> Option<String> {
        None
    }
    fn send_message(&self, _player: u64, _msg: &str) -> bool {
        false
    }
    fn disconnect(&self, _player: u64, _reason: &str) -> bool {
        false
    }
}

impl PluginServices for () {
    fn log(&self, _level: u32, _msg: &str) {}
    fn tick(&self) -> u64 {
        0
    }
    fn player_name(&self, _player: u64) -> Option<String> {
        None
    }
    fn send_message(&self, _player: u64, _msg: &str) -> bool {
        false
    }
    fn disconnect(&self, _player: u64, _reason: &str) -> bool {
        false
    }
}

/// Everything a plugin receives from the host during its lifecycle.
#[derive(Clone)]
pub struct PluginContext {
    events: Arc<EventRegistry>,
    services: Arc<dyn PluginServices>,
    data_dir: Option<PathBuf>,
    commands: Option<Arc<dyn CommandRegistrar>>,
}

impl PluginContext {
    /// Constructs a context without a plugin-owned data directory.
    pub fn new(events: Arc<EventRegistry>, services: Arc<dyn PluginServices>) -> Self {
        Self {
            events,
            services,
            data_dir: None,
            commands: None,
        }
    }

    /// Constructs a context with a host-resolved private data directory.
    ///
    /// The path is supplied by the host after validating the plugin identifier;
    /// plugins never derive it from untrusted input themselves.
    pub fn with_data_dir(
        events: Arc<EventRegistry>,
        services: Arc<dyn PluginServices>,
        data_dir: PathBuf,
    ) -> Self {
        Self {
            events,
            services,
            data_dir: Some(data_dir),
            commands: None,
        }
    }

    /// Attaches a host-provided command registrar.
    ///
    /// Native plugins receive this automatically from `PluginManager`;
    /// `export_plugin!` resolves it through `get_api("axion.commands.v1")`.
    pub fn with_commands(mut self, commands: Arc<dyn CommandRegistrar>) -> Self {
        self.commands = Some(commands);
        self
    }

    /// Returns this plugin's private data directory, when the host provided one.
    pub fn data_dir(&self) -> Option<&Path> {
        self.data_dir.as_deref()
    }

    /// Returns the event registry shared with the host.
    pub fn events(&self) -> &Arc<EventRegistry> {
        &self.events
    }

    /// Returns the host's command registrar, when plugin commands are available.
    pub fn commands(&self) -> Option<&dyn CommandRegistrar> {
        self.commands.as_deref()
    }

    /// Logs a message through the host's logging service.
    pub fn log(&self, level: u32, msg: &str) {
        self.services.log(level, msg);
    }

    /// Returns the current tick.
    pub fn tick(&self) -> u64 {
        self.services.tick()
    }

    /// Returns the host services trait object.
    pub fn services(&self) -> &dyn PluginServices {
        self.services.as_ref()
    }
}

impl fmt::Debug for PluginContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginContext")
            .field("events", &self.events)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct CountingServices(AtomicU64);

    impl PluginServices for CountingServices {
        fn log(&self, _level: u32, _msg: &str) {}
        fn tick(&self) -> u64 {
            self.0.fetch_add(1, Ordering::SeqCst)
        }
        fn player_name(&self, player: u64) -> Option<String> {
            Some(format!("player-{player}"))
        }
        fn send_message(&self, _player: u64, _msg: &str) -> bool {
            true
        }
        fn disconnect(&self, _player: u64, _reason: &str) -> bool {
            true
        }
    }

    struct TestPlugin;

    impl Plugin for TestPlugin {
        fn meta(&self) -> PluginMeta {
            PluginMeta::new("test", "0.1.0")
        }

        fn on_load(&self, ctx: &PluginContext) -> Result<(), PluginError> {
            ctx.log(0, "loaded");
            Ok(())
        }
    }

    #[test]
    fn plugin_lifecycle_and_context() {
        let plugin = TestPlugin;
        assert_eq!(plugin.meta().name, "test");
        let ctx = PluginContext::new(
            Arc::new(EventRegistry::new()),
            Arc::new(CountingServices(AtomicU64::new(41))),
        );
        assert!(plugin.on_load(&ctx).is_ok());
        assert!(plugin.on_enable(&ctx).is_ok());
        plugin.on_disable();
        assert_eq!(ctx.tick(), 41);
        assert_eq!(ctx.services().player_name(7).as_deref(), Some("player-7"));
        assert!(ctx.services().send_message(7, "hi"));
    }

    #[test]
    fn context_exposes_host_resolved_data_dir() {
        let ctx = PluginContext::with_data_dir(
            Arc::new(EventRegistry::new()),
            Arc::new(NoopServices),
            PathBuf::from("plugins/demo"),
        );
        assert_eq!(ctx.data_dir(), Some(Path::new("plugins/demo")));
        assert!(
            PluginContext::new(Arc::new(EventRegistry::new()), Arc::new(NoopServices))
                .data_dir()
                .is_none()
        );
    }

    #[test]
    fn plugin_error_displays_message() {
        let error = PluginError::new("bad config");
        assert_eq!(error.message(), "bad config");
        assert_eq!(error.to_string(), "bad config");
    }
}
