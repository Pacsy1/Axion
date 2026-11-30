//! C ABI v1: the stable binary boundary between Axion and plugins.
//!
//! Every type in this module is `#[repr(C)]` and every exported status code is
//! `u32`.  The ABI is frozen for `AXION_ABI_VERSION == 1`: fields may never be
//! reordered, removed, or resized within that version.  New functionality must
//! be exposed through a new API struct obtained via
//! [`AxionHostApiV1::get_api`] (or by bumping `abi_version`).

use core::ffi::c_void;

/// Current ABI version implemented by this crate.
pub const AXION_ABI_VERSION: u32 = 1;

/// Operation completed successfully.
pub const AXION_OK: u32 = 0;
/// Generic failure; no further information is available across the ABI.
pub const AXION_ERR: u32 = 1;
/// The requested operation or capability is not available.
pub const AXION_UNSUPPORTED: u32 = 2;
/// One or more arguments were invalid (null pointer, bad length, unknown id).
pub const AXION_INVALID_ARG: u32 = 3;
/// The host/plugin ABI versions are incompatible.
pub const AXION_VERSION_MISMATCH: u32 = 4;
/// The supplied output buffer is too small to receive the requested data.
pub const AXION_BUFFER_TOO_SMALL: u32 = 7;

/// Command source: the server console.
pub const AXION_COMMAND_SOURCE_CONSOLE: u32 = 0;
/// Command source: an online player.
pub const AXION_COMMAND_SOURCE_PLAYER: u32 = 1;

/// Command handler result: invocation succeeded.
pub const AXION_COMMAND_HANDLED: u32 = 0;
/// Command handler result: invocation was declined.
pub const AXION_COMMAND_UNHANDLED: u32 = 1;
/// Command handler result: invocation failed.
pub const AXION_COMMAND_ERROR: u32 = 2;

/// Name of the extension API used to register plugin commands.
pub const AXION_COMMANDS_API_NAME: &str = "axion.commands.v1";
/// Version of the extension API used to register plugin commands.
pub const AXION_COMMANDS_API_VERSION: u32 = 1;

/// Opaque host handle. `0` is reserved for "no handle".
pub type AxionHandle = u64;
/// Reserved value meaning "no handle".
pub const AXION_HANDLE_NONE: AxionHandle = 0;

/// Event may be cancelled by setting [`AXION_EF_CANCELLED`].
pub const AXION_EF_CANCELLABLE: u32 = 1 << 0;
/// Event has been cancelled by a handler.
pub const AXION_EF_CANCELLED: u32 = 1 << 1;

/// Host capability: player-related extension API is available.
pub const AXION_CAP_PLAYER_API: u32 = 1 << 0;
/// Host capability: packet interception is available.
pub const AXION_CAP_PACKET_INTERCEPT: u32 = 1 << 1;
/// Host capability: scheduler is available.
pub const AXION_CAP_SCHEDULER: u32 = 1 << 2;
/// Host capability: handlers may be invoked from several threads at once.
pub const AXION_CAP_MULTI_THREAD_DISPATCH: u32 = 1 << 5;

/// A borrowed UTF-8 string. The host/plugin retains ownership.
///
/// `len` is a byte length, not a character count. A null pointer is only valid
/// when `len == 0`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionStr {
    pub ptr: *const u8,
    pub len: u32,
}

// SAFETY: an AxionStr is a read-only view. `ptr` must reference immutable
// UTF-8 that outlives every shared use of this value; this is the contract for
// all ABI strings, including those in exported static descriptors.
unsafe impl Send for AxionStr {}
// SAFETY: see the Send impl above.
unsafe impl Sync for AxionStr {}

/// A borrowed byte slice. The host/plugin retains ownership.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionBytes {
    pub ptr: *const u8,
    pub len: u32,
}

// SAFETY: an AxionBytes is a read-only view. `ptr` must reference immutable
// bytes that outlive every shared use of this value.
unsafe impl Send for AxionBytes {}
// SAFETY: see the Send impl above.
unsafe impl Sync for AxionBytes {}

/// Common prefix of every C event struct.
///
/// `size` is the total size of the concrete event struct in bytes; `version`
/// is the event layout version (currently 1).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionEventHeader {
    pub size: u16,
    pub version: u16,
    pub event_type: u32,
    pub flags: u32,
    pub reserved: [u32; 2],
}

/// Passed to event handlers and task callbacks.
///
/// `host` points at the host API table that dispatched the event and remains
/// valid for the duration of the callback. `subscription` identifies the
/// registration that produced this invocation.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionEventContext {
    pub size: u32,
    pub version: u32,
    pub subscription: u64,
    pub host: *const AxionHostApiV1,
    pub event_type: u32,
    pub reserved: u32,
}

/// Host log sink. `msg` is only valid for the duration of the call.
pub type AxionLogFn = unsafe extern "C" fn(level: u32, msg: AxionStr);
/// Returns the bitmask of `AXION_CAP_*` capabilities.
pub type AxionCapabilitiesFn = unsafe extern "C" fn() -> u32;
/// Resolves an optional extension API. On success writes the interface pointer
/// and its size to `out`/`out_size` and returns [`AXION_OK`].
pub type AxionGetApiFn = unsafe extern "C" fn(
    name: AxionStr,
    version: u32,
    out: *mut *const c_void,
    out_size: *mut u32,
) -> u32;
/// C event handler. `payload` points at the event-specific `#[repr(C)]` struct
/// corresponding to `ctx.event_type`.
pub type AxionEventHandler =
    unsafe extern "C" fn(ctx: *const AxionEventContext, payload: *const c_void);
/// Registers a C event handler. On success writes the subscription handle.
pub type AxionSubscribeFn = unsafe extern "C" fn(
    plugin: AxionHandle,
    event_type: u32,
    priority: i32,
    handler: AxionEventHandler,
    userdata: *mut c_void,
    out: *mut AxionHandle,
) -> u32;
/// Removes a subscription previously returned by [`AxionSubscribeFn`].
pub type AxionUnsubscribeFn =
    unsafe extern "C" fn(plugin: AxionHandle, subscription: AxionHandle) -> u32;
/// Replaces a mutable event field identified by an event-specific field id.
pub type AxionReplaceFieldFn =
    unsafe extern "C" fn(ctx: *const AxionEventContext, field: u32, value: AxionBytes) -> u32;
/// Schedules a task. On success writes the task handle.
pub type AxionScheduleFn = unsafe extern "C" fn(
    plugin: AxionHandle,
    delay_ticks: u32,
    cb: AxionTaskCallback,
    userdata: *mut c_void,
    out: *mut AxionHandle,
) -> u32;
/// Cancels a task previously returned by [`AxionScheduleFn`].
pub type AxionCancelTaskFn = unsafe extern "C" fn(task: AxionHandle) -> u32;
/// Returns the current server tick.
pub type AxionTickFn = unsafe extern "C" fn() -> u64;
/// Allocates `size` bytes with the host allocator; may return null.
pub type AxionAllocFn = unsafe extern "C" fn(size: u32) -> *mut c_void;
/// Frees memory returned by [`AxionAllocFn`].
pub type AxionFreeFn = unsafe extern "C" fn(ptr: *mut c_void);
/// Scheduled task callback. `userdata` is the pointer supplied to `schedule`.
pub type AxionTaskCallback = unsafe extern "C" fn(userdata: *mut c_void, tick: u64);
/// C command handler. All data in `invocation` is borrowed for the call only.
pub type AxionCommandHandler = unsafe extern "C" fn(
    invocation: *const AxionCommandInvocation,
    result: *mut AxionCommandResult,
);
/// Registers a plugin command. On success writes the registration handle.
pub type AxionCommandRegisterFn = unsafe extern "C" fn(
    plugin: AxionHandle,
    namespace: AxionStr,
    name: AxionStr,
    permission_node: AxionStr,
    handler: AxionCommandHandler,
    userdata: *mut c_void,
    out: *mut AxionHandle,
) -> u32;
/// Removes a command registration previously returned by [`AxionCommandRegisterFn`].
pub type AxionCommandUnregisterFn =
    unsafe extern "C" fn(plugin: AxionHandle, command: AxionHandle) -> u32;

/// The v1 host API table supplied to every plugin at load time.
///
/// A `None` function pointer means the host does not implement that entry
/// point; callers must check it before invoking. `struct_size`, `version`, and
/// `abi_version` must be validated by both sides.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionHostApiV1 {
    pub struct_size: u32,
    pub version: u32,
    pub abi_version: u32,
    pub reserved: u32,
    pub log: Option<AxionLogFn>,
    pub capabilities: Option<AxionCapabilitiesFn>,
    pub get_api: Option<AxionGetApiFn>,
    pub subscribe: Option<AxionSubscribeFn>,
    pub unsubscribe: Option<AxionUnsubscribeFn>,
    pub replace_field: Option<AxionReplaceFieldFn>,
    pub schedule: Option<AxionScheduleFn>,
    pub cancel_task: Option<AxionCancelTaskFn>,
    pub tick: Option<AxionTickFn>,
    pub alloc: Option<AxionAllocFn>,
    pub free: Option<AxionFreeFn>,
}

// SAFETY: host tables are immutable for the lifetime of a plugin and their
// entry points must be safe to call from concurrent handlers (or the host
// serializes calls itself).
unsafe impl Send for AxionHostApiV1 {}
// SAFETY: see the Send impl above.
unsafe impl Sync for AxionHostApiV1 {}

impl AxionHostApiV1 {
    /// Invokes `log` if present.
    ///
    /// # Safety
    /// `self` must point at a live, correctly initialized host table and any
    /// borrowed strings passed to it must remain valid for the call.
    pub unsafe fn log(&self, level: u32, msg: &str) -> u32 {
        match self.log {
            Some(f) => {
                f(level, crate::util::axion_str(msg));
                AXION_OK
            }
            None => AXION_UNSUPPORTED,
        }
    }

    /// Returns the host capability bitmask, or `0` if unsupported.
    ///
    /// # Safety
    /// `self` must point at a live, correctly initialized host table.
    pub unsafe fn capabilities(&self) -> u32 {
        self.capabilities.map_or(0, |f| f())
    }

    /// Returns the current tick, or `0` if unsupported.
    ///
    /// # Safety
    /// `self` must point at a live, correctly initialized host table.
    pub unsafe fn tick(&self) -> u64 {
        self.tick.map_or(0, |f| f())
    }

    /// Resolves an extension API; see [`AxionGetApiFn`].
    ///
    /// # Safety
    /// `self` must be live, and `out`/`out_size` must be valid for writes.
    pub unsafe fn get_api(
        &self,
        name: &str,
        version: u32,
        out: *mut *const c_void,
        out_size: *mut u32,
    ) -> u32 {
        match self.get_api {
            Some(f) => f(crate::util::axion_str(name), version, out, out_size),
            None => AXION_UNSUPPORTED,
        }
    }

    /// Registers a C handler; see [`AxionSubscribeFn`].
    ///
    /// # Safety
    /// `self` must be live, `out` must be a valid writable pointer, and
    /// `userdata` must remain valid until unsubscription.
    pub unsafe fn subscribe(
        &self,
        plugin: AxionHandle,
        event_type: u32,
        priority: i32,
        handler: AxionEventHandler,
        userdata: *mut c_void,
        out: *mut AxionHandle,
    ) -> u32 {
        match self.subscribe {
            Some(f) => f(plugin, event_type, priority, handler, userdata, out),
            None => AXION_UNSUPPORTED,
        }
    }

    /// Removes a subscription; see [`AxionUnsubscribeFn`].
    ///
    /// # Safety
    /// `self` must point at a live, correctly initialized host table.
    pub unsafe fn unsubscribe(&self, plugin: AxionHandle, subscription: AxionHandle) -> u32 {
        match self.unsubscribe {
            Some(f) => f(plugin, subscription),
            None => AXION_UNSUPPORTED,
        }
    }

    /// Replaces an event field; see [`AxionReplaceFieldFn`].
    ///
    /// # Safety
    /// `ctx` must be the context of the currently executing event and `value`
    /// must remain valid for the call.
    pub unsafe fn replace_field(
        &self,
        ctx: *const AxionEventContext,
        field: u32,
        value: AxionBytes,
    ) -> u32 {
        match self.replace_field {
            Some(f) => f(ctx, field, value),
            None => AXION_UNSUPPORTED,
        }
    }

    /// Schedules a task; see [`AxionScheduleFn`].
    ///
    /// # Safety
    /// `self` must be live and `out` must be a valid writable pointer.
    pub unsafe fn schedule(
        &self,
        plugin: AxionHandle,
        delay_ticks: u32,
        cb: AxionTaskCallback,
        userdata: *mut c_void,
        out: *mut AxionHandle,
    ) -> u32 {
        match self.schedule {
            Some(f) => f(plugin, delay_ticks, cb, userdata, out),
            None => AXION_UNSUPPORTED,
        }
    }

    /// Cancels a task; see [`AxionCancelTaskFn`].
    ///
    /// # Safety
    /// `self` must point at a live, correctly initialized host table.
    pub unsafe fn cancel_task(&self, task: AxionHandle) -> u32 {
        match self.cancel_task {
            Some(f) => f(task),
            None => AXION_UNSUPPORTED,
        }
    }

    /// Allocates memory using the host allocator, or returns null.
    ///
    /// # Safety
    /// `self` must point at a live, correctly initialized host table.
    pub unsafe fn alloc(&self, size: u32) -> *mut c_void {
        self.alloc.map_or(core::ptr::null_mut(), |f| f(size))
    }

    /// Frees memory obtained from [`AxionHostApiV1::alloc`].
    ///
    /// # Safety
    /// `ptr` must have been returned by the same host's allocator and not
    /// already freed.
    pub unsafe fn free(&self, ptr: *mut c_void) {
        if let Some(f) = self.free {
            f(ptr);
        }
    }
}

/// Plugin lifecycle callback invoked when the host supplies its API table.
pub type AxionPluginOnLoadFn =
    unsafe extern "C" fn(host: *const AxionHostApiV1, plugin: u64) -> u32;
/// Plugin lifecycle callback invoked when the plugin is enabled.
pub type AxionPluginOnEnableFn = unsafe extern "C" fn(plugin: u64) -> u32;
/// Plugin lifecycle callback invoked when the plugin is disabled.
pub type AxionPluginOnDisableFn = unsafe extern "C" fn(plugin: u64);
/// Final plugin lifecycle callback. It receives no plugin handle.
pub type AxionPluginOnUnloadFn = unsafe extern "C" fn();

/// The plugin descriptor a cdylib must expose to the host.
///
/// Produce one with [`crate::export_plugin!`]. All strings are borrowed static
/// UTF-8; all function pointers are optional so hosts can tolerate partial
/// implementations.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionPluginV1 {
    pub struct_size: u32,
    pub version: u32,
    pub min_host_abi: u32,
    pub flags: u32,
    pub name: AxionStr,
    pub api_version: AxionStr,
    pub on_load: Option<AxionPluginOnLoadFn>,
    pub on_enable: Option<AxionPluginOnEnableFn>,
    pub on_disable: Option<AxionPluginOnDisableFn>,
    pub on_unload: Option<AxionPluginOnUnloadFn>,
}

// SAFETY: plugin descriptors are immutable static data; their string pointers
// must reference immutable storage that outlives the descriptor.
unsafe impl Send for AxionPluginV1 {}
// SAFETY: see the Send impl above.
unsafe impl Sync for AxionPluginV1 {}

/// Server lifecycle event. `event_type` is one of the `EVENT_SERVER_*` ids.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionServerEvent {
    pub header: AxionEventHeader,
    pub tick: u64,
}

/// Base payload for player-related events.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionPlayerEvent {
    pub header: AxionEventHeader,
    pub player: u64,
    pub name: AxionStr,
    pub uuid_be: [u8; 16],
    pub reserved: [u32; 2],
}

/// `EVENT_PLAYER_CHAT` payload. `message` may be replaced with field id 0.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionPlayerChatEvent {
    pub base: AxionPlayerEvent,
    pub message: AxionStr,
}

/// `EVENT_TICK_START` / `EVENT_TICK_END` payload.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionTickEvent {
    pub header: AxionEventHeader,
    pub tick: u64,
    pub delta_ns: u64,
}

/// Packet event payload. `direction` is 0 for inbound and 1 for outbound;
/// `phase` is host-defined. `payload` may be replaced with field id 0.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionPacketEvent {
    pub header: AxionEventHeader,
    pub connection: u64,
    pub player: u64,
    pub packet_kind: u32,
    pub direction: u8,
    pub phase: u8,
    pub reserved8: [u8; 2],
    pub payload: AxionBytes,
}

/// Source of a plugin command invocation.
///
/// `kind` is one of the `AXION_COMMAND_SOURCE_*` constants. For player
/// invocations `player` is a connection handle and `name` is the display name;
/// console invocations use `AXION_HANDLE_NONE` and a static `CONSOLE` label.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionCommandSource {
    pub kind: u32,
    pub player: AxionHandle,
    pub name: AxionStr,
}

/// Borrowed array of parsed command arguments.
///
/// `items` points to `count` borrowed UTF-8 strings and is valid for the
/// handler call only. The host retains ownership of the strings.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionCommandArgs {
    pub size: u16,
    pub version: u16,
    pub count: u32,
    pub items: *const AxionStr,
}

/// Invocation data passed to [`AxionCommandHandler`].
///
/// Every pointer in this struct is borrowed for the duration of the handler
/// call. `userdata` is the opaque pointer supplied at registration time.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionCommandInvocation {
    pub size: u16,
    pub version: u16,
    pub source: AxionCommandSource,
    pub args: AxionCommandArgs,
    pub raw_input: AxionStr,
    pub userdata: *mut c_void,
}

/// Typed result written by a C command handler before it returns.
///
/// `status` is one of the `AXION_COMMAND_*` status codes. `reply` must be null
/// (empty) or a buffer allocated with `AxionHostApiV1::alloc`; the host copies
/// the UTF-8 bytes and frees the buffer after the handler returns. This keeps
/// replies valid even when handlers run on different threads.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionCommandResult {
    pub size: u16,
    pub version: u16,
    pub status: u32,
    pub reply: AxionStr,
}

/// Extension table returned by `get_api("axion.commands.v1", 1)`.
///
/// Registrations are owned by the plugin handle passed to `register`; the host
/// rejects handles that do not match the currently executing plugin and drops
/// all registrations when that plugin is disabled.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AxionCommandsApiV1 {
    pub struct_size: u32,
    pub version: u32,
    pub register: Option<AxionCommandRegisterFn>,
    pub unregister: Option<AxionCommandUnregisterFn>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    #[test]
    fn abi_struct_sizes_and_offsets() {
        assert_eq!(size_of::<AxionStr>(), 16);
        assert_eq!(size_of::<AxionBytes>(), 16);
        assert_eq!(size_of::<AxionEventHeader>(), 20);
        assert_eq!(size_of::<AxionEventContext>(), 32);
        assert_eq!(offset_of!(AxionEventContext, host), 16);
        assert_eq!(size_of::<AxionHostApiV1>(), 104);
        assert_eq!(offset_of!(AxionHostApiV1, log), 16);
        assert_eq!(offset_of!(AxionHostApiV1, free), 96);

        assert_eq!(size_of::<AxionPluginV1>(), 80);
        assert_eq!(offset_of!(AxionPluginV1, name), 16);
        assert_eq!(offset_of!(AxionPluginV1, on_load), 48);

        assert_eq!(size_of::<AxionServerEvent>(), 32);
        assert_eq!(offset_of!(AxionServerEvent, tick), 24);
        assert_eq!(size_of::<AxionPlayerEvent>(), 72);
        assert_eq!(offset_of!(AxionPlayerEvent, player), 24);
        assert_eq!(offset_of!(AxionPlayerEvent, uuid_be), 48);
        assert_eq!(size_of::<AxionPlayerChatEvent>(), 88);
        assert_eq!(offset_of!(AxionPlayerChatEvent, message), 72);
        assert_eq!(size_of::<AxionTickEvent>(), 40);
        assert_eq!(offset_of!(AxionTickEvent, delta_ns), 32);
        assert_eq!(size_of::<AxionPacketEvent>(), 64);
        assert_eq!(offset_of!(AxionPacketEvent, payload), 48);

        assert_eq!(size_of::<AxionCommandSource>(), 32);
        assert_eq!(offset_of!(AxionCommandSource, name), 16);
        assert_eq!(size_of::<AxionCommandArgs>(), 16);
        assert_eq!(offset_of!(AxionCommandArgs, items), 8);
        assert_eq!(size_of::<AxionCommandInvocation>(), 80);
        assert_eq!(offset_of!(AxionCommandInvocation, raw_input), 56);
        assert_eq!(size_of::<AxionCommandResult>(), 24);
        assert_eq!(offset_of!(AxionCommandResult, reply), 8);
        assert_eq!(size_of::<AxionCommandsApiV1>(), 24);
        assert_eq!(offset_of!(AxionCommandsApiV1, register), 8);
    }

    #[test]
    fn abi_constants_are_stable() {
        assert_eq!(AXION_ABI_VERSION, 1);
        assert_eq!(AXION_OK, 0);
        assert_eq!(AXION_ERR, 1);
        assert_eq!(AXION_UNSUPPORTED, 2);
        assert_eq!(AXION_INVALID_ARG, 3);
        assert_eq!(AXION_VERSION_MISMATCH, 4);
        assert_eq!(AXION_BUFFER_TOO_SMALL, 7);
        assert_eq!(AXION_HANDLE_NONE, 0);
        assert_eq!(AXION_EF_CANCELLABLE, 1);
        assert_eq!(AXION_EF_CANCELLED, 2);
        assert_eq!(AXION_COMMAND_SOURCE_CONSOLE, 0);
        assert_eq!(AXION_COMMAND_SOURCE_PLAYER, 1);
        assert_eq!(AXION_COMMAND_HANDLED, 0);
        assert_eq!(AXION_COMMAND_UNHANDLED, 1);
        assert_eq!(AXION_COMMAND_ERROR, 2);
        assert_eq!(AXION_COMMANDS_API_VERSION, 1);
    }
}
