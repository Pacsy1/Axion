//! Runtime support used by [`crate::export_plugin!`].
//!
//! This module is public so the generated code can refer to it; plugin authors
//! normally only use the macro.

use crate::abi::{
    AxionCommandArgs, AxionCommandInvocation, AxionCommandResult, AxionCommandsApiV1,
    AxionHostApiV1, AxionStr, AXION_COMMANDS_API_NAME, AXION_COMMANDS_API_VERSION,
    AXION_COMMAND_ERROR, AXION_COMMAND_SOURCE_CONSOLE, AXION_COMMAND_SOURCE_PLAYER, AXION_ERR,
    AXION_OK, AXION_UNSUPPORTED, AXION_VERSION_MISMATCH,
};
use crate::command::{
    CommandHandle, CommandHandler, CommandInvocation, CommandRegistrar, CommandSource,
};
use crate::event::EventRegistry;
use crate::plugin::{NoopServices, Plugin, PluginContext, PluginServices};
use crate::util::{axion_str, str_from_axion_checked};
use core::ptr::NonNull;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

/// Holds the single plugin instance created by an `export_plugin!` invocation.
pub struct PluginSlot<T> {
    inner: Mutex<Option<Arc<PluginInstance<T>>>>,
}

struct PluginInstance<T> {
    plugin: Arc<T>,
    ctx: PluginContext,
    commands: Option<Arc<HostCommands>>,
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
    pub unsafe fn load(&self, host: *const AxionHostApiV1, plugin: u64) -> u32 {
        if self.instance().is_some() {
            return AXION_OK;
        }
        let mut commands: Option<Arc<HostCommands>> = None;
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
            commands = HostCommands::resolve(host_ref, plugin).map(Arc::new);
            Arc::new(HostServices {
                host: NonNull::new(host as *mut AxionHostApiV1).expect("non-null host"),
            })
        };

        let load_result = catch_unwind(AssertUnwindSafe(|| {
            let instance = Arc::new(T::default());
            let mut ctx = PluginContext::new(Arc::new(EventRegistry::new()), services.clone());
            if let Some(registrar) = commands.clone() {
                ctx = ctx.with_commands(registrar as Arc<dyn CommandRegistrar>);
            }
            instance.on_load(&ctx).map(|()| (instance, ctx))
        }));
        let Ok(load_result) = load_result else {
            return AXION_ERR;
        };
        let Ok((instance, ctx)) = load_result else {
            return AXION_ERR;
        };

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return AXION_OK;
        }
        *guard = Some(Arc::new(PluginInstance {
            plugin: instance,
            ctx,
            commands,
        }));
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

    /// Calls `Plugin::on_disable` on the loaded instance and removes its commands.
    pub fn disable(&self) {
        if let Some(instance) = self.instance() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                instance.plugin.on_disable();
            }));
            if let Some(commands) = &instance.commands {
                commands.clear();
            }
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

/// Adapter that gives an `export_plugin!` instance the same command API as a
/// native plugin by resolving `axion.commands.v1` through `get_api`.
struct HostCommands {
    host: NonNull<AxionHostApiV1>,
    api: NonNull<AxionCommandsApiV1>,
    plugin: u64,
    registrations: Mutex<HashMap<CommandHandle, *mut HostCommandRegistration>>,
}

struct HostCommandRegistration {
    host: NonNull<AxionHostApiV1>,
    handler: CommandHandler,
}

// SAFETY: the extension table is static and callable from any dispatch thread;
// registrations are protected by the mutex.
unsafe impl Send for HostCommands {}
// SAFETY: see the Send impl above.
unsafe impl Sync for HostCommands {}

impl HostCommands {
    fn resolve(host: &AxionHostApiV1, plugin: u64) -> Option<Self> {
        let get_api = host.get_api?;
        let mut out: *const c_void = std::ptr::null();
        let mut out_size = 0u32;
        let status = unsafe {
            get_api(
                axion_str(AXION_COMMANDS_API_NAME),
                AXION_COMMANDS_API_VERSION,
                &mut out,
                &mut out_size,
            )
        };
        if status != AXION_OK
            || out.is_null()
            || out_size as usize != size_of::<AxionCommandsApiV1>()
        {
            return None;
        }
        // SAFETY: the host returned a static table of exactly this size.
        let api = unsafe { &*out.cast::<AxionCommandsApiV1>() };
        if api.struct_size as usize != size_of::<AxionCommandsApiV1>()
            || api.version != AXION_COMMANDS_API_VERSION
            || api.register.is_none()
            || api.unregister.is_none()
            || host.alloc.is_none()
        {
            return None;
        }
        Some(Self {
            host: NonNull::from(host),
            api: NonNull::new(out as *mut AxionCommandsApiV1)?,
            plugin,
            registrations: Mutex::new(HashMap::new()),
        })
    }

    /// Removes every registration owned by this plugin adapter.
    fn clear(&self) {
        let handles: Vec<CommandHandle> = self
            .registrations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .keys()
            .copied()
            .collect();
        for handle in handles {
            let userdata = self
                .registrations
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&handle);
            let Some(userdata) = userdata else {
                continue;
            };
            // SAFETY: see `resolve`; the table outlives this adapter.
            let api = unsafe { self.api.as_ref() };
            let status = api
                .unregister
                .map_or(AXION_UNSUPPORTED, |unregister| unsafe {
                    unregister(self.plugin, handle.get())
                });
            if status == AXION_OK {
                // SAFETY: the host released its pointer to `userdata`.
                unsafe { drop(Box::from_raw(userdata)) };
            } else {
                // The host may still call this pointer; leaking is safer than
                // freeing memory it can still reach.
                unsafe { std::mem::forget(Box::from_raw(userdata)) };
            }
        }
    }
}

impl CommandRegistrar for HostCommands {
    fn register(
        &self,
        namespace: &str,
        name: &str,
        permission_node: &str,
        handler: CommandHandler,
    ) -> Result<CommandHandle, String> {
        if namespace.trim().is_empty()
            || name.trim().is_empty()
            || permission_node.trim().is_empty()
        {
            return Err("namespace, name and permission node must not be empty".to_owned());
        }
        // SAFETY: the extension table was validated in `resolve` and is static.
        let api = unsafe { self.api.as_ref() };
        let register = api
            .register
            .ok_or_else(|| "host does not implement command registration".to_owned())?;
        let registration = Box::new(HostCommandRegistration {
            host: self.host,
            handler,
        });
        let userdata = Box::into_raw(registration) as *mut c_void;
        let mut out = 0u64;
        let status = unsafe {
            register(
                self.plugin,
                axion_str(namespace),
                axion_str(name),
                axion_str(permission_node),
                command_trampoline,
                userdata,
                &mut out,
            )
        };
        if status != AXION_OK || out == 0 {
            // SAFETY: `userdata` was allocated above and ownership was not transferred.
            unsafe { drop(Box::from_raw(userdata as *mut HostCommandRegistration)) };
            return Err(format!(
                "host rejected command registration (status={status})"
            ));
        }
        let handle = CommandHandle::from_raw(out);
        self.registrations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(handle, userdata as *mut HostCommandRegistration);
        Ok(handle)
    }

    fn unregister(&self, handle: CommandHandle) -> bool {
        let userdata = self
            .registrations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&handle)
            .copied();
        let Some(userdata) = userdata else {
            return false;
        };
        // SAFETY: see `register`; the table remains static for the process.
        let api = unsafe { self.api.as_ref() };
        let Some(unregister) = api.unregister else {
            return false;
        };
        if unsafe { unregister(self.plugin, handle.get()) } != AXION_OK {
            return false;
        }
        self.registrations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&handle);
        // SAFETY: the host no longer holds `userdata`, and it came from `Box::into_raw`.
        unsafe { drop(Box::from_raw(userdata)) };
        true
    }
}

impl Drop for HostCommands {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Bridges a host-invoked C command callback to a native Rust handler stored
/// in the invocation's `userdata` pointer.
unsafe extern "C" fn command_trampoline(
    invocation: *const AxionCommandInvocation,
    result: *mut AxionCommandResult,
) {
    if invocation.is_null() || result.is_null() {
        return;
    }
    // SAFETY: the host supplies these borrowed pointers for the call only.
    let invocation = unsafe { &*invocation };
    let result = unsafe { &mut *result };
    *result = AxionCommandResult {
        size: size_of::<AxionCommandResult>() as u16,
        version: 1,
        status: AXION_COMMAND_ERROR,
        reply: AxionStr {
            ptr: std::ptr::null(),
            len: 0,
        },
    };
    if invocation.size as usize != size_of::<AxionCommandInvocation>()
        || invocation.args.size as usize != size_of::<AxionCommandArgs>()
        || invocation.args.version != 1
        || invocation.userdata.is_null()
    {
        return;
    }
    let source = match invocation.source.kind {
        AXION_COMMAND_SOURCE_CONSOLE => CommandSource::Console,
        AXION_COMMAND_SOURCE_PLAYER => {
            let name = str_from_axion_checked(invocation.source.name)
                .map(str::to_owned)
                .unwrap_or_else(|_| "?".to_owned());
            CommandSource::Player {
                player: invocation.source.player,
                name,
            }
        }
        _ => return,
    };
    let mut args = Vec::new();
    if invocation.args.count > 0 {
        if invocation.args.items.is_null() {
            return;
        }
        // SAFETY: the host guarantees `count` live AxionStr entries for the call.
        let items = unsafe {
            std::slice::from_raw_parts(invocation.args.items, invocation.args.count as usize)
        };
        for item in items {
            match str_from_axion_checked(*item) {
                Ok(value) => args.push(value.to_owned()),
                Err(_) => return,
            }
        }
    }
    let raw_input = match str_from_axion_checked(invocation.raw_input) {
        Ok(value) => value.to_owned(),
        Err(_) => return,
    };
    // SAFETY: `userdata` was allocated by `HostCommands::register` and stays
    // alive until the matching unregister.
    let registration = unsafe { &*(invocation.userdata as *const HostCommandRegistration) };
    let invocation = CommandInvocation {
        source,
        args,
        raw_input,
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| (registration.handler)(&invocation)));
    let (status, reply) = match outcome {
        Ok(command_result) => (command_result.status.as_code(), command_result.reply),
        Err(_) => (AXION_COMMAND_ERROR, None),
    };
    result.status = status;
    if let Some(reply) = reply {
        if reply.len() > u32::MAX as usize {
            result.status = AXION_COMMAND_ERROR;
            return;
        }
        if reply.is_empty() {
            return;
        }
        // SAFETY: the host table was validated in `resolve` and outlives the
        // registration.
        let host = unsafe { registration.host.as_ref() };
        let Some(alloc) = host.alloc else {
            result.status = AXION_COMMAND_ERROR;
            return;
        };
        let len = reply.len() as u32;
        // SAFETY: `alloc` uses the host allocator; the host copies and frees
        // this buffer after the handler returns.
        let ptr = unsafe { alloc(len) } as *mut u8;
        if ptr.is_null() {
            result.status = AXION_COMMAND_ERROR;
            return;
        }
        // SAFETY: `ptr` has `len` writable bytes and `reply` has `len` bytes.
        unsafe { std::ptr::copy_nonoverlapping(reply.as_ptr(), ptr, len as usize) };
        result.reply = AxionStr { ptr, len };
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
