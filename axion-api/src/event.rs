//! Thread-safe Rust event registry used by in-process plugins and by the host.

use crate::abi::AXION_HANDLE_NONE;
use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// Field id for the mutable chat message in [`crate::EventControl`].
pub const FIELD_CHAT_MESSAGE: u32 = 0;
/// Field id for the mutable player name in player events.
pub const FIELD_PLAYER_NAME: u32 = 1;
/// Field id for the mutable payload in packet events.
pub const FIELD_PACKET_PAYLOAD: u32 = 0;

/// Native, owned form of an event payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventPayload {
    /// Server lifecycle event.
    Server {
        /// Current tick.
        tick: u64,
    },
    /// Player join/leave event.
    Player {
        /// Opaque player handle.
        player: u64,
        /// Player name at the time of the event.
        name: String,
        /// Player UUID in big-endian byte order.
        uuid: [u8; 16],
    },
    /// Player chat event.
    PlayerChat {
        /// Opaque player handle.
        player: u64,
        /// Player name at the time of the event.
        name: String,
        /// Player UUID in big-endian byte order.
        uuid: [u8; 16],
        /// Original chat message; may be replaced via [`EventControl`].
        message: String,
    },
    /// Tick boundary event.
    Tick {
        /// Current tick.
        tick: u64,
        /// Nanoseconds since the previous tick.
        delta_ns: u64,
    },
    /// Intercepted packet event.
    Packet {
        /// Opaque connection handle.
        connection: u64,
        /// Opaque player handle, if the connection is authenticated.
        player: u64,
        /// One of the `PK_*` constants.
        packet_kind: u32,
        /// `0` for inbound, `1` for outbound.
        direction: u8,
        /// Host-defined processing phase.
        phase: u8,
        /// Raw packet bytes; may be replaced via [`EventControl`].
        payload: Vec<u8>,
    },
}

/// Mutable state handed to every handler during one event dispatch.
#[derive(Clone, Debug, Default)]
pub struct EventControl {
    /// Whether a handler has cancelled the event.
    pub cancelled: bool,
    /// Field replacements in the order they were requested.
    pub field_changes: Vec<(u32, Vec<u8>)>,
}

impl EventControl {
    /// Returns `true` after [`EventControl::cancel`] was called.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    /// Cancels the event. Handlers with lower priorities still run.
    pub fn cancel(&mut self) {
        self.cancelled = true;
    }

    /// Records a replacement for `field`, replacing any earlier value for the
    /// same field so the last write wins.
    pub fn replace_field(&mut self, field: u32, value: impl Into<Vec<u8>>) {
        let value = value.into();
        if let Some((_, existing)) = self.field_changes.iter_mut().find(|(f, _)| *f == field) {
            *existing = value;
        } else {
            self.field_changes.push((field, value));
        }
    }

    /// Convenience wrapper around [`EventControl::replace_field`] for text.
    pub fn replace_field_str(&mut self, field: u32, value: &str) {
        self.replace_field(field, value.as_bytes().to_vec());
    }

    /// Returns the last replacement recorded for `field`, if any.
    pub fn field(&self, field: u32) -> Option<&[u8]> {
        self.field_changes
            .iter()
            .rev()
            .find(|(f, _)| *f == field)
            .map(|(_, v)| v.as_slice())
    }
}

/// A registered native event handler.
pub type EventHandler = Arc<dyn Fn(&EventPayload, &mut EventControl) + Send + Sync>;

/// A registration in an [`EventRegistry`]. Dropping it unsubscribes.
#[derive(Debug)]
pub struct Subscription {
    /// Monotonically increasing registration id.
    pub id: u64,
    /// Weak reference to the owning registry.
    pub registry: Weak<EventRegistry>,
}

impl Subscription {
    /// Creates a subscription handle; normally produced by
    /// [`EventRegistry::subscribe_raw`].
    pub fn new(id: u64, registry: Weak<EventRegistry>) -> Self {
        Self { id, registry }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            registry.unsubscribe(self.id);
        }
    }
}

#[derive(Clone)]
struct Entry {
    id: u64,
    plugin: u64,
    event_type: u32,
    priority: i32,
    handler: EventHandler,
}

type FailureHandler = Arc<dyn Fn(u64, u32, &str) + Send + Sync>;

/// Dispatches native events to handlers ordered by priority, then registration
/// order. Lower priority values run first.
///
/// The internal lock is released before any handler is invoked, so handlers
/// may freely subscribe, unsubscribe, or emit further events.
pub struct EventRegistry {
    next_id: AtomicU64,
    entries: Mutex<Vec<Entry>>,
    failure_budget: Mutex<u32>,
    failures: Mutex<std::collections::HashMap<u64, u32>>,
    disabled_plugins: Mutex<std::collections::HashSet<u64>>,
    failure_handler: Mutex<Option<FailureHandler>>,
}

impl Default for EventRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for EventRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventRegistry")
            .field("handlers", &self.total_handler_count())
            .finish_non_exhaustive()
    }
}

impl EventRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            entries: Mutex::new(Vec::new()),
            failure_budget: Mutex::new(1),
            failures: Mutex::new(std::collections::HashMap::new()),
            disabled_plugins: Mutex::new(std::collections::HashSet::new()),
            failure_handler: Mutex::new(None),
        }
    }

    /// Sets the number of panics/failures a plugin may trigger before it is disabled.
    /// A budget of `0` disables a plugin on first failure.
    pub fn set_failure_budget(&self, budget: u32) {
        *self
            .failure_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = budget;
    }

    /// Installs a host callback invoked when a plugin handler panics.
    pub fn set_failure_handler<F>(&self, handler: F)
    where
        F: Fn(u64, u32, &str) + Send + Sync + 'static,
    {
        *self
            .failure_handler
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(handler));
    }

    /// Returns whether a plugin has been disabled by failure isolation.
    pub fn is_plugin_disabled(&self, plugin: u64) -> bool {
        self.disabled_plugins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&plugin)
    }

    /// Re-enables a plugin and clears its failure count.
    pub fn enable_plugin(&self, plugin: u64) {
        self.disabled_plugins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&plugin);
        self.failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&plugin);
    }

    /// Disables a plugin immediately, preventing further handler dispatch.
    pub fn disable_plugin(&self, plugin: u64) {
        self.disabled_plugins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(plugin);
    }

    /// Registers a handler with an explicit event id and priority.
    ///
    /// The receiver must be an `Arc` so the returned [`Subscription`] can hold
    /// a `Weak` back-reference; ordinary method-call syntax on an
    /// `Arc<EventRegistry>` works as expected.
    pub fn subscribe_raw(
        self: &Arc<Self>,
        event_type: u32,
        priority: i32,
        handler: Arc<dyn Fn(&EventPayload, &mut EventControl) + Send + Sync>,
    ) -> Subscription {
        self.subscribe_for_plugin_raw(0, event_type, priority, handler)
    }

    /// Registers a handler attributed to a plugin id.
    pub fn subscribe_for_plugin_raw(
        self: &Arc<Self>,
        plugin: u64,
        event_type: u32,
        priority: i32,
        handler: Arc<dyn Fn(&EventPayload, &mut EventControl) + Send + Sync>,
    ) -> Subscription {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        debug_assert_ne!(id, AXION_HANDLE_NONE);
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.push(Entry {
            id,
            plugin,
            event_type,
            priority,
            handler,
        });
        Subscription::new(id, Arc::downgrade(self))
    }

    /// Convenience form of [`EventRegistry::subscribe_raw`] taking a closure.
    pub fn subscribe<F>(
        self: &Arc<Self>,
        event_type: u32,
        priority: i32,
        handler: F,
    ) -> Subscription
    where
        F: Fn(&EventPayload, &mut EventControl) + Send + Sync + 'static,
    {
        self.subscribe_raw(event_type, priority, Arc::new(handler))
    }

    /// Convenience form of [`EventRegistry::subscribe_for_plugin_raw`] taking a closure.
    pub fn subscribe_for_plugin<F>(
        self: &Arc<Self>,
        plugin: u64,
        event_type: u32,
        priority: i32,
        handler: F,
    ) -> Subscription
    where
        F: Fn(&EventPayload, &mut EventControl) + Send + Sync + 'static,
    {
        self.subscribe_for_plugin_raw(plugin, event_type, priority, Arc::new(handler))
    }

    /// Removes a registration by id. Returns `true` if one was removed.
    pub fn unsubscribe(&self, id: u64) -> bool {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let before = entries.len();
        entries.retain(|e| e.id != id);
        entries.len() != before
    }

    /// Returns the number of handlers currently registered for `event_type`.
    pub fn handler_count(&self, event_type: u32) -> usize {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .filter(|e| e.event_type == event_type)
            .count()
    }

    /// Returns the total number of registered handlers.
    pub fn total_handler_count(&self) -> usize {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.len()
    }

    fn handlers_for(&self, event_type: u32) -> Vec<(u64, EventHandler)> {
        let disabled = self
            .disabled_plugins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut selected: Vec<(i32, u64, u64, EventHandler)> = entries
            .iter()
            .filter(|e| e.event_type == event_type && !disabled.contains(&e.plugin))
            .map(|e| (e.priority, e.id, e.plugin, e.handler.clone()))
            .collect();
        drop(entries);
        selected.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        selected
            .into_iter()
            .map(|(_, _, plugin, h)| (plugin, h))
            .collect()
    }

    fn panic_message(payload: Box<dyn Any + Send>) -> String {
        if let Some(message) = payload.downcast_ref::<&str>() {
            (*message).to_owned()
        } else if let Some(message) = payload.downcast_ref::<String>() {
            message.clone()
        } else {
            "unknown panic payload".to_owned()
        }
    }

    fn report_failure(&self, plugin: u64, event_type: u32, message: &str) {
        let failure_handler = self
            .failure_handler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(handler) = failure_handler {
            handler(plugin, event_type, message);
        } else {
            eprintln!("plugin handler failed: plugin_id={plugin} event_id={event_type}: {message}");
        }

        let budget = *self
            .failure_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let count = failures.entry(plugin).or_insert(0);
        *count = count.saturating_add(1);
        if *count > budget {
            self.disabled_plugins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(plugin);
        }
    }

    fn dispatch(&self, event_type: u32, payload: &EventPayload, control: &mut EventControl) {
        let mut payload = payload.clone();
        for (plugin, handler) in self.handlers_for(event_type) {
            // Field replacements become visible to every later handler.
            apply_control_fields(&mut payload, control);
            let result = catch_unwind(AssertUnwindSafe(|| {
                handler(&payload, control);
            }));
            if let Err(panic) = result {
                let message = Self::panic_message(panic);
                self.report_failure(plugin, event_type, &message);
            }
        }
    }

    /// Emits a server lifecycle event.
    pub fn emit_server(&self, event_type: u32, tick: u64) {
        let mut control = EventControl::default();
        self.dispatch(event_type, &EventPayload::Server { tick }, &mut control);
    }

    /// Emits a player event and returns whether a handler cancelled it.
    pub fn emit_player(&self, event_type: u32, player: u64, name: &str, uuid: [u8; 16]) -> bool {
        let mut control = EventControl::default();
        self.dispatch(
            event_type,
            &EventPayload::Player {
                player,
                name: name.to_owned(),
                uuid,
            },
            &mut control,
        );
        control.cancelled
    }

    /// Emits `EVENT_PLAYER_CHAT`, returning the (possibly replaced) message.
    /// `None` means the event was cancelled.
    pub fn emit_chat(
        &self,
        player: u64,
        name: &str,
        uuid: [u8; 16],
        message: &str,
    ) -> Option<String> {
        let mut control = EventControl::default();
        self.dispatch(
            crate::EVENT_PLAYER_CHAT,
            &EventPayload::PlayerChat {
                player,
                name: name.to_owned(),
                uuid,
                message: message.to_owned(),
            },
            &mut control,
        );
        if control.cancelled {
            return None;
        }
        Some(match control.field(FIELD_CHAT_MESSAGE) {
            Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            None => message.to_owned(),
        })
    }

    /// Emits a tick boundary event.
    pub fn emit_tick(&self, event_type: u32, tick: u64, delta_ns: u64) {
        let mut control = EventControl::default();
        self.dispatch(
            event_type,
            &EventPayload::Tick { tick, delta_ns },
            &mut control,
        );
    }

    /// Emits a packet event, returning the (possibly replaced) payload.
    /// `None` means the event was cancelled.
    #[allow(clippy::too_many_arguments)]
    pub fn emit_packet(
        &self,
        event_type: u32,
        connection: u64,
        player: u64,
        packet_kind: u32,
        direction: u8,
        phase: u8,
        payload: Vec<u8>,
    ) -> Option<Vec<u8>> {
        let mut control = EventControl::default();
        self.dispatch(
            event_type,
            &EventPayload::Packet {
                connection,
                player,
                packet_kind,
                direction,
                phase,
                payload: payload.clone(),
            },
            &mut control,
        );
        if control.cancelled {
            return None;
        }
        Some(match control.field(FIELD_PACKET_PAYLOAD) {
            Some(bytes) => bytes.to_vec(),
            None => payload,
        })
    }
}

/// Applies accumulated field replacements to a mutable copy of an event payload.
fn apply_control_fields(payload: &mut EventPayload, control: &EventControl) {
    for (field, value) in &control.field_changes {
        let text = std::str::from_utf8(value).ok();
        match (&mut *payload, *field) {
            (EventPayload::Player { name, .. }, FIELD_PLAYER_NAME) => {
                if let Some(text) = text {
                    *name = text.to_owned();
                }
            }
            (EventPayload::PlayerChat { name, .. }, FIELD_PLAYER_NAME) => {
                if let Some(text) = text {
                    *name = text.to_owned();
                }
            }
            (EventPayload::PlayerChat { message, .. }, FIELD_CHAT_MESSAGE) => {
                if let Some(text) = text {
                    *message = text.to_owned();
                }
            }
            (EventPayload::Packet { payload: bytes, .. }, FIELD_PACKET_PAYLOAD) => {
                *bytes = value.clone();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EVENT_PLAYER_CHAT, EVENT_PLAYER_JOIN, EVENT_TICK_START};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn uuid() -> [u8; 16] {
        [7; 16]
    }

    #[test]
    fn priority_order_and_replace_field() {
        let events = Arc::new(EventRegistry::new());
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut subscriptions = Vec::new();

        for priority in [20i32, -10, 0] {
            let order = Arc::clone(&order);
            subscriptions.push(
                events.subscribe(EVENT_PLAYER_CHAT, priority, move |_, control| {
                    order.lock().unwrap().push(priority);
                    if priority == 0 {
                        control.replace_field_str(FIELD_CHAT_MESSAGE, "changed");
                    }
                }),
            );
        }

        let message = events.emit_chat(1, "Alex", uuid(), "original");
        assert_eq!(message.as_deref(), Some("changed"));
        assert_eq!(*order.lock().unwrap(), vec![-10, 0, 20]);
    }

    #[test]
    fn field_replacements_are_visible_to_later_handlers() {
        let events = Arc::new(EventRegistry::new());
        let observed = Arc::new(Mutex::new(Vec::new()));

        let first = Arc::clone(&observed);
        let _first = events.subscribe(EVENT_PLAYER_JOIN, 0, move |payload, control| {
            if let EventPayload::Player { name, .. } = payload {
                first.lock().unwrap().push(name.clone());
            }
            control.replace_field_str(FIELD_PLAYER_NAME, "Renamed");
        });
        let second = Arc::clone(&observed);
        let _second = events.subscribe(EVENT_PLAYER_JOIN, 1, move |payload, _| {
            if let EventPayload::Player { name, .. } = payload {
                second.lock().unwrap().push(name.clone());
            }
        });

        events.emit_player(EVENT_PLAYER_JOIN, 1, "Alex", uuid());
        assert_eq!(*observed.lock().unwrap(), vec!["Alex", "Renamed"]);
    }

    #[test]
    fn cancellation_is_visible_to_later_handlers() {
        let events = Arc::new(EventRegistry::new());
        let observed = Arc::new(AtomicBool::new(false));

        let _first = events.subscribe(EVENT_PLAYER_CHAT, -1, |_, control| control.cancel());
        let observed_clone = Arc::clone(&observed);
        let _second = events.subscribe(EVENT_PLAYER_CHAT, 1, move |_, control| {
            observed_clone.store(control.is_cancelled(), Ordering::SeqCst);
            control.replace_field_str(FIELD_CHAT_MESSAGE, "ignored");
        });

        assert_eq!(events.emit_chat(1, "Alex", uuid(), "original"), None);
        assert!(observed.load(Ordering::SeqCst));
    }

    #[test]
    fn registration_order_is_stable_within_a_priority() {
        let events = Arc::new(EventRegistry::new());
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut subscriptions = Vec::new();
        for tag in ['a', 'b', 'c'] {
            let order = Arc::clone(&order);
            subscriptions.push(events.subscribe(EVENT_TICK_START, 0, move |_, _| {
                order.lock().unwrap().push(tag);
            }));
        }
        events.emit_tick(EVENT_TICK_START, 5, 42);
        assert_eq!(*order.lock().unwrap(), vec!['a', 'b', 'c']);
    }

    #[test]
    fn dropped_subscription_unsubscribes() {
        let events = Arc::new(EventRegistry::new());
        let called = Arc::new(AtomicBool::new(false));
        {
            let called_clone = Arc::clone(&called);
            let _sub = events.subscribe(EVENT_PLAYER_JOIN, 0, move |_, _| {
                called_clone.store(true, Ordering::SeqCst);
            });
            assert_eq!(events.handler_count(EVENT_PLAYER_JOIN), 1);
            assert!(!events.emit_player(EVENT_PLAYER_JOIN, 1, "Alex", uuid()));
            assert!(called.load(Ordering::SeqCst));
        }
        assert_eq!(events.handler_count(EVENT_PLAYER_JOIN), 0);
    }

    #[test]
    fn packet_payload_can_be_replaced() {
        let events = Arc::new(EventRegistry::new());
        let _sub = events.subscribe(crate::EVENT_PACKET_INBOUND, 0, |payload, control| {
            assert!(matches!(payload, EventPayload::Packet { .. }));
            control.replace_field(FIELD_PACKET_PAYLOAD, vec![9, 8, 7]);
        });
        assert_eq!(
            events.emit_packet(
                crate::EVENT_PACKET_INBOUND,
                1,
                2,
                crate::PK_CHAT,
                0,
                0,
                vec![1]
            ),
            Some(vec![9, 8, 7])
        );
    }

    #[test]
    fn disabled_plugin_handlers_are_skipped_but_others_continue() {
        let events = Arc::new(EventRegistry::new());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let _disabled = events.subscribe_for_plugin(7, EVENT_PLAYER_JOIN, 0, move |_, _| {
            calls_clone.fetch_add(1, Ordering::SeqCst);
        });
        let seen = Arc::new(AtomicBool::new(false));
        let seen_clone = Arc::clone(&seen);
        let _later = events.subscribe_for_plugin(8, EVENT_PLAYER_JOIN, 1, move |_, _| {
            seen_clone.store(true, Ordering::SeqCst);
        });

        events.disable_plugin(7);
        assert!(events.is_plugin_disabled(7));
        assert!(!events.emit_player(EVENT_PLAYER_JOIN, 1, "Alex", uuid()));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(seen.load(Ordering::SeqCst));

        events.enable_plugin(7);
        assert!(!events.emit_player(EVENT_PLAYER_JOIN, 1, "Alex", uuid()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
