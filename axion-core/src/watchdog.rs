//! Tick watchdog for detecting a stalled main loop.
//!
//! The server tick loop records a heartbeat and the phase it is currently in.
//! A dedicated `axion-watchdog` thread samples that heartbeat independently of
//! the main thread, so it can still report a stall when the main thread is
//! blocked. The sampled phase is included in logs and health reasons, which
//! makes it possible to tell whether plugins, autosave or packet handling was
//! responsible without attaching a debugger.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::observability::HealthStatus;
use crate::SharedState;

/// Phase of the tick loop at the time of the last heartbeat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TickPhase {
    /// Between ticks with no active work.
    Idle = 0,
    /// Accepting connections on the listener.
    Accept = 1,
    /// Polling `server.toml` for safe reloads.
    ConfigReload = 2,
    /// Emitting `EVENT_TICK_START`.
    TickStart = 3,
    /// Running native and dynamic plugins.
    Plugins = 4,
    /// Broadcasting periodic time updates.
    Broadcast = 5,
    /// Sending keep-alives and checking timeouts.
    KeepAlive = 6,
    /// Writing player data on the autosave interval.
    Autosave = 7,
    /// Emitting `EVENT_TICK_END`.
    TickEnd = 8,
    /// Writing health and metrics files.
    HealthFiles = 9,
    /// Disconnecting players and stopping plugins.
    Shutdown = 10,
}

impl TickPhase {
    /// Decodes a stored phase, mapping unknown values to [`Self::Idle`].
    pub const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Accept,
            2 => Self::ConfigReload,
            3 => Self::TickStart,
            4 => Self::Plugins,
            5 => Self::Broadcast,
            6 => Self::KeepAlive,
            7 => Self::Autosave,
            8 => Self::TickEnd,
            9 => Self::HealthFiles,
            10 => Self::Shutdown,
            _ => Self::Idle,
        }
    }

    /// Stable numeric value used in the atomic phase slot.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Stable lowercase label used in logs and health reasons.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Accept => "accept",
            Self::ConfigReload => "config-reload",
            Self::TickStart => "tick-start",
            Self::Plugins => "plugins",
            Self::Broadcast => "broadcast",
            Self::KeepAlive => "keep-alive",
            Self::Autosave => "autosave",
            Self::TickEnd => "tick-end",
            Self::HealthFiles => "health-files",
            Self::Shutdown => "shutdown",
        }
    }
}

/// Phase of a client task at the time of its last heartbeat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ClientTaskPhase {
    /// Blocked in a socket read.
    Reading = 0,
    /// Decoding and dispatching an inbound packet.
    HandlingPacket = 1,
    /// Running a plugin event callback.
    PluginEvent = 2,
    /// Writing a reply or disconnect packet.
    Writing = 3,
    /// Saving data and removing the connection.
    Cleanup = 4,
}

impl ClientTaskPhase {
    /// Decodes a stored phase, mapping unknown values to [`Self::Reading`].
    pub const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::HandlingPacket,
            2 => Self::PluginEvent,
            3 => Self::Writing,
            4 => Self::Cleanup,
            _ => Self::Reading,
        }
    }

    /// Stable numeric value used in the atomic phase slot.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Stable lowercase label used in logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reading => "reading",
            Self::HandlingPacket => "handling-packet",
            Self::PluginEvent => "plugin-event",
            Self::Writing => "writing",
            Self::Cleanup => "cleanup",
        }
    }
}

#[derive(Clone, Debug)]
struct ClientTaskState {
    addr: SocketAddr,
    phase: ClientTaskPhase,
    last_activity: Instant,
}

/// A client task that stopped reporting progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StuckClient {
    /// Connection id assigned by the accept loop.
    pub id: u64,
    /// Remote address of the client.
    pub addr: SocketAddr,
    /// Phase sampled at the task's last heartbeat.
    pub phase: ClientTaskPhase,
    /// Milliseconds since that heartbeat.
    pub stale_ms: u64,
}

/// Point-in-time view of the watchdog heartbeat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchdogSnapshot {
    /// Milliseconds since watchdog creation at the last heartbeat.
    pub last_beat_ms: u64,
    /// Phase sampled at the last heartbeat.
    pub phase: TickPhase,
    /// Number of tick stall episodes observed by the monitor thread.
    pub stalls: u64,
    /// Number of stalled client-task samples observed by the monitor.
    pub stuck_task_samples: u64,
}

/// Shared heartbeat written by the tick loop and sampled by the monitor.
#[derive(Debug)]
pub struct Watchdog {
    started: Instant,
    last_beat_ms: AtomicU64,
    phase: AtomicU8,
    stalls: AtomicU64,
    stuck_task_samples: AtomicU64,
    client_tasks: Mutex<HashMap<u64, ClientTaskState>>,
}

impl Default for Watchdog {
    fn default() -> Self {
        Self::new()
    }
}

impl Watchdog {
    /// Creates a watchdog whose first heartbeat is at time zero in [`TickPhase::Idle`].
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            last_beat_ms: AtomicU64::new(0),
            phase: AtomicU8::new(TickPhase::Idle.as_u8()),
            stalls: AtomicU64::new(0),
            stuck_task_samples: AtomicU64::new(0),
            client_tasks: Mutex::new(HashMap::new()),
        }
    }

    /// Milliseconds since this watchdog was created.
    pub fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Records a heartbeat in `phase`.
    pub fn beat(&self, phase: TickPhase) {
        self.last_beat_ms.store(self.elapsed_ms(), Ordering::SeqCst);
        self.phase.store(phase.as_u8(), Ordering::SeqCst);
    }

    /// Reads the current heartbeat without updating it.
    pub fn snapshot(&self) -> WatchdogSnapshot {
        WatchdogSnapshot {
            last_beat_ms: self.last_beat_ms.load(Ordering::SeqCst),
            phase: TickPhase::from_u8(self.phase.load(Ordering::SeqCst)),
            stalls: self.stalls.load(Ordering::Relaxed),
            stuck_task_samples: self.stuck_task_samples.load(Ordering::Relaxed),
        }
    }

    /// Counts one stall episode; used by the monitor thread.
    pub fn record_stall(&self) {
        self.stalls.fetch_add(1, Ordering::Relaxed);
    }

    /// Registers a client task so the monitor can detect a stuck thread.
    pub fn register_client(&self, id: u64, addr: SocketAddr) {
        let mut tasks = self
            .client_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        tasks.insert(
            id,
            ClientTaskState {
                addr,
                phase: ClientTaskPhase::Reading,
                last_activity: Instant::now(),
            },
        );
    }

    /// Records progress in a registered client task.
    pub fn client_beat(&self, id: u64, phase: ClientTaskPhase) {
        let mut tasks = self
            .client_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(task) = tasks.get_mut(&id) {
            task.phase = phase;
            task.last_activity = Instant::now();
        }
    }

    /// Removes a client task when its thread exits.
    pub fn unregister_client(&self, id: u64) {
        let mut tasks = self
            .client_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        tasks.remove(&id);
    }

    /// Returns registered client tasks whose heartbeat is older than `threshold_ms`.
    pub fn stuck_clients(&self, threshold_ms: u64) -> Vec<StuckClient> {
        let tasks = self
            .client_tasks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        let mut stuck: Vec<StuckClient> = tasks
            .iter()
            .filter_map(|(id, task)| {
                let stale_ms = u64::try_from(
                    now.saturating_duration_since(task.last_activity)
                        .as_millis(),
                )
                .unwrap_or(u64::MAX);
                (stale_ms >= threshold_ms).then_some(StuckClient {
                    id: *id,
                    addr: task.addr,
                    phase: task.phase,
                    stale_ms,
                })
            })
            .collect();
        stuck.sort_by_key(|task| task.id);
        stuck
    }

    /// Counts one stuck-client sampling round; used by the monitor thread.
    pub fn record_stuck_sample(&self) {
        self.stuck_task_samples.fetch_add(1, Ordering::Relaxed);
    }
}

/// Spawns the watchdog monitor thread.
///
/// Returns `None` when `threshold_ms` is zero, which disables monitoring. The
/// thread exits as soon as the server stops running, and joins cleanly during
/// shutdown.
pub fn spawn(
    shared: Arc<SharedState>,
    watchdog: Arc<Watchdog>,
    threshold_ms: u64,
) -> Option<JoinHandle<()>> {
    if threshold_ms == 0 {
        return None;
    }
    // Poll faster than the threshold so a fresh heartbeat can clear a stall
    // on the next sample instead of always looking exactly one interval stale.
    let poll = Duration::from_millis(threshold_ms.clamp(10, 500) / 2);
    let log_interval = Duration::from_secs(5);
    let handle = thread::Builder::new()
        .name("axion-watchdog".to_owned())
        .spawn(move || {
            let mut degraded = false;
            let mut last_log = Instant::now().checked_sub(log_interval).unwrap_or_else(Instant::now);
            let mut last_client_log = last_log;
            while shared.running() {
                thread::sleep(poll);
                if !shared.running() {
                    break;
                }
                let snapshot = watchdog.snapshot();
                let stale_ms = watchdog.elapsed_ms().saturating_sub(snapshot.last_beat_ms);
                let health = shared.health();
                if stale_ms >= threshold_ms {
                    if !degraded {
                        watchdog.record_stall();
                        health.metrics().watchdog_stalls.increment();
                        degraded = true;
                    }
                    if last_log.elapsed() >= log_interval {
                        shared.log(
                            0,
                            &format!(
                                "watchdog: tick heartbeat stale for {stale_ms} ms (sampled phase: {})",
                                snapshot.phase.as_str()
                            ),
                        );
                        last_log = Instant::now();
                    }
                    health.degrade(&format!(
                        "tick watchdog: {} phase",
                        snapshot.phase.as_str()
                    ));
                } else if degraded {
                    if health.status() == HealthStatus::Degraded
                        && health
                            .reason()
                            .is_some_and(|reason| reason.starts_with("tick watchdog:"))
                    {
                        health.begin_running();
                    }
                    shared.log(2, "watchdog: tick heartbeat recovered");
                    degraded = false;
                }

                // Client tasks run on their own threads. A blocked read would
                // normally time out, but a plugin callback or a slow socket
                // write can stall a task indefinitely; sample those separately
                // from the tick heartbeat.
                let stuck = watchdog.stuck_clients(threshold_ms.saturating_mul(2));
                if !stuck.is_empty() && last_client_log.elapsed() >= log_interval {
                    watchdog.record_stuck_sample();
                    for task in stuck.iter().take(4) {
                        shared.log(
                            1,
                            &format!(
                                "watchdog: client {} ({}) task stale for {} ms (sampled phase: {})",
                                task.id,
                                task.addr,
                                task.stale_ms,
                                task.phase.as_str()
                            ),
                        );
                    }
                    if stuck.len() > 4 {
                        shared.log(
                            1,
                            &format!("watchdog: {} more client tasks are stale", stuck.len() - 4),
                        );
                    }
                    last_client_log = Instant::now();
                }
            }
        });
    handle.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServerConfig;
    use crate::state::LifecycleState;
    use std::time::Duration;

    #[test]
    fn phases_round_trip_through_stable_values() {
        for phase in [
            TickPhase::Idle,
            TickPhase::Accept,
            TickPhase::ConfigReload,
            TickPhase::TickStart,
            TickPhase::Plugins,
            TickPhase::Broadcast,
            TickPhase::KeepAlive,
            TickPhase::Autosave,
            TickPhase::TickEnd,
            TickPhase::HealthFiles,
            TickPhase::Shutdown,
        ] {
            assert_eq!(TickPhase::from_u8(phase.as_u8()), phase);
            assert!(!phase.as_str().is_empty());
        }
        assert_eq!(TickPhase::from_u8(255), TickPhase::Idle);
    }

    #[test]
    fn heartbeat_records_time_and_phase() {
        let watchdog = Watchdog::new();
        let initial = watchdog.snapshot();
        assert_eq!(initial.phase, TickPhase::Idle);
        assert_eq!(initial.stalls, 0);

        thread::sleep(Duration::from_millis(5));
        watchdog.beat(TickPhase::Plugins);
        let snapshot = watchdog.snapshot();
        assert_eq!(snapshot.phase, TickPhase::Plugins);
        assert!(snapshot.last_beat_ms >= 5);
        assert!(watchdog.elapsed_ms() >= snapshot.last_beat_ms);

        watchdog.record_stall();
        assert_eq!(watchdog.snapshot().stalls, 1);
    }

    #[test]
    fn client_task_phases_round_trip_through_stable_values() {
        for phase in [
            ClientTaskPhase::Reading,
            ClientTaskPhase::HandlingPacket,
            ClientTaskPhase::PluginEvent,
            ClientTaskPhase::Writing,
            ClientTaskPhase::Cleanup,
        ] {
            assert_eq!(ClientTaskPhase::from_u8(phase.as_u8()), phase);
            assert!(!phase.as_str().is_empty());
        }
        assert_eq!(ClientTaskPhase::from_u8(255), ClientTaskPhase::Reading);
    }

    #[test]
    fn stuck_client_tracking_respects_heartbeats_and_unregistration() {
        let watchdog = Watchdog::new();
        let addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        watchdog.register_client(7, addr);
        watchdog.client_beat(7, ClientTaskPhase::PluginEvent);
        assert!(watchdog.stuck_clients(50).is_empty());

        thread::sleep(Duration::from_millis(60));
        let stuck = watchdog.stuck_clients(50);
        assert_eq!(stuck.len(), 1);
        assert_eq!(stuck[0].id, 7);
        assert_eq!(stuck[0].addr, addr);
        assert_eq!(stuck[0].phase, ClientTaskPhase::PluginEvent);
        assert!(stuck[0].stale_ms >= 50);

        watchdog.client_beat(7, ClientTaskPhase::Reading);
        assert!(watchdog.stuck_clients(50).is_empty());
        watchdog.unregister_client(7);
        assert!(watchdog.stuck_clients(0).is_empty());
    }

    #[test]
    fn zero_threshold_disables_the_monitor() {
        let shared = SharedState::new(ServerConfig::default());
        let watchdog = Arc::new(Watchdog::new());
        assert!(spawn(shared, watchdog, 0).is_none());
    }

    #[test]
    fn monitor_reports_and_recovers_from_a_stall() {
        let shared = SharedState::new(ServerConfig::default());
        shared
            .transition_lifecycle(LifecycleState::Starting)
            .unwrap();
        shared
            .transition_lifecycle(LifecycleState::Running)
            .unwrap();
        let watchdog = Arc::new(Watchdog::new());
        watchdog.beat(TickPhase::Idle);
        let handle = spawn(shared.clone(), watchdog.clone(), 20).expect("watchdog thread");

        // No heartbeats are written while the main loop is "blocked".
        thread::sleep(Duration::from_millis(120));
        assert!(watchdog.snapshot().stalls >= 1);
        assert_eq!(shared.health().status(), HealthStatus::Degraded);
        assert!(shared
            .health()
            .reason()
            .is_some_and(|reason| reason.starts_with("tick watchdog:")));
        assert!(shared.health().snapshot().watchdog_stalls >= 1);

        // Regular heartbeats clear the watchdog's degraded state and keep it
        // clear, emulating a recovered tick loop.
        for _ in 0..20 {
            watchdog.beat(TickPhase::Plugins);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(shared.health().status(), HealthStatus::Running);

        shared.stop();
        handle.join().unwrap();
    }
}
