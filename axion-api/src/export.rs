//! Runtime support used by [`crate::export_plugin!`].
//!
//! This module is public so the generated code can refer to it; plugin authors
//! normally only use the macro.

use crate::abi::{AxionHostApiV1, AXION_ERR, AXION_OK, AXION_VERSION_MISMATCH};
use crate::event::EventRegistry;
use crate::plugin::{NoopServices, Plugin, PluginContext, PluginServices};
use core::ptr::NonNull;
use std::sync::{Arc, Mutex};

/// Holds the single plugin instance created by an `export_plugin!` invocation.
pub struct PluginSlot<T> {
    inner: Mutex<Option<Arc<PluginInstance<T>>>>,
}

struct PluginInstance<T> {
    plugin: Arc<T>,
    ctx: PluginContext,
}

impl<T> PluginSlot<T> {
    /// Creates an empty slot (const, so it can be a static).
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }
}

impl<T: Default + Plugin> PluginSlot<T> {
    fn instance(&self) -> Option<Arc<PluginInstance<T>>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Builds the Rust plugin and calls `Plugin::on_load`.
    ///
    /// # Safety
    /// `host` must be null or point at a live, valid [`AxionHostApiV1`] table
    /// that remains valid for as long as the plugin is loaded.
    pub unsafe fn load(&self, host: *const AxionHostApiV1, _plugin: u64) -> u32 {
        if self.instance().is_some() {
            return AXION_OK;
        }
        let services: Arc<dyn PluginServices> = if host.is_null() {
            Arc::new(NoopServices)
        } else {
            // SAFETY: caller guarantees a live host table; header fields are
            // checked below before any pointer is dereferenced.
            let host_ref = unsafe { &*host };
            if host_ref.struct_size as usize != core::mem::size_of::<AxionHostApiV1>()
                || host_ref.version != 1
                || host_ref.abi_version != crate::abi::AXION_ABI_VERSION
            {
                return AXION_VERSION_MISMATCH;
            }
            Arc::new(HostServices {
                host: NonNull::new(host as *mut AxionHostApiV1).expect("non-null host"),
            })
        };

        let load_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let plugin = Arc::new(T::default());
            let ctx = PluginContext::new(Arc::new(EventRegistry::new()), services.clone());
            plugin.on_load(&ctx).map(|()| (plugin, ctx))
        }));
        let Ok(load_result) = load_result else {
            return AXION_ERR;
        };
        let Ok((plugin, ctx)) = load_result else {
            return AXION_ERR;
        };

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return AXION_OK;
        }
        *guard = Some(Arc::new(PluginInstance { plugin, ctx }));
        AXION_OK
    }

    /// Calls `Plugin::on_enable` on the loaded instance.
    pub fn enable(&self) -> u32 {
        let Some(instance) = self.instance() else {
            return AXION_ERR;
        };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            instance.plugin.on_enable(&instance.ctx)
        })) {
            Ok(Ok(())) => AXION_OK,
            Ok(Err(_)) | Err(_) => AXION_ERR,
        }
    }

    /// Calls `Plugin::on_disable` on the loaded instance.
    pub fn disable(&self) {
        if let Some(instance) = self.instance() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                instance.plugin.on_disable();
            }));
        }
    }

    /// Drops the stored instance, releasing its event registrations.
    pub fn unload(&self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        }));
    }
}

impl<T> Default for PluginSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// Adapter from the C host table to the native [`PluginServices`] trait.
///
/// The v1 ABI does not expose player messaging/lookup functions. Those methods
/// return conservative defaults; cdylib plugins can obtain richer APIs through
/// `AxionHostApiV1::get_api` in their own code.
struct HostServices {
    host: NonNull<AxionHostApiV1>,
}

// SAFETY: the host API table passed to `PluginSlot::load` must be valid for the
// lifetime of the plugin and safe to call from any thread. Hosts advertising
// AXION_CAP_MULTI_THREAD_DISPATCH guarantee the latter; hosts that do not must
// still serialize callbacks, which is the host's responsibility.
unsafe impl Send for HostServices {}
// SAFETY: see the Send impl above. All host calls are through shared references
// and the host table is immutable for the plugin's lifetime.
unsafe impl Sync for HostServices {}

impl PluginServices for HostServices {
    fn log(&self, level: u32, msg: &str) {
        // SAFETY: `load` verified that the host pointer is non-null, and the
        // caller guarantees it stays alive for the plugin's lifetime.
        let host = unsafe { self.host.as_ref() };
        // SAFETY: `msg` is alive for this call; `AxionHostApiV1::log` documents
        // the remaining requirements, which the host guarantees.
        let _ = unsafe { host.log(level, msg) };
    }

    fn tick(&self) -> u64 {
        // SAFETY: see `log`; the host table is live for the plugin lifetime.
        unsafe { self.host.as_ref().tick() }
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

/// Exports a `Default + Plugin` type as a v1 C plugin.
///
/// Usage:
///
/// ```ignore
/// axion_api::export_plugin!(MyPlugin, "my-plugin", "0.1.0");
/// ```
///
/// The generated symbols are:
///
/// - `AXION_PLUGIN_V1`: a static [`crate::abi::AxionPluginV1`] descriptor;
/// - `axion_plugin_descriptor_v1()`: returns `&AXION_PLUGIN_V1`;
/// - `axion_plugin_on_load`, `axion_plugin_on_enable`,
///   `axion_plugin_on_disable`, `axion_plugin_on_unload`: the C lifecycle
///   entry points, also referenced by the descriptor.
///
/// Only one invocation per crate is supported: the generated symbol names are
/// fixed. Event subscription from a cdylib plugin must use the host table's
/// `subscribe` entry point directly; this macro only wires up lifecycle and
/// logging/tick services.
#[macro_export]
macro_rules! export_plugin {
    ($plugin:ty, $name:expr, $api_version:expr) => {
        #[allow(non_upper_case_globals)]
        static AXION_PLUGIN_SLOT: $crate::export::PluginSlot<$plugin> =
            $crate::export::PluginSlot::new();

        #[used]
        #[allow(non_upper_case_globals)]
        #[unsafe(no_mangle)]
        pub static AXION_PLUGIN_V1: $crate::abi::AxionPluginV1 = $crate::abi::AxionPluginV1 {
            struct_size: core::mem::size_of::<$crate::abi::AxionPluginV1>() as u32,
            version: 1,
            min_host_abi: $crate::abi::AXION_ABI_VERSION,
            flags: 0,
            name: $crate::util::axion_str_const($name),
            api_version: $crate::util::axion_str_const($api_version),
            on_load: Some(axion_plugin_on_load),
            on_enable: Some(axion_plugin_on_enable),
            on_disable: Some(axion_plugin_on_disable),
            on_unload: Some(axion_plugin_on_unload),
        };

        /// Returns a pointer to the exported v1 descriptor.
        #[unsafe(no_mangle)]
        pub extern "C" fn axion_plugin_descriptor_v1() -> *const $crate::abi::AxionPluginV1 {
            &AXION_PLUGIN_V1
        }

        /// C entry point: loads the plugin with the supplied host table.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn axion_plugin_on_load(
            host: *const $crate::abi::AxionHostApiV1,
            plugin: u64,
        ) -> u32 {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                AXION_PLUGIN_SLOT.load(host, plugin)
            })) {
                Ok(status) => status,
                Err(_) => $crate::abi::AXION_ERR,
            }
        }

        /// C entry point: enables the plugin.
        #[unsafe(no_mangle)]
        pub extern "C" fn axion_plugin_on_enable(plugin: u64) -> u32 {
            let _ = plugin;
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                AXION_PLUGIN_SLOT.enable()
            })) {
                Ok(status) => status,
                Err(_) => $crate::abi::AXION_ERR,
            }
        }

        /// C entry point: disables the plugin.
        #[unsafe(no_mangle)]
        pub extern "C" fn axion_plugin_on_disable(plugin: u64) {
            let _ = plugin;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                AXION_PLUGIN_SLOT.disable()
            }));
        }

        /// C entry point: final teardown.
        #[unsafe(no_mangle)]
        pub extern "C" fn axion_plugin_on_unload() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                AXION_PLUGIN_SLOT.unload()
            }));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{AXION_ABI_VERSION, AXION_OK};
    use crate::plugin::PluginMeta;
    use core::mem::size_of;

    #[derive(Default)]
    struct DemoPlugin;

    impl Plugin for DemoPlugin {
        fn meta(&self) -> PluginMeta {
            PluginMeta::new("demo", "0.1.0")
        }
    }

    crate::export_plugin!(DemoPlugin, "demo", "0.1.0");

    #[test]
    fn export_plugin_macro_produces_a_valid_descriptor() {
        // SAFETY: the generated getter returns a pointer to a 'static descriptor.
        let descriptor = unsafe { &*axion_plugin_descriptor_v1() };
        assert_eq!(
            descriptor.struct_size as usize,
            size_of::<crate::abi::AxionPluginV1>()
        );
        assert_eq!(descriptor.min_host_abi, AXION_ABI_VERSION);
        assert_eq!(
            unsafe { crate::util::str_from_axion(descriptor.name) },
            "demo"
        );
        assert_eq!(
            unsafe { crate::util::str_from_axion(descriptor.api_version) },
            "0.1.0"
        );
        assert!(descriptor.on_load.is_some());
        assert!(descriptor.on_enable.is_some());
        assert!(descriptor.on_disable.is_some());
        assert!(descriptor.on_unload.is_some());
    }

    #[test]
    fn export_plugin_macro_forwards_lifecycle() {
        // SAFETY: a null host makes the generated loader use NoopServices.
        assert_eq!(
            unsafe { axion_plugin_on_load(core::ptr::null(), 1) },
            AXION_OK
        );
        assert_eq!(axion_plugin_on_enable(1), AXION_OK);
        axion_plugin_on_disable(1);
        axion_plugin_on_unload();
    }

    #[test]
    fn export_plugin_macro_catches_panicking_callbacks() {
        use crate::abi::AXION_ERR;

        #[derive(Default)]
        struct PanicPlugin;

        impl Plugin for PanicPlugin {
            fn meta(&self) -> PluginMeta {
                PluginMeta::new("panic", "0.1.0")
            }

            fn on_load(
                &self,
                _ctx: &crate::plugin::PluginContext,
            ) -> Result<(), crate::plugin::PluginError> {
                panic!("boom");
            }
        }

        // Use slot directly to exercise catch_unwind behavior without colliding symbols.
        static SLOT: PluginSlot<PanicPlugin> = PluginSlot::new();
        assert_eq!(unsafe { SLOT.load(core::ptr::null(), 9) }, AXION_ERR);
        SLOT.unload();
    }
}
