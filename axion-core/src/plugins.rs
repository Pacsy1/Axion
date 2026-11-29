//! Plugin management: native Rust plugins plus dynamically loaded v1 C ABI plugins.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::mem::size_of;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use axion_api::abi::{
    AxionBytes, AxionEventContext, AxionEventHeader, AxionEventHandler, AxionHandle,
    AxionHostApiV1, AxionPacketEvent, AxionPlayerChatEvent, AxionPlayerEvent,
    AxionPluginOnDisableFn, AxionPluginOnUnloadFn, AxionPluginV1, AxionServerEvent, AxionStr,
    AxionTaskCallback, AxionTickEvent, AXION_ABI_VERSION, AXION_CAP_MULTI_THREAD_DISPATCH,
    AXION_CAP_PACKET_INTERCEPT, AXION_CAP_SCHEDULER, AXION_EF_CANCELLED, AXION_ERR,
    AXION_HANDLE_NONE, AXION_INVALID_ARG, AXION_OK, AXION_UNSUPPORTED,
};
use axion_api::util::{axion_str, str_from_axion};
use axion_api::{
    EventControl, EventPayload, Plugin, PluginContext, EVENT_PACKET_INBOUND,
    EVENT_PACKET_OUTBOUND, EVENT_PLAYER_CHAT, EVENT_PLAYER_JOIN, EVENT_PLAYER_LEAVE,
    EVENT_SERVER_STARTED, EVENT_SERVER_STARTING, EVENT_SERVER_STOPPED, EVENT_SERVER_STOPPING,
    EVENT_TICK_END, EVENT_TICK_START, FIELD_CHAT_MESSAGE, FIELD_PACKET_PAYLOAD,
    FIELD_PLAYER_NAME,
};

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

type DescriptorFn = unsafe extern "C" fn() -> *const AxionPluginV1;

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

struct CurrentHostGuard(Option<Arc<HostState>>);

impl CurrentHostGuard {
    fn enter(state: Arc<HostState>) -> Self {
        Self(CURRENT_HOST.with(|cell| cell.borrow_mut().replace(state)))
    }
}

impl Drop for CurrentHostGuard {
    fn drop(&mut self) {
        CURRENT_HOST.with(|cell| {
            *cell.borrow_mut() = self.0.take();
        });
    }
}

fn current_host() -> Option<Arc<HostState>> {
    CURRENT_HOST.with(|cell| cell.borrow().clone())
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
    HOST_REGISTRY.get_or_init(|| Mutex::new(HostRegistry {
        owners: HashMap::new(),
    }))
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
    let mut registry = registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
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
    let registry = registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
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
}

impl HostState {
    fn new(shared: Arc<SharedState>) -> Self {
        Self {
            shared: Arc::downgrade(&shared),
            subscriptions: Mutex::new(SubscriptionTable::default()),
            tasks: Mutex::new(TaskTable::default()),
            owned_handles: Mutex::new(Vec::new()),
        }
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
        delay_ticks: u32,
        callback: AxionTaskCallback,
        userdata: *mut c_void,
    ) -> u64 {
        if callback as usize == 0 {
            return AXION_HANDLE_NONE;
        }
        let id = next_handle();
        let due = self
            .shared
            .upgrade()
            .map_or(delay_ticks as u64, |shared| shared.tick() + delay_ticks as u64);
        self.tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .insert(
                id,
                ScheduledTask {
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
        let due: Vec<ScheduledTask> = {
            let mut table = self
                .tasks
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let ids: Vec<u64> = table
                .entries
                .iter()
                .filter(|(_, task)| task.due <= tick)
                .map(|(id, _)| *id)
                .collect();
            let tasks: Vec<ScheduledTask> = ids
                .iter()
                .filter_map(|id| table.entries.remove(id))
                .collect();
            for id in ids {
                unregister_owner(id);
            }
            tasks
        };
        for task in due {
            let _host = CurrentHostGuard::enter(self.clone());
            // SAFETY: the plugin supplied this callback through `schedule` and
            // remains loaded (v1 plugins are never unloaded from the process).
            unsafe { (task.callback)(task.userdata as *mut c_void, tick) };
        }
    }

    /// Dispatches a Rust event to subscribed C handlers in priority order.
    fn dispatch(self: &Arc<Self>, event_type: u32, payload: &EventPayload, control: &mut EventControl) {
        let _host = CurrentHostGuard::enter(self.clone());
        let mut subscriptions: Vec<Arc<CSubscription>> = self
            .subscriptions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .values()
            .filter(|subscription| subscription.event_type == event_type)
            .cloned()
            .collect();
        subscriptions.sort_by_key(|subscription| (subscription.priority, subscription.id));
        if subscriptions.is_empty() {
            return;
        }

        for subscription in subscriptions {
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
                    call_handler(subscription.handler, &ctx, &mut event)
                }
                EventPayload::Player {
                    player,
                    name,
                    uuid,
                } => {
                    let mut event = AxionPlayerEvent {
                        header: header(event_type, size_of::<AxionPlayerEvent>(), control),
                        player: *player,
                        name: axion_str(name),
                        uuid_be: *uuid,
                        reserved: [0; 2],
                    };
                    call_handler(subscription.handler, &ctx, &mut event)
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
                    call_handler(subscription.handler, &ctx, &mut event)
                }
                EventPayload::Tick { tick, delta_ns } => {
                    let mut event = AxionTickEvent {
                        header: header(event_type, size_of::<AxionTickEvent>(), control),
                        tick: *tick,
                        delta_ns: *delta_ns,
                    };
                    call_handler(subscription.handler, &ctx, &mut event)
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
                    call_handler(subscription.handler, &ctx, &mut event)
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

    /// Removes all subscriptions/tasks and their global handle registrations.
    fn shutdown(&self) {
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
        let handles: Vec<u64> = std::mem::take(
            &mut *self
                .owned_handles
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
        let mut registry = registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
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
fn call_handler<T>(handler: AxionEventHandler, ctx: &AxionEventContext, event: &mut T) -> u32 {
    // SAFETY: `event` is a live stack value of the correct `#[repr(C)]` type;
    // its first field is `AxionEventHeader`. The plugin retains no pointers.
    unsafe {
        handler(ctx, event as *mut T as *const c_void);
        let header = &*(event as *const T as *const AxionEventHeader);
        header.flags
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
    /// Plugin handle passed to lifecycle callbacks.
    pub handle: u64,
    /// Deliberately retained: v1 plugins are not unloaded from the process.
    _library: *mut c_void,
    on_disable: Option<AxionPluginOnDisableFn>,
    on_unload: Option<AxionPluginOnUnloadFn>,
}

/// Manages native and dynamic plugins for one server instance.
pub struct PluginManager {
    events: Arc<axion_api::EventRegistry>,
    shared: Arc<SharedState>,
    host_state: Arc<HostState>,
    /// Keeps the Rust-side event bridges registered.
    bridges: Vec<axion_api::Subscription>,
    native: Vec<(Arc<dyn Plugin>, PluginContext)>,
    dynamic: Vec<LoadedPlugin>,
}

impl PluginManager {
    /// Creates a manager and installs the C ABI event bridges.
    pub fn new(shared: Arc<SharedState>) -> Self {
        let events = shared.events().clone();
        let host_state = Arc::new(HostState::new(shared.clone()));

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
        let ctx = PluginContext::new(self.events.clone(), self.shared.clone());
        plugin
            .on_load(&ctx)
            .map_err(|error| format!("{} on_load failed: {error}", meta.name))?;
        plugin
            .on_enable(&ctx)
            .map_err(|error| format!("{} on_enable failed: {error}", meta.name))?;
        self.shared
            .log(2, &format!("loaded native plugin {} v{}", meta.name, meta.version));
        self.native.push((plugin, ctx));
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

        if descriptor.struct_size as usize != size_of::<AxionPluginV1>()
            || descriptor.version != 1
            || descriptor.min_host_abi > AXION_ABI_VERSION
        {
            unsafe { dlclose(library) };
            return Err(format!("{name}: incompatible plugin descriptor"));
        }
        // SAFETY: descriptor strings are static borrowed UTF-8 by ABI contract.
        let plugin_name = unsafe { str_from_axion(descriptor.name) }.to_owned();
        let api_version = unsafe { str_from_axion(descriptor.api_version) }.to_owned();

        let handle = next_handle();
        register_owner(handle, &self.host_state, OwnerKind::Plugin);
        let _host = CurrentHostGuard::enter(self.host_state.clone());

        let Some(on_load) = descriptor.on_load else {
            unregister_owner(handle);
            unsafe { dlclose(library) };
            return Err(format!("{name}: missing on_load entry point"));
        };
        // SAFETY: `HOST_API` is static and lives for the whole process; the plugin
        // handle is unique and registered in the host registry.
        let status = unsafe { on_load(&HOST_API, handle) };
        if status != AXION_OK {
            unregister_owner(handle);
            unsafe { dlclose(library) };
            return Err(format!("{plugin_name}: on_load returned {status}"));
        }
        if let Some(on_enable) = descriptor.on_enable {
            // SAFETY: the plugin was loaded above and is never unloaded in v0.1.
            let status = unsafe { on_enable(handle) };
            if status != AXION_OK {
                if let Some(on_disable) = descriptor.on_disable {
                    unsafe { on_disable(handle) };
                }
                if let Some(on_unload) = descriptor.on_unload {
                    unsafe { on_unload() };
                }
                unregister_owner(handle);
                unsafe { dlclose(library) };
                return Err(format!("{plugin_name}: on_enable returned {status}"));
            }
        }
        self.shared
            .log(2, &format!("loaded plugin {plugin_name} v{api_version} from {name}"));
        self.dynamic.push(LoadedPlugin {
            name: plugin_name,
            api_version,
            path: path.to_path_buf(),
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
            .map(|(plugin, _)| plugin.meta().name)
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
        for (plugin, _) in self.native.drain(..) {
            plugin.on_disable();
        }
        for plugin in self.dynamic.drain(..) {
            let _host = CurrentHostGuard::enter(self.host_state.clone());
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
        // SAFETY: ABI strings are valid UTF-8 for the duration of the call.
        shared.log(level, str_from_axion(message));
    }
}

unsafe extern "C" fn host_capabilities() -> u32 {
    AXION_CAP_PACKET_INTERCEPT | AXION_CAP_SCHEDULER | AXION_CAP_MULTI_THREAD_DISPATCH
}

unsafe extern "C" fn host_get_api(
    _name: AxionStr,
    _version: u32,
    _out: *mut *const c_void,
    _out_size: *mut u32,
) -> u32 {
    AXION_UNSUPPORTED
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
    if ctx.is_null() || (value.ptr.is_null() && value.len != 0) {
        return AXION_INVALID_ARG;
    }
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
    let bytes = if value.len == 0 {
        &[][..]
    } else {
        // SAFETY: the plugin supplies a readable buffer of `len` bytes for the call.
        unsafe { std::slice::from_raw_parts(value.ptr, value.len as usize) }
    };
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
    let id = state.schedule(delay_ticks, callback, userdata);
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
