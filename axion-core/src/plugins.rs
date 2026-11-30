//! Plugin management: native Rust plugins plus dynamically loaded v1 C ABI plugins.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::mem::size_of;
use std::os::unix::ffi::OsStrExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use axion_api::abi::{
    AxionBytes, AxionCommandArgs, AxionCommandHandler, AxionCommandInvocation, AxionCommandResult,
    AxionCommandSource, AxionCommandsApiV1, AxionEventContext, AxionEventHandler, AxionEventHeader,
    AxionHandle, AxionHostApiV1, AxionPacketEvent, AxionPlayerChatEvent, AxionPlayerEvent,
    AxionPluginOnDisableFn, AxionPluginOnUnloadFn, AxionPluginV1, AxionServerEvent, AxionStr,
    AxionTaskCallback, AxionTickEvent, AXION_ABI_VERSION, AXION_CAP_MULTI_THREAD_DISPATCH,
    AXION_CAP_PACKET_INTERCEPT, AXION_CAP_SCHEDULER, AXION_COMMANDS_API_NAME,
    AXION_COMMANDS_API_VERSION, AXION_COMMAND_ERROR, AXION_COMMAND_SOURCE_CONSOLE,
    AXION_COMMAND_SOURCE_PLAYER, AXION_EF_CANCELLED, AXION_ERR, AXION_HANDLE_NONE,
    AXION_INVALID_ARG, AXION_OK, AXION_UNSUPPORTED, AXION_VERSION_MISMATCH,
};
use axion_api::command::{CommandHandle, CommandHandler, CommandRegistrar, CommandStatus};
use axion_api::util::{axion_str, bytes_from_axion_checked, str_from_axion_checked};
use axion_api::{
    EventControl, EventPayload, Plugin, PluginContext, EVENT_PACKET_INBOUND, EVENT_PACKET_OUTBOUND,
    EVENT_PLAYER_CHAT, EVENT_PLAYER_JOIN, EVENT_PLAYER_LEAVE, EVENT_SERVER_STARTED,
    EVENT_SERVER_STARTING, EVENT_SERVER_STOPPED, EVENT_SERVER_STOPPING, EVENT_TICK_END,
    EVENT_TICK_START, FIELD_CHAT_MESSAGE, FIELD_PACKET_PAYLOAD, FIELD_PLAYER_NAME,
};

use crate::plugin_data;
use crate::SharedState;

#[link(name = "dl")]
extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn malloc(size: usize) -> *mut c_void;
    fn free(ptr: *mut c_void);
}

const RTLD_NOW: c_int = 2;
const RTLD_LOCAL: c_int = 0;
const EVENT_CONTEXT_MAGIC: u32 = 0x4158_4e31; // "AXN1"
const HOST_FAILURE_BUDGET: u32 = 3;
const DATA_DIR_API_NAME: &str = "axion.data_dir.v1";
const DATA_DIR_API_VERSION: u32 = 1;

/// Optional host extension for plugin-owned files.
///
/// This is a new ABI-neutral extension discovered through `get_api`; it does
/// not change any frozen v1 structure. Every call takes the plugin handle, and
/// the host rejects handles that do not match the currently executing plugin.
#[repr(C)]
struct AxionDataDirApiV1 {
    struct_size: u32,
    version: u32,
    read_file: Option<unsafe extern "C" fn(AxionHandle, AxionStr, *mut AxionBytes) -> u32>,
    write_file: Option<unsafe extern "C" fn(AxionHandle, AxionStr, AxionBytes) -> u32>,
}

static DATA_DIR_API: AxionDataDirApiV1 = AxionDataDirApiV1 {
    struct_size: size_of::<AxionDataDirApiV1>() as u32,
    version: DATA_DIR_API_VERSION,
    read_file: Some(host_data_dir_read),
    write_file: Some(host_data_dir_write),
};

/// Extension table for plugin command registration (no frozen struct changes).
static COMMANDS_API: AxionCommandsApiV1 = AxionCommandsApiV1 {
    struct_size: size_of::<AxionCommandsApiV1>() as u32,
    version: AXION_COMMANDS_API_VERSION,
    register: Some(host_command_register),
    unregister: Some(host_command_unregister),
};

const SUPPORTED_HOST_API_NAMES: &[(&str, u32, u32)] = &[
    (
        DATA_DIR_API_NAME,
        DATA_DIR_API_VERSION,
        size_of::<AxionDataDirApiV1>() as u32,
    ),
    (
        AXION_COMMANDS_API_NAME,
        AXION_COMMANDS_API_VERSION,
        size_of::<AxionCommandsApiV1>() as u32,
    ),
];

type DescriptorFn = unsafe extern "C" fn() -> *const AxionPluginV1;

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

fn call_plugin_callback<T>(
    plugin: &str,
    callback: &str,
    action: impl FnOnce() -> T,
) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(action))
        .map_err(|panic| format!("{plugin}: {callback} panicked: {}", panic_message(panic)))
}

fn reject_unknown_required_flags(descriptor: &AxionPluginV1, name: &str) -> Result<(), String> {
    let known_flags = 0u32;
    let unknown = descriptor.flags & !known_flags;
    if unknown != 0 {
        return Err(format!(
            "{name}: descriptor requires unknown plugin flags 0x{unknown:08x} (flags=0x{:08x})",
            descriptor.flags
        ));
    }
    Ok(())
}

fn validate_descriptor(descriptor: &AxionPluginV1, name: &str) -> Result<(), (u32, String)> {
    if descriptor.struct_size as usize != size_of::<AxionPluginV1>() || descriptor.version != 1 {
        return Err((
            AXION_VERSION_MISMATCH,
            format!(
                "{name}: incompatible plugin descriptor (size={} version={} expected_size={} expected_version=1)",
                descriptor.struct_size,
                descriptor.version,
                size_of::<AxionPluginV1>()
            ),
        ));
    }
    if descriptor.min_host_abi > AXION_ABI_VERSION {
        return Err((
            AXION_VERSION_MISMATCH,
            format!(
                "{name}: ABI version mismatch before on_load (min_host_abi={} host_abi={})",
                descriptor.min_host_abi, AXION_ABI_VERSION
            ),
        ));
    }
    if let Err(err) = reject_unknown_required_flags(descriptor, name) {
        return Err((AXION_INVALID_ARG, format!("{err} before on_load")));
    }
    Ok(())
}

/// Process-wide host table handed to every v1 plugin.
static HOST_API: AxionHostApiV1 = AxionHostApiV1 {
    struct_size: size_of::<AxionHostApiV1>() as u32,
    version: 1,
    abi_version: AXION_ABI_VERSION,
    reserved: 0,
    log: Some(host_log),
    capabilities: Some(host_capabilities),
    get_api: Some(host_get_api),
    subscribe: Some(host_subscribe),
    unsubscribe: Some(host_unsubscribe),
    replace_field: Some(host_replace_field),
    schedule: Some(host_schedule),
    cancel_task: Some(host_cancel_task),
    tick: Some(host_tick),
    alloc: Some(host_alloc),
    free: Some(host_free),
};

thread_local! {
    static EVENT_CAPTURES: RefCell<Vec<EventCapture>> = const { RefCell::new(Vec::new()) };
    static CURRENT_HOST: RefCell<Option<Arc<HostState>>> = const { RefCell::new(None) };
    static CURRENT_PLUGIN: Cell<u64> = const { Cell::new(0) };
}

#[derive(Default)]
struct EventCapture {
    replacements: Vec<(u32, Vec<u8>)>,
}

fn with_capture<T>(action: impl FnOnce() -> T) -> (T, Vec<(u32, Vec<u8>)>) {
    EVENT_CAPTURES.with(|stack| stack.borrow_mut().push(EventCapture::default()));
    let result = action();
    let replacements = EVENT_CAPTURES.with(|stack| {
        stack
            .borrow_mut()
            .pop()
            .map(|capture| capture.replacements)
            .unwrap_or_default()
    });
    (result, replacements)
}

struct CurrentHostGuard {
    host: Option<Arc<HostState>>,
    plugin: u64,
}

impl CurrentHostGuard {
    fn enter(state: Arc<HostState>) -> Self {
        Self::enter_for(state, 0)
    }

    fn enter_for(state: Arc<HostState>, plugin: u64) -> Self {
        Self {
            host: CURRENT_HOST.with(|cell| cell.borrow_mut().replace(state)),
            plugin: CURRENT_PLUGIN.with(|cell| cell.replace(plugin)),
        }
    }
}

impl Drop for CurrentHostGuard {
    fn drop(&mut self) {
        CURRENT_HOST.with(|cell| {
            *cell.borrow_mut() = self.host.take();
        });
        CURRENT_PLUGIN.with(|cell| cell.set(self.plugin));
    }
}

fn current_host() -> Option<Arc<HostState>> {
    CURRENT_HOST.with(|cell| cell.borrow().clone())
}

fn current_plugin() -> u64 {
    CURRENT_PLUGIN.with(Cell::get)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnerKind {
    Plugin,
    Subscription,
    Task,
}

struct Owner {
    state: Weak<HostState>,
    kind: OwnerKind,
}

struct HostRegistry {
    owners: HashMap<u64, Owner>,
}

static HOST_REGISTRY: OnceLock<Mutex<HostRegistry>> = OnceLock::new();

fn registry() -> &'static Mutex<HostRegistry> {
    HOST_REGISTRY.get_or_init(|| {
        Mutex::new(HostRegistry {
            owners: HashMap::new(),
        })
    })
}

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(0);

fn next_handle() -> u64 {
    loop {
        let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed) + 1;
        if handle != AXION_HANDLE_NONE {
            return handle;
        }
    }
}

fn register_owner(handle: u64, state: &Arc<HostState>, kind: OwnerKind) {
    let mut registry = registry().lock().unwrap_or_else(|error| error.into_inner());
    state
        .owned_handles
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(handle);
    registry.owners.insert(
        handle,
        Owner {
            state: Arc::downgrade(state),
            kind,
        },
    );
}

fn owner(handle: u64) -> Option<(Arc<HostState>, OwnerKind)> {
    let registry = registry().lock().unwrap_or_else(|error| error.into_inner());
    let owner = registry.owners.get(&handle)?;
    Some((owner.state.upgrade()?, owner.kind))
}

fn unregister_owner(handle: u64) {
    registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .owners
        .remove(&handle);
}

// `userdata` is retained for future ABI extensions; v1 handlers receive the
// subscription handle through their event context instead.
#[allow(dead_code)]
#[derive(Clone)]
struct CSubscription {
    id: u64,
    plugin: u64,
    event_type: u32,
    priority: i32,
    handler: AxionEventHandler,
    userdata: usize,
}

#[derive(Default)]
struct SubscriptionTable {
    entries: HashMap<u64, Arc<CSubscription>>,
}

struct ScheduledTask {
    plugin: u64,
    due: u64,
    callback: AxionTaskCallback,
    userdata: usize,
}

#[derive(Default)]
struct TaskTable {
    entries: HashMap<u64, ScheduledTask>,
}

/// State behind the C ABI function pointers for one server instance.
struct HostState {
    shared: Weak<SharedState>,
    subscriptions: Mutex<SubscriptionTable>,
    tasks: Mutex<TaskTable>,
    owned_handles: Mutex<Vec<u64>>,
    plugin_dirs: Mutex<HashMap<u64, PathBuf>>,
    command_owners: Mutex<HashMap<u64, Vec<CommandHandle>>>,
}

impl HostState {
    fn new(shared: Arc<SharedState>) -> Self {
        Self {
            shared: Arc::downgrade(&shared),
            subscriptions: Mutex::new(SubscriptionTable::default()),
            tasks: Mutex::new(TaskTable::default()),
            owned_handles: Mutex::new(Vec::new()),
            plugin_dirs: Mutex::new(HashMap::new()),
            command_owners: Mutex::new(HashMap::new()),
        }
    }

    fn set_plugin_dir(&self, plugin: u64, dir: PathBuf) {
        self.plugin_dirs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(plugin, dir);
    }

    fn plugin_dir(&self, plugin: u64) -> Option<PathBuf> {
        self.plugin_dirs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&plugin)
            .cloned()
    }

    fn remove_plugin_dir(&self, plugin: u64) {
        self.plugin_dirs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&plugin);
    }

    /// Wraps a C command handler and registers it with the shared dispatcher.
    fn register_command(
        self: &Arc<Self>,
        plugin: u64,
        namespace: &str,
        name: &str,
        permission_node: &str,
        handler: AxionCommandHandler,
        userdata: usize,
    ) -> Option<CommandHandle> {
        let shared = self.shared.upgrade()?;
        let state = Arc::clone(self);
        let wrapped: CommandHandler = Arc::new(move |invocation| {
            let arg_strings: Vec<AxionStr> =
                invocation.args.iter().map(|arg| axion_str(arg)).collect();
            let args = AxionCommandArgs {
                size: size_of::<AxionCommandArgs>() as u16,
                version: 1,
                count: arg_strings.len() as u32,
                items: arg_strings.as_ptr(),
            };
            let source = match &invocation.source {
                axion_api::CommandSource::Console => AxionCommandSource {
                    kind: AXION_COMMAND_SOURCE_CONSOLE,
                    player: AXION_HANDLE_NONE,
                    name: axion_str("CONSOLE"),
                },
                axion_api::CommandSource::Player { player, name } => AxionCommandSource {
                    kind: AXION_COMMAND_SOURCE_PLAYER,
                    player: *player,
                    name: axion_str(name),
                },
            };
            let event = AxionCommandInvocation {
                size: size_of::<AxionCommandInvocation>() as u16,
                version: 1,
                source,
                args,
                raw_input: axion_str(&invocation.raw_input),
                userdata: userdata as *mut c_void,
            };
            let mut result = AxionCommandResult {
                size: size_of::<AxionCommandResult>() as u16,
                version: 1,
                status: AXION_COMMAND_ERROR,
                reply: AxionStr {
                    ptr: std::ptr::null(),
                    len: 0,
                },
            };
            let _guard = CurrentHostGuard::enter_for(state.clone(), plugin);
            let call = catch_unwind(AssertUnwindSafe(|| unsafe { handler(&event, &mut result) }));
            // Command replies are host allocations so their lifetime does not
            // depend on the plugin handler's stack frame.
            let free_reply = || {
                if !result.reply.ptr.is_null() {
                    unsafe { host_free(result.reply.ptr as *mut c_void) };
                }
            };
            if let Err(panic) = call {
                free_reply();
                let message = panic_message(panic);
                if let Some(shared) = state.shared.upgrade() {
                    shared.log(
                        0,
                        &format!("plugin command failed: plugin_id={plugin}: {message}"),
                    );
                    shared.events().disable_plugin(plugin);
                }
                return axion_api::CommandResult::error("Plugin command handler failed");
            }
            if result.size as usize != size_of::<AxionCommandResult>() || result.version != 1 {
                free_reply();
                return axion_api::CommandResult::error(
                    "Plugin command returned an invalid result",
                );
            }
            let status = CommandStatus::from_code(result.status).unwrap_or(CommandStatus::Error);
            let reply = match unsafe { str_from_axion_checked(result.reply) } {
                Ok("") => None,
                Ok(value) => Some(value.to_owned()),
                Err(_) => {
                    free_reply();
                    return axion_api::CommandResult::error(
                        "Plugin command returned an invalid reply",
                    );
                }
            };
            free_reply();
            axion_api::CommandResult { status, reply }
        });
        let handle = shared
            .commands()
            .register_plugin(namespace, name, permission_node, wrapped)
            .ok()?;
        self.command_owners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(plugin)
            .or_default()
            .push(handle);
        Some(handle)
    }

    fn unregister_command(&self, plugin: u64, handle: CommandHandle) -> bool {
        let mut owners = self
            .command_owners
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(handles) = owners.get_mut(&plugin) else {
            return false;
        };
        let Some(position) = handles.iter().position(|value| *value == handle) else {
            return false;
        };
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        if !shared.commands().unregister_plugin(handle) {
            return false;
        }
        handles.remove(position);
        if handles.is_empty() {
            owners.remove(&plugin);
        }
        true
    }

    /// Drops every registration owned by `plugin`, including when the plugin
    /// was disabled by the failure budget rather than a clean shutdown.
    fn disable_commands(&self, plugin: u64) {
        let handles = self
            .command_owners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&plugin)
            .unwrap_or_default();
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        for handle in handles {
            shared.commands().unregister_plugin(handle);
        }
    }

    fn shared_events(&self) -> Option<Arc<axion_api::EventRegistry>> {
        self.shared.upgrade().map(|s| s.events().clone())
    }

    fn subscribe(
        self: &Arc<Self>,
        plugin: u64,
        event_type: u32,
        priority: i32,
        handler: AxionEventHandler,
        userdata: *mut c_void,
    ) -> u64 {
        if handler as usize == 0 {
            return AXION_HANDLE_NONE;
        }
        let id = next_handle();
        let subscription = Arc::new(CSubscription {
            id,
            plugin,
            event_type,
            priority,
            handler,
            userdata: userdata as usize,
        });
        self.subscriptions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .insert(id, subscription);
        register_owner(id, self, OwnerKind::Subscription);
        id
    }

    fn unsubscribe(self: &Arc<Self>, plugin: u64, subscription: u64) -> bool {
        let removed = self
            .subscriptions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .get(&subscription)
            .is_some_and(|entry| entry.plugin == plugin || plugin == AXION_HANDLE_NONE);
        if removed {
            self.subscriptions
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .entries
                .remove(&subscription);
            unregister_owner(subscription);
        }
        removed
    }

    fn schedule(
        self: &Arc<Self>,
        plugin: u64,
        delay_ticks: u32,
        callback: AxionTaskCallback,
        userdata: *mut c_void,
    ) -> u64 {
        if callback as usize == 0 {
            return AXION_HANDLE_NONE;
        }
        let id = next_handle();
        let due = self.shared.upgrade().map_or(delay_ticks as u64, |shared| {
            shared.tick() + delay_ticks as u64
        });
        self.tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .insert(
                id,
                ScheduledTask {
                    plugin,
                    due,
                    callback,
                    userdata: userdata as usize,
                },
            );
        register_owner(id, self, OwnerKind::Task);
        id
    }

    fn cancel_task(&self, task: u64) -> bool {
        let removed = self
            .tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .remove(&task)
            .is_some();
        if removed {
            unregister_owner(task);
        }
        removed
    }

    /// Invokes all tasks due at or before `tick` on the calling thread.
    fn run_due_tasks(self: &Arc<Self>, tick: u64) {
        let due: Vec<(u64, ScheduledTask)> = {
            let mut table = self.tasks.lock().unwrap_or_else(|error| error.into_inner());
            let ids: Vec<u64> = table
                .entries
                .iter()
                .filter(|(_, task)| task.due <= tick)
                .map(|(id, _)| *id)
                .collect();
            let mut tasks = Vec::new();
            for id in ids {
                if let Some(task) = table.entries.remove(&id) {
                    tasks.push((id, task));
                }
                unregister_owner(id);
            }
            tasks
        };
        for (task_id, task) in due {
            let plugin = task.plugin;
            let _host = CurrentHostGuard::enter_for(self.clone(), plugin);
            let result = catch_unwind(AssertUnwindSafe(|| unsafe {
                (task.callback)(task.userdata as *mut c_void, tick)
            }));
            if let Err(panic) = result {
                let msg = panic_message(panic);
                if let Some(events) = self.shared_events() {
                    if let Some(shared) = self.shared.upgrade() {
                        shared.log(
                            0,
                            &format!(
                                "plugin handler failed: plugin_id={plugin} event_id=task:{task_id}: {msg}"
                            ),
                        );
                    }
                    events.disable_plugin(plugin);
                }
            }
        }
    }

    /// Dispatches a Rust event to subscribed C handlers in priority order.
    fn dispatch(
        self: &Arc<Self>,
        event_type: u32,
        payload: &EventPayload,
        control: &mut EventControl,
    ) {
        let _host = CurrentHostGuard::enter(self.clone());
        let disabled: std::collections::HashSet<u64> = self
            .shared_events()
            .map(|e| {
                // snapshot by checking known plugin owners is expensive; rely on registry disabled set via handler_count? No, use is_plugin_disabled per sub.
                let _ = e;
                std::collections::HashSet::new()
            })
            .unwrap_or_default();
        let _ = disabled;
        let mut subscriptions: Vec<Arc<CSubscription>> = self
            .subscriptions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .values()
            .filter(|subscription| {
                subscription.event_type == event_type
                    && !self
                        .shared_events()
                        .is_some_and(|events| events.is_plugin_disabled(subscription.plugin))
            })
            .cloned()
            .collect();
        subscriptions.sort_by_key(|subscription| (subscription.priority, subscription.id));
        if subscriptions.is_empty() {
            return;
        }

        for subscription in subscriptions {
            let _plugin_guard = CurrentHostGuard::enter_for(self.clone(), subscription.plugin);
            let ctx = AxionEventContext {
                size: size_of::<AxionEventContext>() as u32,
                version: 1,
                subscription: subscription.id,
                host: &HOST_API,
                event_type,
                reserved: EVENT_CONTEXT_MAGIC,
            };
            let (flags, replacements) = with_capture(|| match payload {
                EventPayload::Server { tick } => {
                    let mut event = AxionServerEvent {
                        header: header(event_type, size_of::<AxionServerEvent>(), control),
                        tick: *tick,
                    };
                    call_handler(
                        subscription.plugin,
                        event_type,
                        subscription.handler,
                        &ctx,
                        &mut event,
                    )
                }
                EventPayload::Player { player, name, uuid } => {
                    let mut event = AxionPlayerEvent {
                        header: header(event_type, size_of::<AxionPlayerEvent>(), control),
                        player: *player,
                        name: axion_str(name),
                        uuid_be: *uuid,
                        reserved: [0; 2],
                    };
                    call_handler(
                        subscription.plugin,
                        event_type,
                        subscription.handler,
                        &ctx,
                        &mut event,
                    )
                }
                EventPayload::PlayerChat {
                    player,
                    name,
                    uuid,
                    message,
                } => {
                    let base = AxionPlayerEvent {
                        header: header(event_type, size_of::<AxionPlayerChatEvent>(), control),
                        player: *player,
                        name: axion_str(name),
                        uuid_be: *uuid,
                        reserved: [0; 2],
                    };
                    let mut event = AxionPlayerChatEvent {
                        base,
                        message: axion_str(message),
                    };
                    call_handler(
                        subscription.plugin,
                        event_type,
                        subscription.handler,
                        &ctx,
                        &mut event,
                    )
                }
                EventPayload::Tick { tick, delta_ns } => {
                    let mut event = AxionTickEvent {
                        header: header(event_type, size_of::<AxionTickEvent>(), control),
                        tick: *tick,
                        delta_ns: *delta_ns,
                    };
                    call_handler(
                        subscription.plugin,
                        event_type,
                        subscription.handler,
                        &ctx,
                        &mut event,
                    )
                }
                EventPayload::Packet {
                    connection,
                    player,
                    packet_kind,
                    direction,
                    phase,
                    payload: bytes,
                } => {
                    let mut event = AxionPacketEvent {
                        header: header(event_type, size_of::<AxionPacketEvent>(), control),
                        connection: *connection,
                        player: *player,
                        packet_kind: *packet_kind,
                        direction: *direction,
                        phase: *phase,
                        reserved8: [0; 2],
                        payload: AxionBytes {
                            ptr: bytes.as_ptr(),
                            len: bytes.len() as u32,
                        },
                    };
                    call_handler(
                        subscription.plugin,
                        event_type,
                        subscription.handler,
                        &ctx,
                        &mut event,
                    )
                }
            });
            // Apply immediately so later handlers observe earlier replacements.
            for (field, value) in replacements {
                control.replace_field(field, value);
            }
            if flags & AXION_EF_CANCELLED != 0 {
                control.cancel();
            }
        }
    }

    /// Removes all subscriptions/tasks/commands and their handle registrations.
    fn shutdown(&self) {
        let command_handles: Vec<CommandHandle> = self
            .command_owners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .values()
            .flatten()
            .copied()
            .collect();
        if let Some(shared) = self.shared.upgrade() {
            for handle in command_handles {
                shared.commands().unregister_plugin(handle);
            }
        }
        self.command_owners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.subscriptions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .clear();
        self.tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .clear();
        self.plugin_dirs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        let handles: Vec<u64> = std::mem::take(
            &mut *self
                .owned_handles
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
        let mut registry = registry().lock().unwrap_or_else(|error| error.into_inner());
        for handle in handles {
            registry.owners.remove(&handle);
        }
    }
}

fn header(event_type: u32, size: usize, control: &EventControl) -> AxionEventHeader {
    AxionEventHeader {
        size: size as u16,
        version: 1,
        event_type,
        flags: if control.is_cancelled() {
            AXION_EF_CANCELLED
        } else {
            0
        },
        reserved: [0; 2],
    }
}

/// Every event struct starts with `AxionEventHeader`, so flags can be read uniformly.
fn call_handler<T>(
    plugin: u64,
    event_type: u32,
    handler: AxionEventHandler,
    ctx: &AxionEventContext,
    event: &mut T,
) -> u32 {
    let result = catch_unwind(AssertUnwindSafe(|| unsafe {
        handler(ctx, event as *mut T as *const c_void);
        let header = &*(event as *const T as *const AxionEventHeader);
        header.flags
    }));
    match result {
        Ok(flags) => flags,
        Err(panic) => {
            let msg = panic_message(panic);
            if let Some(state) = current_host() {
                if let Some(shared) = state.shared.upgrade() {
                    shared.log(
                        0,
                        &format!(
                            "plugin handler failed: plugin_id={plugin} event_id={event_type}: {msg}"
                        ),
                    );
                    shared.events().disable_plugin(plugin);
                }
            }
            0
        }
    }
}

fn field_allowed(event_type: u32, field: u32) -> bool {
    match event_type {
        EVENT_PLAYER_JOIN | EVENT_PLAYER_LEAVE => field == FIELD_PLAYER_NAME,
        EVENT_PLAYER_CHAT => field == FIELD_CHAT_MESSAGE || field == FIELD_PLAYER_NAME,
        EVENT_PACKET_INBOUND | EVENT_PACKET_OUTBOUND => field == FIELD_PACKET_PAYLOAD,
        _ => false,
    }
}

/// Loaded dynamic plugin metadata.
#[derive(Debug)]
pub struct LoadedPlugin {
    /// Plugin name from the v1 descriptor.
    pub name: String,
    /// API version string from the v1 descriptor.
    pub api_version: String,
    /// Library path.
    pub path: PathBuf,
    /// Host-resolved private data directory for this plugin.
    pub data_dir: PathBuf,
    /// Plugin handle passed to lifecycle callbacks.
    pub handle: u64,
    /// Deliberately retained: v1 plugins are not unloaded from the process.
    _library: *mut c_void,
    on_disable: Option<AxionPluginOnDisableFn>,
    on_unload: Option<AxionPluginOnUnloadFn>,
}

/// Registrar handed to one native plugin.
///
/// It records the plugin's command handles so `on_disable` can remove all of
/// them without affecting commands owned by other plugins.
struct NativeCommandRegistrar {
    commands: Arc<crate::console::CommandDispatcher>,
    handles: Mutex<Vec<CommandHandle>>,
}

impl NativeCommandRegistrar {
    fn new(shared: &Arc<SharedState>) -> Self {
        Self {
            commands: shared.commands().clone(),
            handles: Mutex::new(Vec::new()),
        }
    }

    fn clear(&self) {
        let handles = std::mem::take(
            &mut *self
                .handles
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
        for handle in handles {
            self.commands.unregister_plugin(handle);
        }
    }
}

impl CommandRegistrar for NativeCommandRegistrar {
    fn register(
        &self,
        namespace: &str,
        name: &str,
        permission_node: &str,
        handler: CommandHandler,
    ) -> Result<CommandHandle, String> {
        let handle = self
            .commands
            .register_plugin(namespace, name, permission_node, handler)?;
        self.handles
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(handle);
        Ok(handle)
    }

    fn unregister(&self, handle: CommandHandle) -> bool {
        if !self.commands.unregister_plugin(handle) {
            return false;
        }
        self.handles
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|value| *value != handle);
        true
    }
}

/// Manages native and dynamic plugins for one server instance.
pub struct PluginManager {
    events: Arc<axion_api::EventRegistry>,
    shared: Arc<SharedState>,
    host_state: Arc<HostState>,
    /// Keeps the Rust-side event bridges registered.
    bridges: Vec<axion_api::Subscription>,
    native: Vec<NativePlugin>,
    dynamic: Vec<LoadedPlugin>,
}

struct NativePlugin {
    plugin: Arc<dyn Plugin>,
    // Retained so the lifecycle context (and its services) outlive all hooks.
    _ctx: PluginContext,
    commands: Arc<NativeCommandRegistrar>,
}

impl PluginManager {
    /// Creates a manager and installs the C ABI event bridges.
    pub fn new(shared: Arc<SharedState>) -> Self {
        let events = shared.events().clone();
        let host_state = Arc::new(HostState::new(shared.clone()));

        events.set_failure_budget(HOST_FAILURE_BUDGET);
        let host_state_for_failures = host_state.clone();
        events.set_failure_handler(move |plugin, event_id, message| {
            if let Some(shared) = host_state_for_failures.shared.upgrade() {
                shared.log(
                    0,
                    &format!(
                        "plugin handler failed: plugin_id={plugin} event_id={event_id}: {message}"
                    ),
                );
            }
            // A disabled plugin must not keep callable commands.
            host_state_for_failures.disable_commands(plugin);
        });

        let mut bridges = Vec::new();
        for event_type in [
            EVENT_SERVER_STARTING,
            EVENT_SERVER_STARTED,
            EVENT_SERVER_STOPPING,
            EVENT_SERVER_STOPPED,
            EVENT_PLAYER_JOIN,
            EVENT_PLAYER_LEAVE,
            EVENT_PLAYER_CHAT,
            EVENT_TICK_START,
            EVENT_TICK_END,
            EVENT_PACKET_INBOUND,
            EVENT_PACKET_OUTBOUND,
        ] {
            let host_state = host_state.clone();
            bridges.push(events.subscribe(event_type, 0, move |payload, control| {
                host_state.dispatch(event_type, payload, control);
            }));
        }
        Self {
            events,
            shared,
            host_state,
            bridges,
            native: Vec::new(),
            dynamic: Vec::new(),
        }
    }

    /// Registers and enables an in-process Rust plugin.
    pub fn add_native(&mut self, plugin: Arc<dyn Plugin>) -> Result<(), String> {
        let meta = plugin.meta();
        if self.plugin_names().contains(&meta.name) {
            return Err(format!("duplicate plugin name `{}`", meta.name));
        }
        let data_dir = plugin_data::prepare_plugin_data_dir(&self.shared.config(), &meta.name)?;
        let commands = Arc::new(NativeCommandRegistrar::new(&self.shared));
        let ctx = PluginContext::with_data_dir(self.events.clone(), self.shared.clone(), data_dir)
            .with_commands(commands.clone() as Arc<dyn CommandRegistrar>);
        if let Err(error) = plugin.on_load(&ctx) {
            commands.clear();
            return Err(format!("{} on_load failed: {error}", meta.name));
        }
        if let Err(error) = plugin.on_enable(&ctx) {
            plugin.on_disable();
            commands.clear();
            return Err(format!("{} on_enable failed: {error}", meta.name));
        }
        self.shared.log(
            2,
            &format!("loaded native plugin {} v{}", meta.name, meta.version),
        );
        self.native.push(NativePlugin {
            plugin,
            _ctx: ctx,
            commands,
        });
        Ok(())
    }

    /// Loads all `.so` plugins from a directory (one level deep).
    pub fn load_dir(&mut self, directory: &Path) -> Vec<String> {
        let mut errors = Vec::new();
        if !directory.exists() {
            if let Err(error) = std::fs::create_dir_all(directory) {
                return vec![format!("could not create {}: {error}", directory.display())];
            }
        }
        let Ok(entries) = std::fs::read_dir(directory) else {
            return vec![format!("could not read {}", directory.display())];
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("so"))
            .collect();
        paths.sort();
        for path in paths {
            if let Err(error) = self.load_file(&path) {
                errors.push(error);
            }
        }
        errors
    }

    /// Loads and enables one cdylib plugin.
    pub fn load_file(&mut self, path: &Path) -> Result<(), String> {
        let name = path.display().to_string();
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("{name}: path contains a NUL byte"))?;
        // SAFETY: `dlerror` takes no arguments and returns a borrowed message.
        unsafe { dlerror() };
        // SAFETY: `c_path` is a live NUL-terminated path; flags request immediate
        // resolution without making symbols globally visible.
        let library = unsafe { dlopen(c_path.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
        if library.is_null() {
            return Err(format!("{name}: {}", last_dlerror()));
        }

        let getter_symbol = CString::new("axion_plugin_descriptor_v1").unwrap();
        // SAFETY: clear any stale loader error before resolving this symbol.
        unsafe { dlerror() };
        // SAFETY: `library` is a live handle returned by `dlopen` above.
        let getter = unsafe { dlsym(library, getter_symbol.as_ptr()) };
        let descriptor = if !getter.is_null() {
            // SAFETY: the symbol is the documented v1 descriptor getter.
            let descriptor_fn: DescriptorFn = unsafe { std::mem::transmute(getter) };
            // SAFETY: the getter is expected to return a pointer to a static descriptor.
            let pointer = unsafe { descriptor_fn() };
            if pointer.is_null() {
                // SAFETY: `library` came from `dlopen` and has not been closed.
                unsafe { dlclose(library) };
                return Err(format!("{name}: descriptor getter returned null"));
            }
            // SAFETY: the pointer is non-null and static by ABI contract.
            unsafe { &*pointer }
        } else {
            let static_symbol = CString::new("AXION_PLUGIN_V1").unwrap();
            // SAFETY: clear the expected "symbol not found" error before retrying.
            unsafe { dlerror() };
            // SAFETY: `library` is live; this static descriptor is an alternative export.
            let pointer = unsafe { dlsym(library, static_symbol.as_ptr()) } as *const AxionPluginV1;
            if pointer.is_null() {
                unsafe { dlclose(library) };
                return Err(format!("{name}: no v1 descriptor export"));
            }
            // SAFETY: the static descriptor is exported by the plugin crate.
            unsafe { &*pointer }
        };

        let plugin_name = match unsafe { str_from_axion_checked(descriptor.name) } {
            Ok(value) if !value.is_empty() => value.to_owned(),
            Ok(_) => {
                unsafe { dlclose(library) };
                return Err(format!("{name}: descriptor has an empty plugin name"));
            }
            Err(status) => {
                unsafe { dlclose(library) };
                return Err(format!(
                    "{name}: invalid plugin name string in descriptor (status={status})"
                ));
            }
        };
        if let Err((_status, err)) = validate_descriptor(descriptor, &plugin_name) {
            unsafe { dlclose(library) };
            self.shared.log(0, &err);
            return Err(err);
        }
        if self.plugin_names().contains(&plugin_name) {
            unsafe { dlclose(library) };
            return Err(format!("duplicate plugin name `{plugin_name}`"));
        }
        let data_dir =
            match plugin_data::prepare_plugin_data_dir(&self.shared.config(), &plugin_name) {
                Ok(dir) => dir,
                Err(error) => {
                    unsafe { dlclose(library) };
                    self.shared.log(0, &error);
                    return Err(error);
                }
            };
        let api_version = match unsafe { str_from_axion_checked(descriptor.api_version) } {
            Ok(v) => v.to_owned(),
            Err(status) => {
                unsafe { dlclose(library) };
                let err = format!(
                    "{plugin_name}: invalid api_version string in descriptor (status={status})"
                );
                self.shared.log(0, &err);
                return Err(err);
            }
        };

        let handle = next_handle();
        register_owner(handle, &self.host_state, OwnerKind::Plugin);
        self.host_state.set_plugin_dir(handle, data_dir.clone());
        let _host = CurrentHostGuard::enter_for(self.host_state.clone(), handle);

        let Some(on_load) = descriptor.on_load else {
            unregister_owner(handle);
            self.host_state.remove_plugin_dir(handle);
            unsafe { dlclose(library) };
            return Err(format!("{name}: missing on_load entry point"));
        };
        // SAFETY: `HOST_API` is static and lives for the whole process; the plugin
        // handle is unique and registered in the host registry.
        let status = match call_plugin_callback(&plugin_name, "on_load", || unsafe {
            on_load(&HOST_API, handle)
        }) {
            Ok(status) => status,
            Err(err) => {
                unregister_owner(handle);
                self.host_state.remove_plugin_dir(handle);
                unsafe { dlclose(library) };
                self.shared.log(0, &err);
                return Err(err);
            }
        };
        if status != AXION_OK {
            unregister_owner(handle);
            self.host_state.remove_plugin_dir(handle);
            unsafe { dlclose(library) };
            return Err(format!("{plugin_name}: on_load returned {status}"));
        }
        if let Some(on_enable) = descriptor.on_enable {
            // SAFETY: the plugin was loaded above and is never unloaded in v0.1.
            let status = match call_plugin_callback(&plugin_name, "on_enable", || unsafe {
                on_enable(handle)
            }) {
                Ok(status) => status,
                Err(err) => {
                    if let Some(on_disable) = descriptor.on_disable {
                        let _ = call_plugin_callback(&plugin_name, "on_disable", || unsafe {
                            on_disable(handle)
                        });
                    }
                    if let Some(on_unload) = descriptor.on_unload {
                        let _ = call_plugin_callback(&plugin_name, "on_unload", || unsafe {
                            on_unload()
                        });
                    }
                    unregister_owner(handle);
                    self.host_state.remove_plugin_dir(handle);
                    unsafe { dlclose(library) };
                    self.shared.log(0, &err);
                    return Err(err);
                }
            };
            if status != AXION_OK {
                if let Some(on_disable) = descriptor.on_disable {
                    let _ = call_plugin_callback(&plugin_name, "on_disable", || unsafe {
                        on_disable(handle)
                    });
                }
                if let Some(on_unload) = descriptor.on_unload {
                    let _ =
                        call_plugin_callback(&plugin_name, "on_unload", || unsafe { on_unload() });
                }
                unregister_owner(handle);
                self.host_state.remove_plugin_dir(handle);
                unsafe { dlclose(library) };
                return Err(format!("{plugin_name}: on_enable returned {status}"));
            }
        }
        self.shared.log(
            2,
            &format!("loaded plugin {plugin_name} v{api_version} from {name}"),
        );
        self.dynamic.push(LoadedPlugin {
            name: plugin_name,
            api_version,
            path: path.to_path_buf(),
            data_dir,
            handle,
            _library: library,
            on_disable: descriptor.on_disable,
            on_unload: descriptor.on_unload,
        });
        Ok(())
    }

    /// Number of loaded plugins, native and dynamic.
    pub fn plugin_count(&self) -> usize {
        self.native.len() + self.dynamic.len()
    }

    /// Names of all loaded plugins.
    pub fn plugin_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .native
            .iter()
            .map(|entry| entry.plugin.meta().name)
            .collect();
        names.extend(self.dynamic.iter().map(|plugin| plugin.name.clone()));
        names
    }

    /// Runs scheduled plugin tasks that are due.
    pub fn tick(&self, tick: u64) {
        self.host_state.run_due_tasks(tick);
    }

    /// Disables all plugins. Called during shutdown, after all events are emitted.
    pub fn shutdown(&mut self) {
        for entry in self.native.drain(..) {
            entry.plugin.on_disable();
            entry.commands.clear();
        }
        for plugin in self.dynamic.drain(..) {
            let _host = CurrentHostGuard::enter_for(self.host_state.clone(), plugin.handle);
            if let Some(on_disable) = plugin.on_disable {
                // SAFETY: the library is still loaded (v0.1 never calls `dlclose`).
                unsafe { on_disable(plugin.handle) };
            }
            if let Some(on_unload) = plugin.on_unload {
                // SAFETY: see above.
                unsafe { on_unload() };
            }
        }
        self.host_state.shutdown();
        self.bridges.clear();
    }
}

impl std::fmt::Debug for PluginManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginManager")
            .field("plugins", &self.plugin_names())
            .finish_non_exhaustive()
    }
}

fn last_dlerror() -> String {
    // SAFETY: `dlerror` returns either null or a NUL-terminated static message.
    let pointer = unsafe { dlerror() };
    if pointer.is_null() {
        "unknown dynamic loader error".to_owned()
    } else {
        // SAFETY: the pointer is NUL-terminated by `dlerror`.
        unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    }
}

unsafe extern "C" fn host_log(level: u32, message: AxionStr) {
    if let Some(shared) = current_host().and_then(|state| state.shared.upgrade()) {
        match str_from_axion_checked(message) {
            Ok(msg) => shared.log(level, msg),
            Err(status) => shared.log(
                0,
                &format!("plugin log rejected: invalid AxionStr (status={status})"),
            ),
        }
    }
}

unsafe extern "C" fn host_capabilities() -> u32 {
    AXION_CAP_PACKET_INTERCEPT | AXION_CAP_SCHEDULER | AXION_CAP_MULTI_THREAD_DISPATCH
}

unsafe extern "C" fn host_get_api(
    name: AxionStr,
    version: u32,
    out: *mut *const c_void,
    out_size: *mut u32,
) -> u32 {
    let name = match str_from_axion_checked(name) {
        Ok(name) => name,
        Err(status) => return status,
    };
    if out.is_null() || out_size.is_null() {
        return AXION_INVALID_ARG;
    }

    for (api_name, api_version, struct_size) in SUPPORTED_HOST_API_NAMES {
        if *api_name == name {
            if *api_version != version {
                return AXION_VERSION_MISMATCH;
            }
            let pointer = if *api_name == DATA_DIR_API_NAME {
                &DATA_DIR_API as *const AxionDataDirApiV1 as *const c_void
            } else {
                &COMMANDS_API as *const AxionCommandsApiV1 as *const c_void
            };
            // SAFETY: out pointers are validated above; the table is static and
            // lives for the whole process.
            unsafe {
                *out = pointer;
                *out_size = *struct_size;
            }
            return AXION_OK;
        }
    }

    AXION_UNSUPPORTED
}

/// Resolves the executing plugin's command API caller after checking identity.
fn command_api_caller(plugin: u64) -> Option<Arc<HostState>> {
    if plugin == 0 || current_plugin() != plugin {
        return None;
    }
    let (state, kind) = owner(plugin)?;
    if kind != OwnerKind::Plugin {
        return None;
    }
    let disabled = state
        .shared
        .upgrade()
        .is_some_and(|shared| shared.events().is_plugin_disabled(plugin));
    if disabled {
        return None;
    }
    Some(state)
}

unsafe extern "C" fn host_command_register(
    plugin: AxionHandle,
    namespace: AxionStr,
    name: AxionStr,
    permission_node: AxionStr,
    handler: AxionCommandHandler,
    userdata: *mut c_void,
    out: *mut AxionHandle,
) -> u32 {
    let Some(state) = command_api_caller(plugin) else {
        return AXION_INVALID_ARG;
    };
    if out.is_null() || handler as usize == 0 {
        return AXION_INVALID_ARG;
    }
    let namespace = match str_from_axion_checked(namespace) {
        Ok(value) => value,
        Err(status) => return status,
    };
    let name = match str_from_axion_checked(name) {
        Ok(value) => value,
        Err(status) => return status,
    };
    let permission_node = match str_from_axion_checked(permission_node) {
        Ok(value) => value,
        Err(status) => return status,
    };
    let Some(handle) = state.register_command(
        plugin,
        namespace,
        name,
        permission_node,
        handler,
        userdata as usize,
    ) else {
        return AXION_ERR;
    };
    // SAFETY: the plugin supplied a writable out pointer.
    unsafe { *out = handle.get() };
    AXION_OK
}

unsafe extern "C" fn host_command_unregister(plugin: AxionHandle, command: AxionHandle) -> u32 {
    let Some(state) = command_api_caller(plugin) else {
        return AXION_INVALID_ARG;
    };
    if state.unregister_command(plugin, CommandHandle::from_raw(command)) {
        AXION_OK
    } else {
        AXION_INVALID_ARG
    }
}

/// Resolves the caller's private data root after checking plugin identity.
fn data_dir_root(plugin: u64, path: &str) -> Option<PathBuf> {
    if plugin == 0 || current_plugin() != plugin {
        return None;
    }
    let (state, kind) = owner(plugin)?;
    if kind != OwnerKind::Plugin {
        return None;
    }
    let root = state.plugin_dir(plugin)?;
    plugin_data::resolve_plugin_file(&root, path).ok()?;
    Some(root)
}

unsafe extern "C" fn host_data_dir_read(plugin: u64, path: AxionStr, out: *mut AxionBytes) -> u32 {
    if out.is_null() {
        return AXION_INVALID_ARG;
    }
    // SAFETY: the caller keeps the string alive for this synchronous call.
    let path = match str_from_axion_checked(path) {
        Ok(path) => path,
        Err(status) => return status,
    };
    let Some(root) = data_dir_root(plugin, path) else {
        return AXION_INVALID_ARG;
    };
    let bytes = match plugin_data::read_plugin_file(&root, path) {
        Ok(bytes) => bytes,
        Err(_) => return AXION_ERR,
    };
    let len = bytes.len() as u32;
    // SAFETY: `host_alloc` uses malloc and is safe for the requested length.
    let ptr = unsafe { host_alloc(len) } as *mut u8;
    if len > 0 && ptr.is_null() {
        return AXION_ERR;
    }
    // SAFETY: allocation above has at least `len` writable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, len as usize);
        *out = AxionBytes {
            ptr: ptr as *const u8,
            len,
        };
    }
    AXION_OK
}

unsafe extern "C" fn host_data_dir_write(plugin: u64, path: AxionStr, data: AxionBytes) -> u32 {
    // SAFETY: the caller keeps both slices alive for this synchronous call.
    let path = match str_from_axion_checked(path) {
        Ok(path) => path,
        Err(status) => return status,
    };
    let bytes = match bytes_from_axion_checked(data) {
        Ok(bytes) => bytes,
        Err(status) => return status,
    };
    let Some(root) = data_dir_root(plugin, path) else {
        return AXION_INVALID_ARG;
    };
    match plugin_data::write_plugin_file(&root, path, bytes) {
        Ok(()) => AXION_OK,
        Err(_) => AXION_ERR,
    }
}

unsafe extern "C" fn host_subscribe(
    plugin: AxionHandle,
    event_type: u32,
    priority: i32,
    handler: AxionEventHandler,
    userdata: *mut c_void,
    out: *mut AxionHandle,
) -> u32 {
    let Some((state, kind)) = owner(plugin) else {
        return AXION_ERR;
    };
    if kind != OwnerKind::Plugin || out.is_null() {
        return AXION_INVALID_ARG;
    }
    let id = state.subscribe(plugin, event_type, priority, handler, userdata);
    if id == AXION_HANDLE_NONE {
        return AXION_INVALID_ARG;
    }
    // SAFETY: the plugin supplied a writable out pointer.
    unsafe { *out = id };
    AXION_OK
}

unsafe extern "C" fn host_unsubscribe(plugin: AxionHandle, subscription: AxionHandle) -> u32 {
    let Some((state, kind)) = owner(subscription) else {
        return AXION_ERR;
    };
    if kind != OwnerKind::Subscription {
        return AXION_INVALID_ARG;
    }
    if state.unsubscribe(plugin, subscription) {
        AXION_OK
    } else {
        AXION_INVALID_ARG
    }
}

unsafe extern "C" fn host_replace_field(
    ctx: *const AxionEventContext,
    field: u32,
    value: AxionBytes,
) -> u32 {
    if ctx.is_null() {
        return AXION_INVALID_ARG;
    }
    let bytes = match bytes_from_axion_checked(value) {
        Ok(bytes) => bytes,
        Err(status) => return status,
    };
    // SAFETY: the plugin supplied a readable event context for the call.
    let ctx = unsafe { &*ctx };
    if ctx.size != size_of::<AxionEventContext>() as u32
        || ctx.version != 1
        || ctx.host != &HOST_API
        || ctx.reserved != EVENT_CONTEXT_MAGIC
        || !field_allowed(ctx.event_type, field)
    {
        return AXION_INVALID_ARG;
    }
    EVENT_CAPTURES.with(|stack| {
        let mut stack = stack.borrow_mut();
        match stack.last_mut() {
            Some(capture) => {
                capture.replacements.push((field, bytes.to_vec()));
                AXION_OK
            }
            None => AXION_UNSUPPORTED,
        }
    })
}

unsafe extern "C" fn host_schedule(
    plugin: u64,
    delay_ticks: u32,
    callback: AxionTaskCallback,
    userdata: *mut c_void,
    out: *mut AxionHandle,
) -> u32 {
    let Some((state, kind)) = owner(plugin) else {
        return AXION_ERR;
    };
    if kind != OwnerKind::Plugin || out.is_null() {
        return AXION_INVALID_ARG;
    }
    let id = state.schedule(plugin, delay_ticks, callback, userdata);
    if id == AXION_HANDLE_NONE {
        return AXION_INVALID_ARG;
    }
    // SAFETY: the plugin supplied a writable out pointer.
    unsafe { *out = id };
    AXION_OK
}

unsafe extern "C" fn host_cancel_task(task: AxionHandle) -> u32 {
    let Some((state, kind)) = owner(task) else {
        return AXION_ERR;
    };
    if kind != OwnerKind::Task {
        return AXION_INVALID_ARG;
    }
    if state.cancel_task(task) {
        AXION_OK
    } else {
        AXION_INVALID_ARG
    }
}

unsafe extern "C" fn host_tick() -> u64 {
    current_host()
        .and_then(|state| state.shared.upgrade())
        .map_or(0, |shared| shared.tick())
}

unsafe extern "C" fn host_alloc(size: u32) -> *mut c_void {
    // SAFETY: `malloc` accepts any size and returns null on failure.
    unsafe { malloc(size as usize) }
}

unsafe extern "C" fn host_free(ptr: *mut c_void) {
    if !ptr.is_null() {
        // SAFETY: `ptr` must come from `host_alloc`; that is the ABI contract.
        unsafe { free(ptr) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axion_api::abi::{
        AxionEventContext, AXION_ABI_VERSION, AXION_CAP_MULTI_THREAD_DISPATCH,
        AXION_CAP_PACKET_INTERCEPT, AXION_CAP_SCHEDULER, AXION_INVALID_ARG, AXION_UNSUPPORTED,
        AXION_VERSION_MISMATCH,
    };
    use axion_api::util::axion_str;
    use axion_api::{
        EventPayload, Plugin, PluginContext, PluginError, PluginMeta, EVENT_PLAYER_JOIN,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn test_host() -> (Arc<HostState>, Arc<SharedState>) {
        let shared = SharedState::new(crate::ServerConfig::default());
        (Arc::new(HostState::new(shared.clone())), shared)
    }

    fn test_shared() -> Arc<SharedState> {
        let mut config = crate::ServerConfig::default();
        config.audit_log = false;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        config.data_root =
            std::env::temp_dir().join(format!("axion-plugin-test-{}-{nonce}", std::process::id()));
        SharedState::new(config)
    }

    #[derive(Default)]
    struct CommandPlugin;

    impl Plugin for CommandPlugin {
        fn meta(&self) -> PluginMeta {
            PluginMeta::new("command-plugin", "0.1.0")
        }

        fn on_enable(&self, ctx: &PluginContext) -> Result<(), PluginError> {
            ctx.commands()
                .ok_or_else(|| PluginError::new("missing command registrar"))?
                .register(
                    "native",
                    "ping",
                    "axion.command.native.ping",
                    Arc::new(|_| axion_api::CommandResult::handled_with("native pong")),
                )?;
            Ok(())
        }
    }

    unsafe extern "C" fn c_command_handler(
        _invocation: *const AxionCommandInvocation,
        result: *mut AxionCommandResult,
    ) {
        if result.is_null() {
            return;
        }
        unsafe {
            *result = AxionCommandResult {
                size: size_of::<AxionCommandResult>() as u16,
                version: 1,
                status: axion_api::abi::AXION_COMMAND_HANDLED,
                reply: AxionStr {
                    ptr: std::ptr::null(),
                    len: 0,
                },
            };
        }
    }

    #[test]
    fn descriptor_rejects_min_host_abi_mismatch_before_load() {
        let descriptor = AxionPluginV1 {
            struct_size: size_of::<AxionPluginV1>() as u32,
            version: 1,
            min_host_abi: AXION_ABI_VERSION + 1,
            flags: 0,
            name: axion_str("bad-abi"),
            api_version: axion_str("0.1.0"),
            on_load: None,
            on_enable: None,
            on_disable: None,
            on_unload: None,
        };
        let err = validate_descriptor(&descriptor, "bad-abi").unwrap_err();
        assert_eq!(err.0, AXION_VERSION_MISMATCH);
        assert!(err.1.contains("ABI version mismatch before on_load"));
        assert!(err.1.contains("min_host_abi"));
    }

    #[test]
    fn descriptor_rejects_unknown_required_flags_before_load() {
        let descriptor = AxionPluginV1 {
            struct_size: size_of::<AxionPluginV1>() as u32,
            version: 1,
            min_host_abi: AXION_ABI_VERSION,
            flags: 1 << 31,
            name: axion_str("bad-flags"),
            api_version: axion_str("0.1.0"),
            on_load: None,
            on_enable: None,
            on_disable: None,
            on_unload: None,
        };
        let err = validate_descriptor(&descriptor, "bad-flags").unwrap_err();
        assert_eq!(err.0, AXION_INVALID_ARG);
        assert!(err.1.contains("unknown plugin flags"));
        assert!(err.1.contains("before on_load"));
    }

    #[test]
    fn host_capabilities_and_get_api_are_explicit() {
        let caps = unsafe { host_capabilities() };
        assert_eq!(
            caps,
            AXION_CAP_PACKET_INTERCEPT | AXION_CAP_SCHEDULER | AXION_CAP_MULTI_THREAD_DISPATCH
        );
        assert_eq!(caps & axion_api::abi::AXION_CAP_PLAYER_API, 0);

        let mut out: *const c_void = std::ptr::null();
        let mut out_size: u32 = 99;
        let status =
            unsafe { host_get_api(axion_str("axion.unknown.v1"), 1, &mut out, &mut out_size) };
        assert_eq!(status, AXION_UNSUPPORTED);

        let status = unsafe {
            host_get_api(
                AxionStr {
                    ptr: std::ptr::null(),
                    len: 2,
                },
                1,
                &mut out,
                &mut out_size,
            )
        };
        assert_eq!(status, AXION_INVALID_ARG);

        let mut out: *const c_void = std::ptr::null();
        let mut out_size: u32 = 0;
        let status =
            unsafe { host_get_api(axion_str(DATA_DIR_API_NAME), 1, &mut out, &mut out_size) };
        assert_eq!(status, AXION_OK);
        assert!(!out.is_null());
        assert_eq!(out_size as usize, size_of::<AxionDataDirApiV1>());
    }

    #[test]
    fn data_dir_api_isolates_plugin_files_and_handles() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(format!(
            "target/plugin-data-api-{}-{nonce}",
            std::process::id()
        ));
        let mut config = crate::ServerConfig::default();
        config.data_root = root.clone();
        let shared = SharedState::new(config);
        let host = Arc::new(HostState::new(shared.clone()));

        let handle = next_handle();
        register_owner(handle, &host, OwnerKind::Plugin);
        let dir = plugin_data::prepare_plugin_data_dir(&shared.config(), "data-plugin").unwrap();
        host.set_plugin_dir(handle, dir);
        let other = next_handle();
        register_owner(other, &host, OwnerKind::Plugin);
        let other_dir =
            plugin_data::prepare_plugin_data_dir(&shared.config(), "other-plugin").unwrap();
        host.set_plugin_dir(other, other_dir);

        let mut out: *const c_void = std::ptr::null();
        let mut out_size = 0;
        assert_eq!(
            unsafe { host_get_api(axion_str(DATA_DIR_API_NAME), 1, &mut out, &mut out_size) },
            AXION_OK
        );
        // SAFETY: `host_get_api` returned the static extension table above.
        let api = unsafe { &*(out as *const AxionDataDirApiV1) };
        let read_file = api.read_file.unwrap();
        let write_file = api.write_file.unwrap();
        let value = b"hello";
        let bytes = AxionBytes {
            ptr: value.as_ptr(),
            len: value.len() as u32,
        };
        let path = axion_str("state.txt");

        {
            let _guard = CurrentHostGuard::enter_for(host.clone(), handle);
            assert_eq!(unsafe { write_file(handle, path, bytes) }, AXION_OK);
            let mut read = AxionBytes {
                ptr: std::ptr::null(),
                len: 0,
            };
            assert_eq!(unsafe { read_file(handle, path, &mut read) }, AXION_OK);
            assert_eq!(
                unsafe { std::slice::from_raw_parts(read.ptr, read.len as usize) },
                value
            );
            // SAFETY: `read` was allocated by `host_alloc` above.
            unsafe { host_free(read.ptr as *mut c_void) };

            assert_eq!(
                unsafe { read_file(other, path, &mut read) },
                AXION_INVALID_ARG
            );
            assert_eq!(
                unsafe { write_file(handle, axion_str("../escape"), bytes) },
                AXION_INVALID_ARG
            );
        }
        let mut read = AxionBytes {
            ptr: std::ptr::null(),
            len: 0,
        };
        assert_eq!(
            unsafe { read_file(handle, path, &mut read) },
            AXION_INVALID_ARG
        );
        unregister_owner(handle);
        unregister_owner(other);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn host_replace_field_rejects_invalid_slices_and_context() {
        let bad = AxionBytes {
            ptr: std::ptr::null(),
            len: 3,
        };
        let ctx = AxionEventContext {
            size: size_of::<AxionEventContext>() as u32,
            version: 1,
            subscription: 1,
            host: &HOST_API,
            event_type: EVENT_PLAYER_JOIN,
            reserved: EVENT_CONTEXT_MAGIC,
        };
        assert_eq!(
            unsafe { host_replace_field(&ctx, FIELD_PLAYER_NAME, bad) },
            AXION_INVALID_ARG
        );
        assert_eq!(
            unsafe {
                host_replace_field(
                    std::ptr::null(),
                    FIELD_PLAYER_NAME,
                    AxionBytes {
                        ptr: std::ptr::null(),
                        len: 0,
                    },
                )
            },
            AXION_INVALID_ARG
        );
    }

    #[test]
    fn host_log_rejects_invalid_utf8_without_panicking() {
        let (host, _shared) = test_host();
        let _guard = CurrentHostGuard::enter(host.clone());
        let bad = AxionStr {
            ptr: [0xffu8].as_ptr(),
            len: 1,
        };
        // Should not panic; invalid UTF-8 is rejected with explicit status.
        unsafe { host_log(2, bad) };
    }

    static AFTER_CALLED: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn after_handler(_ctx: *const AxionEventContext, _payload: *const c_void) {
        AFTER_CALLED.store(true, Ordering::SeqCst);
    }

    static OTHER_CALLED: AtomicBool = AtomicBool::new(false);
    unsafe extern "C" fn other_handler(_ctx: *const AxionEventContext, _payload: *const c_void) {
        OTHER_CALLED.store(true, Ordering::SeqCst);
    }

    #[test]
    fn disabled_c_plugin_is_skipped_but_other_handlers_continue() {
        AFTER_CALLED.store(false, Ordering::SeqCst);
        OTHER_CALLED.store(false, Ordering::SeqCst);
        let (host, shared) = test_host();
        let plugin = 42;
        register_owner(plugin, &host, OwnerKind::Plugin);

        host.subscribe(
            plugin,
            EVENT_PLAYER_JOIN,
            0,
            after_handler,
            std::ptr::null_mut(),
        );
        host.subscribe(
            99,
            EVENT_PLAYER_JOIN,
            1,
            other_handler,
            std::ptr::null_mut(),
        );
        shared.events().disable_plugin(plugin);

        let mut control = EventControl::default();
        host.dispatch(
            EVENT_PLAYER_JOIN,
            &EventPayload::Player {
                player: 1,
                name: "Alex".to_owned(),
                uuid: [1; 16],
            },
            &mut control,
        );
        assert!(!AFTER_CALLED.load(Ordering::SeqCst));
        assert!(OTHER_CALLED.load(Ordering::SeqCst));
        unregister_owner(plugin);
    }

    #[test]
    fn native_plugin_commands_are_removed_on_shutdown() {
        let shared = test_shared();
        let mut manager = PluginManager::new(Arc::clone(&shared));
        manager
            .add_native(Arc::new(CommandPlugin))
            .expect("native plugin should load");
        let names = shared.commands().names();
        assert!(names.iter().any(|name| name == "native:ping"));
        assert!(names.iter().any(|name| name == "ping"));
        manager.shutdown();
        let names = shared.commands().names();
        assert!(!names.iter().any(|name| name == "native:ping"));
        assert!(!names.iter().any(|name| name == "ping"));
    }

    #[test]
    fn command_api_registration_is_owner_scoped() {
        let (host, shared) = test_host();
        let plugin = next_handle();
        register_owner(plugin, &host, OwnerKind::Plugin);
        let _guard = CurrentHostGuard::enter_for(Arc::clone(&host), plugin);
        let mut handle = AXION_HANDLE_NONE;
        let status = unsafe {
            host_command_register(
                plugin,
                axion_str("capi"),
                axion_str("ping"),
                axion_str("axion.command.capi.ping"),
                c_command_handler,
                std::ptr::null_mut(),
                &mut handle,
            )
        };
        assert_eq!(status, AXION_OK);
        assert_ne!(handle, AXION_HANDLE_NONE);
        let names = shared.commands().names();
        assert!(names.iter().any(|name| name == "capi:ping"));
        assert!(names.iter().any(|name| name == "ping"));

        let mut duplicate = AXION_HANDLE_NONE;
        assert_eq!(
            unsafe {
                host_command_register(
                    plugin,
                    axion_str("capi"),
                    axion_str("ping"),
                    axion_str("axion.command.capi.ping"),
                    c_command_handler,
                    std::ptr::null_mut(),
                    &mut duplicate,
                )
            },
            AXION_ERR
        );
        assert_eq!(
            unsafe {
                host_command_register(
                    plugin,
                    axion_str(""),
                    axion_str("ping"),
                    axion_str("axion.command.capi.ping"),
                    c_command_handler,
                    std::ptr::null_mut(),
                    &mut duplicate,
                )
            },
            AXION_ERR
        );
        assert_eq!(
            unsafe {
                host_command_register(
                    next_handle(),
                    axion_str("capi"),
                    axion_str("other"),
                    axion_str("axion.command.capi.other"),
                    c_command_handler,
                    std::ptr::null_mut(),
                    &mut duplicate,
                )
            },
            AXION_INVALID_ARG
        );

        assert_eq!(unsafe { host_command_unregister(plugin, handle) }, AXION_OK);
        let names = shared.commands().names();
        assert!(!names.iter().any(|name| name == "capi:ping"));
        assert!(!names.iter().any(|name| name == "ping"));
        unregister_owner(plugin);
    }
}
