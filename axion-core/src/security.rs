//! Reusable security gates for login and connection admission.
//!
//! These types are deliberately independent of the accept loop: they keep the
//! state, while the server owner decides where to call them and which disconnect
//! reasons to send. Time-dependent state uses an injectable clock so window
//! expiry and backoff are testable without sleeping. All state is bounded and
//! cleanup order is deterministic (oldest activity, then IP address).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::auth::{offline_uuid, parse_player_uuid, retry_after_message};

/// Default sliding window for login attempts.
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(60);
/// Default number of login attempts allowed per IP within [`DEFAULT_WINDOW`].
pub const DEFAULT_MAX_ATTEMPTS: usize = 5;
/// Default number of failed authentications that trigger a backoff.
pub const DEFAULT_MAX_FAILURES: usize = 3;
/// Default duration an IP is blocked after repeated failed authentication.
pub const DEFAULT_BACKOFF: Duration = Duration::from_secs(30);
/// Default maximum number of IPs retained by [`LoginThrottle`].
pub const DEFAULT_CAPACITY: usize = 4_096;
/// Default maximum number of simultaneous connections from one IP.
pub const DEFAULT_MAX_CONNECTIONS_PER_IP: usize = 8;

/// Why a login was rejected by [`LoginThrottle`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThrottleDecision {
    /// Too many attempts in the sliding window.
    RateLimited {
        /// Time until the oldest in-window attempt expires.
        retry_after: Duration,
    },
    /// Recent failed authentications triggered a backoff.
    Backoff {
        /// Time until the backoff expires.
        retry_after: Duration,
    },
}

impl ThrottleDecision {
    /// Time the peer should wait before trying again.
    pub const fn retry_after(self) -> Duration {
        match self {
            Self::RateLimited { retry_after } | Self::Backoff { retry_after } => retry_after,
        }
    }

    /// Builds a bounded, single-line disconnect reason for this decision.
    pub fn message(self) -> String {
        match self {
            Self::RateLimited { retry_after } => {
                retry_after_message("too many login attempts", retry_after)
            }
            Self::Backoff { retry_after } => {
                retry_after_message("too many failed logins", retry_after)
            }
        }
    }
}

impl fmt::Display for ThrottleDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for ThrottleDecision {}

/// Per-IP sliding-window login throttle with failed-auth backoff.
///
/// [`LoginThrottle::admit`] records an attempt and rejects a peer once
/// `max_attempts` attempts fall inside `window`. [`LoginThrottle::record_failure`]
/// counts failed authentications inside the same window and blocks the peer for
/// `backoff` after `max_failures` failures. A successful login resets all state
/// for that IP via [`LoginThrottle::record_success`].
///
/// Entries are held in an ordered map and cleaned up on every state change.
/// Expired attempts/failures are dropped first, then idle IPs are removed, then
/// the oldest entries are evicted until at most `capacity` IPs remain. Ties are
/// broken by IP address so cleanup is reproducible with the same clock inputs.
///
/// Invalid limits are clamped rather than rejected: a zero window becomes
/// [`DEFAULT_WINDOW`], zero counts become `1`, and a zero backoff disables
/// timed blocking (failures are still counted and reset).
pub struct LoginThrottle {
    window: Duration,
    max_attempts: usize,
    max_failures: usize,
    backoff: Duration,
    capacity: usize,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
    entries: BTreeMap<IpAddr, ThrottleEntry>,
}

#[derive(Debug)]
struct ThrottleEntry {
    attempts: VecDeque<Instant>,
    failures: VecDeque<Instant>,
    blocked_until: Option<Instant>,
    last_seen: Instant,
}

impl ThrottleEntry {
    fn new(now: Instant) -> Self {
        Self {
            attempts: VecDeque::new(),
            failures: VecDeque::new(),
            blocked_until: None,
            last_seen: now,
        }
    }

    fn prune(&mut self, now: Instant, window: Duration) {
        while self.attempts.front().is_some_and(|at| {
            now.checked_duration_since(*at)
                .is_some_and(|age| age >= window)
        }) {
            self.attempts.pop_front();
        }
        while self.failures.front().is_some_and(|at| {
            now.checked_duration_since(*at)
                .is_some_and(|age| age >= window)
        }) {
            self.failures.pop_front();
        }
        if self.blocked_until.is_some_and(|until| now >= until) {
            self.blocked_until = None;
        }
    }

    fn is_idle(&self) -> bool {
        self.attempts.is_empty() && self.failures.is_empty() && self.blocked_until.is_none()
    }
}

impl Default for LoginThrottle {
    fn default() -> Self {
        Self::new(
            DEFAULT_WINDOW,
            DEFAULT_MAX_ATTEMPTS,
            DEFAULT_MAX_FAILURES,
            DEFAULT_BACKOFF,
            DEFAULT_CAPACITY,
        )
    }
}

impl LoginThrottle {
    /// Creates a throttle with explicit limits and the system clock.
    pub fn new(
        window: Duration,
        max_attempts: usize,
        max_failures: usize,
        backoff: Duration,
        capacity: usize,
    ) -> Self {
        Self::with_clock(
            window,
            max_attempts,
            max_failures,
            backoff,
            capacity,
            Instant::now,
        )
    }

    /// Creates a throttle with an injected clock, used for deterministic tests.
    pub fn with_clock(
        window: Duration,
        max_attempts: usize,
        max_failures: usize,
        backoff: Duration,
        capacity: usize,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        Self {
            window: if window.is_zero() {
                DEFAULT_WINDOW
            } else {
                window
            },
            max_attempts: max_attempts.max(1),
            max_failures: max_failures.max(1),
            backoff,
            capacity: capacity.max(1),
            clock: Box::new(clock),
            entries: BTreeMap::new(),
        }
    }

    /// Sliding window used for attempts and failures.
    pub const fn window(&self) -> Duration {
        self.window
    }

    /// Maximum attempts per IP inside the window.
    pub const fn max_attempts(&self) -> usize {
        self.max_attempts
    }

    /// Failed authentications needed to trigger a backoff.
    pub const fn max_failures(&self) -> usize {
        self.max_failures
    }

    /// Duration of a failed-auth backoff; zero disables timed blocking.
    pub const fn backoff(&self) -> Duration {
        self.backoff
    }

    /// Maximum number of IP entries retained by the throttle.
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of currently tracked IPs (including expired entries until cleanup).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no IP is currently tracked.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether `ip` currently has an entry (including an expired one).
    pub fn is_tracked(&self, ip: IpAddr) -> bool {
        self.entries.contains_key(&ip)
    }

    /// Remaining backoff for `ip`, if it is currently blocked.
    pub fn retry_after(&self, ip: IpAddr) -> Option<Duration> {
        let now = (self.clock)();
        let until = self.entries.get(&ip)?.blocked_until?;
        if until > now {
            Some(until.saturating_duration_since(now))
        } else {
            None
        }
    }

    /// Records a login attempt and admits it unless the IP is limited.
    pub fn admit(&mut self, ip: IpAddr) -> Result<(), ThrottleDecision> {
        let now = (self.clock)();
        self.cleanup_at(now);
        let entry = self
            .entries
            .entry(ip)
            .or_insert_with(|| ThrottleEntry::new(now));
        entry.last_seen = now;
        if let Some(until) = entry.blocked_until {
            if until > now {
                return Err(ThrottleDecision::Backoff {
                    retry_after: until.saturating_duration_since(now),
                });
            }
            entry.blocked_until = None;
        }
        entry.prune(now, self.window);
        if entry.attempts.len() >= self.max_attempts {
            let oldest = entry.attempts.front().copied().unwrap_or(now);
            let retry_after = oldest
                .checked_add(self.window)
                .map(|until| until.saturating_duration_since(now))
                .filter(|remaining| !remaining.is_zero())
                .unwrap_or(Duration::from_millis(1));
            return Err(ThrottleDecision::RateLimited { retry_after });
        }
        entry.attempts.push_back(now);
        Ok(())
    }

    /// Records a failed authentication, applying backoff at the failure limit.
    pub fn record_failure(&mut self, ip: IpAddr) {
        let now = (self.clock)();
        self.cleanup_at(now);
        let entry = self
            .entries
            .entry(ip)
            .or_insert_with(|| ThrottleEntry::new(now));
        entry.last_seen = now;
        entry.prune(now, self.window);
        if entry.failures.len() + 1 >= self.max_failures {
            entry.failures.clear();
            entry.blocked_until = now
                .checked_add(self.backoff)
                .filter(|_| !self.backoff.is_zero());
        } else {
            entry.failures.push_back(now);
        }
    }

    /// Clears all throttling state for a successful authentication.
    pub fn record_success(&mut self, ip: IpAddr) {
        let now = (self.clock)();
        self.cleanup_at(now);
        self.entries.remove(&ip);
    }

    /// Removes expired and excess entries, returning how many were removed.
    pub fn cleanup(&mut self) -> usize {
        let now = (self.clock)();
        self.cleanup_at(now)
    }

    fn cleanup_at(&mut self, now: Instant) -> usize {
        for entry in self.entries.values_mut() {
            entry.prune(now, self.window);
        }
        let mut removed = 0;
        self.entries.retain(|_, entry| {
            let keep = !entry.is_idle();
            if !keep {
                removed += 1;
            }
            keep
        });
        if self.entries.len() > self.capacity {
            let mut oldest: Vec<(Instant, IpAddr)> = self
                .entries
                .iter()
                .map(|(ip, entry)| (entry.last_seen, *ip))
                .collect();
            oldest.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
            let excess = self.entries.len() - self.capacity;
            for (_, ip) in oldest.into_iter().take(excess) {
                self.entries.remove(&ip);
                removed += 1;
            }
        }
        removed
    }
}

/// Failure returned when an IP has too many live connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionLimit {
    /// Configured per-IP maximum that was reached.
    pub max_per_ip: usize,
}

impl fmt::Display for ConnectionLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "connection limit reached for this IP (max {})",
            self.max_per_ip
        )
    }
}

impl std::error::Error for ConnectionLimit {}

/// Bounds simultaneous connections per IP using RAII permits.
///
/// Clone the limiter into the accept loop and keep the returned
/// [`ConnectionPermit`] for the lifetime of each connection. Dropping the permit
/// releases the slot, including on error paths that close the socket. The map is
/// bounded by the number of live connections; empty buckets are removed as soon
/// as the last permit goes away.
#[derive(Clone, Debug)]
pub struct ConnectionLimiter {
    max_per_ip: usize,
    state: Arc<Mutex<BTreeMap<IpAddr, usize>>>,
}

impl Default for ConnectionLimiter {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CONNECTIONS_PER_IP)
    }
}

impl ConnectionLimiter {
    /// Creates a limiter; a zero maximum is clamped to one connection per IP.
    pub fn new(max_per_ip: usize) -> Self {
        Self {
            max_per_ip: max_per_ip.max(1),
            state: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Configured maximum simultaneous connections from one IP.
    pub const fn max_per_ip(&self) -> usize {
        self.max_per_ip
    }

    /// Number of live connections currently held for `ip`.
    pub fn active(&self, ip: IpAddr) -> usize {
        lock_counts(&self.state).get(&ip).copied().unwrap_or(0)
    }

    /// Number of IPs with at least one live connection.
    pub fn len(&self) -> usize {
        lock_counts(&self.state).len()
    }

    /// Whether no IP has a live connection.
    pub fn is_empty(&self) -> bool {
        lock_counts(&self.state).is_empty()
    }

    /// Whether `ip` currently has a bucket.
    pub fn is_tracked(&self, ip: IpAddr) -> bool {
        lock_counts(&self.state).contains_key(&ip)
    }

    /// Reserves one connection slot, failing if the IP is already at the limit.
    pub fn acquire(&self, ip: IpAddr) -> Result<ConnectionPermit, ConnectionLimit> {
        let mut counts = lock_counts(&self.state);
        let used = counts.get(&ip).copied().unwrap_or(0);
        if used >= self.max_per_ip {
            return Err(ConnectionLimit {
                max_per_ip: self.max_per_ip,
            });
        }
        counts.insert(ip, used + 1);
        drop(counts);
        Ok(ConnectionPermit {
            ip,
            state: Some(Arc::clone(&self.state)),
        })
    }

    /// Removes any empty buckets, returning how many were removed.
    pub fn cleanup(&self) -> usize {
        let mut counts = lock_counts(&self.state);
        let before = counts.len();
        counts.retain(|_, used| *used != 0);
        before - counts.len()
    }
}

/// RAII reservation returned by [`ConnectionLimiter::acquire`].
#[must_use = "dropping the permit releases the connection slot"]
#[derive(Debug)]
pub struct ConnectionPermit {
    ip: IpAddr,
    state: Option<Arc<Mutex<BTreeMap<IpAddr, usize>>>>,
}

impl ConnectionPermit {
    /// IP this permit was issued for.
    pub const fn ip(&self) -> IpAddr {
        self.ip
    }

    /// Releases the slot early; dropping the permit later is harmless.
    pub fn release(mut self) {
        self.release_slot();
    }

    fn release_slot(&mut self) {
        let Some(state) = self.state.take() else {
            return;
        };
        let mut counts = lock_counts(&state);
        if let Some(used) = counts.get_mut(&self.ip) {
            *used = used.saturating_sub(1);
            if *used == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.release_slot();
    }
}

fn lock_counts(state: &Mutex<BTreeMap<IpAddr, usize>>) -> MutexGuard<'_, BTreeMap<IpAddr, usize>> {
    // A poisoned lock must not take down the accept loop; the counter map is
    // always left in a consistent state before the guard is released.
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Why an identity was rejected by [`IdentityGate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityDenial {
    /// The UUID or username is explicitly denied.
    Denylisted,
    /// An allowlist exists and the identity is not on it.
    NotAllowlisted,
}

impl fmt::Display for IdentityDenial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denylisted => f.write_str("identity is denylisted"),
            Self::NotAllowlisted => f.write_str("identity is not allowlisted"),
        }
    }
}

impl std::error::Error for IdentityDenial {}

/// Result of checking an identity against [`IdentityGate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityDecision {
    /// The identity may join.
    Allowed,
    /// The identity is rejected for the given reason.
    Denied(IdentityDenial),
}

impl IdentityDecision {
    /// Whether the identity may join.
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }
}

impl fmt::Display for IdentityDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Allowed => f.write_str("allowed"),
            Self::Denied(reason) => write!(f, "denied: {reason}"),
        }
    }
}

/// Optional allowlist/denylist keyed by player UUID and username.
///
/// Deny rules always win over allow rules. A non-empty allowlist rejects every
/// identity that matches neither an allowed UUID nor an allowed username; an
/// empty allowlist accepts every identity that is not denied. Usernames are
/// compared after trimming outer whitespace and folding ASCII case, which
/// matches Minecraft's case-insensitive name lookups.
///
/// Offline-mode servers must call [`IdentityGate::check_offline`] (or pass the
/// UUID returned by `OfflinePlayer:<name>` to [`IdentityGate::check`]) because
/// client-supplied UUIDs are not trustworthy in offline mode.
#[derive(Clone, Debug, Default)]
pub struct IdentityGate {
    allow_uuids: BTreeSet<[u8; 16]>,
    allow_names: BTreeSet<String>,
    deny_uuids: BTreeSet<[u8; 16]>,
    deny_names: BTreeSet<String>,
}

impl IdentityGate {
    /// Creates an open gate with no allow or deny rules.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a UUID to the allowlist and returns the gate for chaining.
    pub fn allow_uuid(&mut self, uuid: [u8; 16]) -> &mut Self {
        self.allow_uuids.insert(uuid);
        self
    }

    /// Adds a canonical dashed or compact hex UUID to the allowlist.
    pub fn allow_uuid_text(&mut self, text: &str) -> Result<&mut Self, String> {
        let uuid = parse_player_uuid(text).ok_or_else(|| "invalid player UUID".to_owned())?;
        Ok(self.allow_uuid(uuid))
    }

    /// Adds a username to the allowlist; empty names are ignored.
    pub fn allow_username(&mut self, name: &str) -> &mut Self {
        let name = normalize_username(name);
        if !name.is_empty() {
            self.allow_names.insert(name);
        }
        self
    }

    /// Adds a UUID to the denylist and returns the gate for chaining.
    pub fn deny_uuid(&mut self, uuid: [u8; 16]) -> &mut Self {
        self.deny_uuids.insert(uuid);
        self
    }

    /// Adds a canonical dashed or compact hex UUID to the denylist.
    pub fn deny_uuid_text(&mut self, text: &str) -> Result<&mut Self, String> {
        let uuid = parse_player_uuid(text).ok_or_else(|| "invalid player UUID".to_owned())?;
        Ok(self.deny_uuid(uuid))
    }

    /// Adds a username to the denylist; empty names are ignored.
    pub fn deny_username(&mut self, name: &str) -> &mut Self {
        let name = normalize_username(name);
        if !name.is_empty() {
            self.deny_names.insert(name);
        }
        self
    }

    /// Whether no allow or deny rules are configured.
    pub fn is_open(&self) -> bool {
        self.allow_uuids.is_empty()
            && self.allow_names.is_empty()
            && self.deny_uuids.is_empty()
            && self.deny_names.is_empty()
    }

    /// Whether an allowlist is active.
    pub fn has_allowlist(&self) -> bool {
        !self.allow_uuids.is_empty() || !self.allow_names.is_empty()
    }

    /// Checks a verified UUID and username against the gate.
    pub fn check(&self, uuid: [u8; 16], username: &str) -> IdentityDecision {
        let name = normalize_username(username);
        if self.deny_uuids.contains(&uuid) || self.deny_names.contains(&name) {
            return IdentityDecision::Denied(IdentityDenial::Denylisted);
        }
        if !self.has_allowlist() {
            return IdentityDecision::Allowed;
        }
        if self.allow_uuids.contains(&uuid) || self.allow_names.contains(&name) {
            IdentityDecision::Allowed
        } else {
            IdentityDecision::Denied(IdentityDenial::NotAllowlisted)
        }
    }

    /// Checks an offline-mode username using its derived UUID.
    pub fn check_offline(&self, username: &str) -> IdentityDecision {
        self.check(offline_uuid(username), username)
    }

    /// Convenience wrapper returning only whether the identity may join.
    pub fn allows(&self, uuid: [u8; 16], username: &str) -> bool {
        self.check(uuid, username).is_allowed()
    }

    /// Offline-mode convenience wrapper around [`IdentityGate::check_offline`].
    pub fn allows_offline(&self, username: &str) -> bool {
        self.check_offline(username).is_allowed()
    }
}

fn normalize_username(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([127, 0, 0, last])
    }

    #[derive(Clone, Debug)]
    struct TestClock {
        now: Arc<Mutex<Instant>>,
    }

    impl TestClock {
        fn new() -> Self {
            Self {
                now: Arc::new(Mutex::new(Instant::now())),
            }
        }

        fn now(&self) -> Instant {
            *self
                .now
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn set(&self, instant: Instant) {
            *self
                .now
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = instant;
        }

        fn advance(&self, by: Duration) {
            let mut now = self
                .now
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *now += by;
        }
    }

    fn clocked_throttle(
        window: Duration,
        max_attempts: usize,
        max_failures: usize,
        backoff: Duration,
        capacity: usize,
    ) -> (LoginThrottle, TestClock) {
        let clock = TestClock::new();
        let handle = clock.clone();
        let throttle = LoginThrottle::with_clock(
            window,
            max_attempts,
            max_failures,
            backoff,
            capacity,
            move || handle.now(),
        );
        (throttle, clock)
    }

    #[test]
    fn window_expiry_allows_new_attempts() {
        let (mut throttle, clock) =
            clocked_throttle(Duration::from_secs(60), 2, 2, Duration::from_secs(10), 16);
        let peer = ip(1);
        assert!(throttle.admit(peer).is_ok());
        assert!(throttle.admit(peer).is_ok());
        assert_eq!(
            throttle.admit(peer),
            Err(ThrottleDecision::RateLimited {
                retry_after: Duration::from_secs(60)
            })
        );
        clock.advance(Duration::from_secs(59));
        assert_eq!(
            throttle.admit(peer),
            Err(ThrottleDecision::RateLimited {
                retry_after: Duration::from_secs(1)
            })
        );
        clock.advance(Duration::from_secs(1));
        assert!(throttle.admit(peer).is_ok());
    }

    #[test]
    fn failed_auth_triggers_backoff() {
        let (mut throttle, clock) =
            clocked_throttle(Duration::from_secs(60), 10, 2, Duration::from_secs(30), 16);
        let peer = ip(2);
        assert!(throttle.admit(peer).is_ok());
        throttle.record_failure(peer);
        assert_eq!(throttle.retry_after(peer), None);
        throttle.record_failure(peer);
        assert_eq!(throttle.retry_after(peer), Some(Duration::from_secs(30)));
        assert_eq!(
            throttle.admit(peer),
            Err(ThrottleDecision::Backoff {
                retry_after: Duration::from_secs(30)
            })
        );
        clock.advance(Duration::from_secs(29));
        assert_eq!(
            throttle.admit(peer),
            Err(ThrottleDecision::Backoff {
                retry_after: Duration::from_secs(1)
            })
        );
        clock.advance(Duration::from_secs(1));
        assert!(throttle.admit(peer).is_ok());
    }

    #[test]
    fn success_clears_attempts_and_backoff() {
        let (mut throttle, _) =
            clocked_throttle(Duration::from_secs(60), 1, 1, Duration::from_secs(30), 16);
        let peer = ip(3);
        assert!(throttle.admit(peer).is_ok());
        throttle.record_failure(peer);
        assert_eq!(throttle.retry_after(peer), Some(Duration::from_secs(30)));
        throttle.record_success(peer);
        assert!(!throttle.is_tracked(peer));
        assert_eq!(throttle.retry_after(peer), None);
        assert!(throttle.admit(peer).is_ok());
    }

    #[test]
    fn failures_outside_the_window_do_not_trigger_backoff() {
        let (mut throttle, clock) =
            clocked_throttle(Duration::from_secs(10), 10, 2, Duration::from_secs(30), 16);
        let peer = ip(4);
        throttle.record_failure(peer);
        clock.advance(Duration::from_secs(10));
        throttle.record_failure(peer);
        assert_eq!(throttle.retry_after(peer), None);
    }

    #[test]
    fn cleanup_removes_expired_entries() {
        let (mut throttle, clock) =
            clocked_throttle(Duration::from_secs(10), 5, 2, Duration::from_secs(5), 16);
        assert!(throttle.admit(ip(1)).is_ok());
        assert!(throttle.admit(ip(2)).is_ok());
        assert_eq!(throttle.len(), 2);
        clock.advance(Duration::from_secs(5));
        throttle.record_failure(ip(1));
        throttle.record_failure(ip(1));
        assert_eq!(throttle.len(), 2);
        clock.advance(Duration::from_secs(5));
        assert_eq!(throttle.cleanup(), 2);
        assert!(throttle.is_empty());
    }

    #[test]
    fn cleanup_is_bounded_and_deterministic() {
        let (mut throttle, clock) =
            clocked_throttle(Duration::from_secs(60), 5, 2, Duration::from_secs(30), 2);
        let base = clock.now();
        let first = ip(1);
        let second = ip(2);
        let third = ip(3);
        clock.set(base);
        assert!(throttle.admit(first).is_ok());
        clock.set(base + Duration::from_millis(1));
        assert!(throttle.admit(second).is_ok());
        clock.set(base + Duration::from_millis(2));
        assert!(throttle.admit(third).is_ok());
        assert_eq!(throttle.len(), 3);
        assert_eq!(throttle.cleanup(), 1);
        assert_eq!(throttle.len(), 2);
        assert!(!throttle.is_tracked(first));
        assert!(throttle.is_tracked(second));
        assert!(throttle.is_tracked(third));

        let (mut tie, tie_clock) =
            clocked_throttle(Duration::from_secs(60), 5, 2, Duration::from_secs(30), 1);
        let tied_at = tie_clock.now();
        tie_clock.set(tied_at);
        assert!(tie.admit(first).is_ok());
        tie_clock.set(tied_at);
        assert!(tie.admit(second).is_ok());
        assert_eq!(tie.cleanup(), 1);
        assert!(!tie.is_tracked(first));
        assert!(tie.is_tracked(second));
    }

    #[test]
    fn throttle_clamps_invalid_configuration() {
        let throttle = LoginThrottle::new(Duration::ZERO, 0, 0, Duration::ZERO, 0);
        assert_eq!(throttle.window(), DEFAULT_WINDOW);
        assert_eq!(throttle.max_attempts(), 1);
        assert_eq!(throttle.max_failures(), 1);
        assert_eq!(throttle.backoff(), Duration::ZERO);
        assert_eq!(throttle.capacity(), 1);
    }

    #[test]
    fn throttle_decision_messages_are_bounded() {
        let decision = ThrottleDecision::RateLimited {
            retry_after: Duration::from_secs(60),
        };
        let message = decision.message();
        assert_eq!(message, "too many login attempts; retry in 60s");
        assert_eq!(decision.retry_after(), Duration::from_secs(60));
        assert!(ThrottleDecision::Backoff {
            retry_after: Duration::from_millis(1)
        }
        .message()
        .contains("retry in 1s"));
    }

    #[test]
    fn per_ip_connection_limit_is_enforced() {
        let limiter = ConnectionLimiter::new(2);
        let first = ip(11);
        let other = ip(12);
        let one = limiter.acquire(first).unwrap();
        let two = limiter.acquire(first).unwrap();
        assert_eq!(limiter.active(first), 2);
        assert_eq!(
            limiter.acquire(first).unwrap_err(),
            ConnectionLimit { max_per_ip: 2 }
        );
        let separate = limiter.acquire(other).unwrap();
        assert_eq!(limiter.len(), 2);
        drop(two);
        assert_eq!(limiter.active(first), 1);
        one.release();
        assert_eq!(limiter.active(first), 0);
        assert!(!limiter.is_tracked(first));
        assert_eq!(separate.ip(), other);
        drop(separate);
        assert!(limiter.is_empty());
    }

    #[test]
    fn connection_permit_release_is_idempotent() {
        let limiter = ConnectionLimiter::new(1);
        let peer = ip(13);
        let permit = limiter.acquire(peer).unwrap();
        permit.release();
        assert_eq!(limiter.active(peer), 0);
        assert_eq!(limiter.cleanup(), 0);
    }

    #[test]
    fn connection_limit_clamps_zero_and_shares_state() {
        let limiter = ConnectionLimiter::new(0);
        assert_eq!(limiter.max_per_ip(), 1);
        let peer = ip(14);
        let clone = limiter.clone();
        let permit = limiter.acquire(peer).unwrap();
        assert!(clone.acquire(peer).is_err());
        let joined = std::thread::spawn(move || clone.acquire(peer).is_err());
        assert!(joined.join().unwrap());
        drop(permit);
    }

    #[test]
    fn denylist_overrides_allowlist() {
        let blocked_uuid = [0x42; 16];
        let mut gate = IdentityGate::new();
        gate.allow_uuid(blocked_uuid).allow_username("Allowed");
        gate.deny_uuid(blocked_uuid).deny_username("Allowed");
        assert_eq!(
            gate.check(blocked_uuid, "Allowed"),
            IdentityDecision::Denied(IdentityDenial::Denylisted)
        );
        assert_eq!(
            gate.check([0x99; 16], "Allowed"),
            IdentityDecision::Denied(IdentityDenial::Denylisted)
        );
    }

    #[test]
    fn allowlist_denies_unknown_identity() {
        let known = [0x11; 16];
        let mut gate = IdentityGate::new();
        gate.allow_uuid(known);
        assert!(gate.has_allowlist());
        assert_eq!(
            gate.check([0x22; 16], "Stranger"),
            IdentityDecision::Denied(IdentityDenial::NotAllowlisted)
        );
        assert_eq!(gate.check(known, "Stranger"), IdentityDecision::Allowed);

        let mut names = IdentityGate::new();
        names.allow_username("Notch");
        assert_eq!(
            names.check([0x22; 16], "Stranger"),
            IdentityDecision::Denied(IdentityDenial::NotAllowlisted)
        );
        assert!(names.allows([0x22; 16], "Notch"));
    }

    #[test]
    fn empty_gate_allows_unknown_identity() {
        let gate = IdentityGate::new();
        assert!(gate.is_open());
        assert!(!gate.has_allowlist());
        assert!(gate.allows([0x77; 16], "Anyone"));
        assert!(gate.allows_offline("Anyone"));
    }

    #[test]
    fn offline_uuid_gate_uses_derived_identity() {
        let mut gate = IdentityGate::new();
        gate.deny_uuid(offline_uuid("Notch"));
        assert_eq!(
            gate.check_offline("Notch"),
            IdentityDecision::Denied(IdentityDenial::Denylisted)
        );
        assert!(gate.allows_offline("SomeoneElse"));

        let mut allow = IdentityGate::new();
        allow
            .allow_uuid_text("b50ad385829d3141a2167e7d7539ba7f")
            .unwrap();
        assert!(allow.allows_offline("Notch"));
        assert!(!allow.allows_offline("Notch "));
        assert!(allow.deny_uuid_text("not-a-uuid").is_err());
    }

    #[test]
    fn identity_names_fold_ascii_case_and_whitespace() {
        let mut gate = IdentityGate::new();
        gate.allow_username("  Notch  ");
        assert!(gate.allows([0x33; 16], "nOtCh"));
        assert!(gate.allows([0x33; 16], "notch"));
        gate.deny_username("NOTCH");
        assert_eq!(
            gate.check([0x33; 16], "Notch"),
            IdentityDecision::Denied(IdentityDenial::Denylisted)
        );
    }
}
