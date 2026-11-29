//! Example Axion plugin built as a cdylib.

use axion_api::{Plugin, PluginMeta};

#[derive(Default)]
struct HelloPlugin;

impl Plugin for HelloPlugin {
    fn meta(&self) -> PluginMeta {
        PluginMeta::new("hello-plugin", "0.1.0")
            .with_description("Logs a greeting when loaded")
            .with_author("OpieBot-Dev")
    }
}

axion_api::export_plugin!(HelloPlugin, "hello-plugin", "0.1.0");
