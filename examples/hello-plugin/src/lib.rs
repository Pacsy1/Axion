//! Example Axion plugin built as a cdylib.
//!
//! The plugin registers `/helloplugin` through the v1 command API. The host
//! checks the permission node before invoking the handler, so a player needs
//! `axion.command.helloplugin` while the console is root.

use std::sync::Arc;

use axion_api::{CommandInvocation, CommandResult, CommandSource, Plugin, PluginError, PluginMeta};

#[derive(Default)]
struct HelloPlugin;

impl Plugin for HelloPlugin {
    fn meta(&self) -> PluginMeta {
        PluginMeta::new("hello-plugin", "0.1.0")
            .with_description("Logs a greeting and registers /helloplugin")
            .with_author("OpieBot-Dev")
    }

    fn on_enable(&self, ctx: &axion_api::PluginContext) -> Result<(), PluginError> {
        let commands = ctx
            .commands()
            .ok_or_else(|| PluginError::new("host did not provide axion.commands.v1"))?;
        commands
            .register(
                "hello",
                "helloplugin",
                "axion.command.helloplugin",
                Arc::new(|invocation: &CommandInvocation| match &invocation.source {
                    CommandSource::Console => {
                        CommandResult::handled_with("hello-plugin command handled on console")
                    }
                    CommandSource::Player { name, .. } => CommandResult::handled_with(format!(
                        "hello-plugin command handled for {name}"
                    )),
                }),
            )
            .map_err(PluginError::new)?;
        ctx.log(2, "hello-plugin registered /helloplugin");
        Ok(())
    }
}

axion_api::export_plugin!(HelloPlugin, "hello-plugin", "0.1.0");
