//! Reusable, dependency-free observability primitives for Axion.
//!
//! This module owns four small building blocks that the server can share
//! without pulling in a logging or metrics crate:
//!
//! - [`LogLevel`], [`LogFormat`] and the two built-in [`LogFormatter`]s.
//! - [`LogSink`], a thread-safe structured sink with a bounded history ring.
//! - [`Counter`] and [`Gauge`], atomic monotonic counters and signed gauges.
//! - [`HealthMonitor`] and [`HealthSnapshot`], an in-memory health view.
//!
//! Redaction happens **before** a record is formatted or stored, using
//! [`SecretRedactor`] by default. That keeps tokens, session URLs and other
//! secret-like values out of both console output and the crash-report ring.
//! No primitive in this module performs file I/O; callers can render text and
//! feed it to their own writer or rotating sink.
//!
//! ```
//! use std::sync::Arc;
//! use axion_core::observability::{LogLevel, LogSink, MemoryWriter};
//!
//! let writer = Arc::new(MemoryWriter::new());
//! let sink = LogSink::new(writer.clone());
//! if sink.enabled(LogLevel::Debug) {
//!     sink.log(LogLevel::Debug, "tick", "expensive detail");
//! }
//! assert_eq!(writer.lines().len(), 0); // debug is off by default
//! ```

use std::collections::VecDeque;
use std::fmt::{self, Debug, Display, Write as _};
use std::io::{self, Write as _};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Text used in place of a value that may contain a credential.
pub const REDACTED: &str = "<redacted>";

/// Severity of a structured log record.
///
/// Levels are ordered from most severe to least severe. A sink emits a record
/// when `level <= sink.min_level()`, so [`LogLevel::Error`] is always visible
/// and [`LogLevel::Trace`] requires the widest filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    /// Unrecoverable or request-fatal error.
    Error = 0,
    /// Recoverable problem that needs operator attention.
    Warn = 1,
    /// Normal operational information (the default filter).
    #[default]
    Info = 2,
    /// Diagnostic detail for debugging; off by default.
    Debug = 3,
    /// Very high-frequency detail; off by default.
    Trace = 4,
}

impl LogLevel {
    /// Stable numeric value, matching the legacy `0/1/2/3+` call sites.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Stable lowercase label used by text and JSON formatters.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
        }
    }

    /// Parses a level name, case-insensitively.
    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "error" | "err" | "fatal" => Some(Self::Error),
            "warn" | "warning" => Some(Self::Warn),
            "info" => Some(Self::Info),
            "debug" => Some(Self::Debug),
            "trace" => Some(Self::Trace),
            _ => None,
        }
    }

    /// Maps a legacy numeric level: `0` error, `1` warn, `2` info, `3` debug,
    /// and anything higher to trace.
    ///
    /// Plugin-originated lines should additionally carry a `plugin=<id>` field
    /// instead of relying on the old `3+` plugin convention.
    pub const fn from_legacy(level: u32) -> Self {
        match level {
            0 => Self::Error,
            1 => Self::Warn,
            2 => Self::Info,
            3 => Self::Debug,
            _ => Self::Trace,
        }
    }
}

impl Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for LogLevel {
    type Err = ();

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input).ok_or(())
    }
}

/// Wire format used by the built-in formatters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogFormat {
    /// Human-readable single-line records.
    #[default]
    Text,
    /// One JSON object per line.
    Json,
}

impl LogFormat {
    /// Stable lowercase name of the format.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }

    /// Parses a format name, case-insensitively.
    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "text" | "plain" => Some(Self::Text),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

impl Display for LogFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for LogFormat {
    type Err = ();

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input).ok_or(())
    }
}

/// One key/value field attached to a log record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogField {
    /// Field name, for example `player` or `plugin`.
    pub key: String,
    /// Already-redacted field value.
    pub value: String,
}

impl LogField {
    /// Creates a field from borrowed strings.
    pub fn new(key: &str, value: &str) -> Self {
        Self {
            key: key.to_owned(),
            value: value.to_owned(),
        }
    }
}

/// A fully materialized, redacted log record.
///
/// Records are value types so they can be stored in a [`LogRingBuffer`],
/// returned from snapshots, and formatted repeatedly without shared mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRecord {
    /// Unix time in milliseconds; negative values are dates before 1970.
    pub timestamp_ms: i64,
    /// Severity already accepted by the sink filter.
    pub level: LogLevel,
    /// Emitting subsystem, for example `tcp`, `auth` or `plugin`.
    pub target: String,
    /// Thread that emitted the record, or `<unnamed>`.
    pub thread: String,
    /// Redacted human-readable message.
    pub message: String,
    /// Redacted structured fields, in insertion order.
    pub fields: Vec<LogField>,
}

impl LogRecord {
    /// Builds a record using the current wall clock and thread name.
    pub fn new(level: LogLevel, target: &str, message: &str) -> Self {
        Self {
            timestamp_ms: SystemClock.now_ms(),
            level,
            target: target.to_owned(),
            thread: current_thread_name(),
            message: message.to_owned(),
            fields: Vec::new(),
        }
    }
}

/// Converts arbitrary bytes into a log-safe UTF-8 string.
///
/// Invalid UTF-8 sequences are replaced with U+FFFD, so byte buffers from
/// sockets or plugins cannot break the JSON formatter.
pub fn log_safe_utf8(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Source of timestamps for a [`LogSink`].
pub trait Clock: Debug + Send + Sync {
    /// Current Unix time in milliseconds.
    fn now_ms(&self) -> i64;
}

/// [`Clock`] backed by [`SystemTime`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or(0)
    }
}

/// [`Clock`] that always returns the same value, useful for deterministic tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct FixedClock {
    /// Timestamp returned by every call.
    pub millis: i64,
}

impl FixedClock {
    /// Creates a clock fixed at `millis` Unix milliseconds.
    pub const fn new(millis: i64) -> Self {
        Self { millis }
    }
}

impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.millis
    }
}

/// Sanitizes text before it is stored in a record.
///
/// The default [`SecretRedactor`] delegates to
/// [`crate::auth::redact_secrets`]. Custom implementations can add domain-specific
/// rules or intentionally pass text through for tests.
pub trait Redactor: Debug + Send + Sync {
    /// Redacts a free-form string.
    fn redact(&self, text: &str) -> String;

    /// Redacts a structured field value, with access to its key.
    ///
    /// The default implementation ignores the key and calls [`Redactor::redact`].
    fn redact_field(&self, key: &str, value: &str) -> String {
        let _ = key;
        self.redact(value)
    }
}

/// [`Redactor`] that hides credentials and auth URLs via the auth module.
#[derive(Clone, Copy, Debug, Default)]
pub struct SecretRedactor;

impl Redactor for SecretRedactor {
    fn redact(&self, text: &str) -> String {
        crate::auth::redact_secrets(text)
    }

    fn redact_field(&self, key: &str, value: &str) -> String {
        if is_secret_key(key) {
            REDACTED.to_owned()
        } else {
            self.redact(value)
        }
    }
}

/// [`Redactor`] that leaves text unchanged.
///
/// Use this only where secrets cannot appear; it is the default choice for
/// formatter unit tests that need byte-for-byte predictable output.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoRedactor;

impl Redactor for NoRedactor {
    fn redact(&self, text: &str) -> String {
        text.to_owned()
    }
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "credential",
        "authorization",
        "bearer",
        "hash",
        "key",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Converts a record into one output line.
///
/// Formatters are pure: redaction has already happened when the sink created
/// the record, and a formatter must never emit an embedded newline.
pub trait LogFormatter: Debug + Send + Sync {
    /// Formats `record` into a single line, without a trailing newline.
    fn format(&self, record: &LogRecord) -> String;
}

/// Human-readable formatter: `[ts] [LEVEL] [target] [thread=..] msg key=value`.
#[derive(Clone, Copy, Debug, Default)]
pub struct TextFormatter;

impl LogFormatter for TextFormatter {
    fn format(&self, record: &LogRecord) -> String {
        let mut out = String::with_capacity(128 + record.message.len());
        out.push('[');
        out.push_str(&format_timestamp_ms(record.timestamp_ms));
        out.push_str("] [");
        out.push_str(record.level.as_str());
        out.push_str("] [");
        push_text_escaped(&mut out, &record.target);
        out.push(']');
        if !record.thread.is_empty() {
            out.push_str(" [thread=");
            push_text_escaped(&mut out, &record.thread);
            out.push(']');
        }
        out.push(' ');
        push_text_escaped(&mut out, &record.message);
        for field in &record.fields {
            out.push(' ');
            push_text_escaped(&mut out, &field.key);
            out.push('=');
            push_text_escaped(&mut out, &field.value);
        }
        out
    }
}

/// JSON formatter emitting exactly one object per line.
///
/// Fields are `ts`, `level`, `thread`, `target`, `msg`, `version` and a `fields`
/// object. Field insertion order is preserved for deterministic output.
#[derive(Clone, Copy, Debug, Default)]
pub struct JsonFormatter;

impl LogFormatter for JsonFormatter {
    fn format(&self, record: &LogRecord) -> String {
        let estimated = 192 + record.message.len() + record.fields.len() * 32;
        let mut out = String::with_capacity(estimated);
        out.push('{');
        out.push_str("\"ts\":");
        push_json_escaped(&mut out, &format_timestamp_ms(record.timestamp_ms));
        out.push_str(",\"level\":");
        push_json_escaped(&mut out, record.level.as_str());
        out.push_str(",\"thread\":");
        push_json_escaped(&mut out, &record.thread);
        out.push_str(",\"target\":");
        push_json_escaped(&mut out, &record.target);
        out.push_str(",\"msg\":");
        push_json_escaped(&mut out, &record.message);
        out.push_str(",\"version\":1,\"fields\":{");
        for (index, field) in record.fields.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            push_json_escaped(&mut out, &field.key);
            out.push(':');
            push_json_escaped(&mut out, &field.value);
        }
        out.push_str("}}");
        out
    }
}

/// Destination for formatted log lines.
///
/// Implementations must be thread-safe and must not add a trailing newline;
/// the sink writes one line at a time.
pub trait LogWriter: Debug + Send + Sync {
    /// Writes one already-formatted line.
    fn write_line(&self, line: &str);
}

impl<T: LogWriter + ?Sized> LogWriter for Arc<T> {
    fn write_line(&self, line: &str) {
        (**self).write_line(line);
    }
}

/// In-memory sink that retains every written line.
#[derive(Debug, Default)]
pub struct MemoryWriter {
    lines: Mutex<Vec<String>>,
}

impl MemoryWriter {
    /// Creates an empty writer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty writer with room for `capacity` lines.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            lines: Mutex::new(Vec::with_capacity(capacity)),
        }
    }

    /// Writes a line into the buffer.
    pub fn push(&self, line: &str) {
        self.lines
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(line.to_owned());
    }

    /// Copies all lines in write order.
    pub fn lines(&self) -> Vec<String> {
        self.lines
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Number of buffered lines.
    pub fn len(&self) -> usize {
        self.lines
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }

    /// Whether no lines have been written.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Removes all buffered lines.
    pub fn clear(&self) {
        self.lines
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }
}

impl LogWriter for MemoryWriter {
    fn write_line(&self, line: &str) {
        self.push(line);
    }
}

/// [`LogWriter`] that discards lines; useful for benchmarks and tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct DiscardWriter;

impl LogWriter for DiscardWriter {
    fn write_line(&self, _line: &str) {}
}

/// [`LogWriter`] writing lines to standard output.
#[derive(Clone, Copy, Debug, Default)]
pub struct StdoutWriter;

impl LogWriter for StdoutWriter {
    fn write_line(&self, line: &str) {
        let stdout = io::stdout();
        let mut handle = stdout.lock();
        let _ = writeln!(handle, "{line}");
    }
}

/// [`LogWriter`] writing lines to standard error.
#[derive(Clone, Copy, Debug, Default)]
pub struct StderrWriter;

impl LogWriter for StderrWriter {
    fn write_line(&self, line: &str) {
        let stderr = io::stderr();
        let mut handle = stderr.lock();
        let _ = writeln!(handle, "{line}");
    }
}

/// A bounded FIFO ring that keeps the newest `capacity` items.
///
/// The buffer is protected by a mutex, so producers on client threads and
/// consumers such as a crash reporter can share it safely. A capacity of zero
/// drops every pushed item.
#[derive(Debug)]
pub struct RingBuffer<T> {
    capacity: usize,
    entries: Mutex<VecDeque<T>>,
}

impl<T> RingBuffer<T> {
    /// Creates an empty ring holding at most `capacity` items.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Mutex::new(VecDeque::with_capacity(capacity)),
        }
    }

    /// Maximum number of retained items.
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of currently retained items.
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }

    /// Whether the ring is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Appends `item`, returning the evicted item when the ring was full.
    pub fn push(&self, item: T) -> Option<T> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.capacity == 0 {
            return Some(item);
        }
        let evicted = if entries.len() == self.capacity {
            entries.pop_front()
        } else {
            None
        };
        entries.push_back(item);
        evicted
    }

    /// Removes all retained items.
    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }
}

impl<T: Clone> RingBuffer<T> {
    /// Copies retained items from oldest to newest.
    pub fn snapshot(&self) -> Vec<T> {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

/// Ring of the most recent [`LogRecord`]s kept by every sink.
pub type LogRingBuffer = RingBuffer<LogRecord>;

/// Builder for [`LogSink`].
pub struct LogSinkBuilder {
    min_level: LogLevel,
    writer: Arc<dyn LogWriter>,
    formatter: Arc<dyn LogFormatter>,
    redactor: Arc<dyn Redactor>,
    clock: Arc<dyn Clock>,
    history_capacity: usize,
}

impl Debug for LogSinkBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogSinkBuilder")
            .field("min_level", &self.min_level)
            .field("history_capacity", &self.history_capacity)
            .finish_non_exhaustive()
    }
}

impl LogSinkBuilder {
    /// Starts with INFO filtering, text formatting, [`SecretRedactor`], the
    /// system clock and a 100-record history.
    pub fn new<W: LogWriter + 'static>(writer: W) -> Self {
        Self {
            min_level: LogLevel::Info,
            writer: Arc::new(writer),
            formatter: Arc::new(TextFormatter),
            redactor: Arc::new(SecretRedactor),
            clock: Arc::new(SystemClock),
            history_capacity: 100,
        }
    }

    /// Sets the minimum emitted level.
    pub fn min_level(mut self, level: LogLevel) -> Self {
        self.min_level = level;
        self
    }

    /// Selects one of the built-in formats.
    pub fn format(mut self, format: LogFormat) -> Self {
        self.formatter = match format {
            LogFormat::Text => Arc::new(TextFormatter) as Arc<dyn LogFormatter>,
            LogFormat::Json => Arc::new(JsonFormatter) as Arc<dyn LogFormatter>,
        };
        self
    }

    /// Installs a custom formatter.
    pub fn formatter<F: LogFormatter + 'static>(mut self, formatter: F) -> Self {
        self.formatter = Arc::new(formatter);
        self
    }

    /// Installs a custom redaction hook.
    pub fn redactor<R: Redactor + 'static>(mut self, redactor: R) -> Self {
        self.redactor = Arc::new(redactor);
        self
    }

    /// Installs a custom clock.
    pub fn clock<C: Clock + 'static>(mut self, clock: C) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Sets how many recent records are retained; zero disables history.
    pub fn history_capacity(mut self, capacity: usize) -> Self {
        self.history_capacity = capacity;
        self
    }

    /// Finishes construction.
    pub fn build(self) -> LogSink {
        LogSink {
            min_level: AtomicU8::new(self.min_level.as_u8()),
            writer: self.writer,
            formatter: self.formatter,
            redactor: self.redactor,
            clock: self.clock,
            history: LogRingBuffer::new(self.history_capacity),
        }
    }
}

/// Thread-safe structured log sink with runtime filtering and recent history.
///
/// Redaction is applied to the message and every field value before a record
/// is formatted or pushed into history. The level check happens first, so a
/// disabled record allocates nothing. Use [`LogSink::log_if`] when the message
/// itself needs an expensive `format!`.
#[derive(Debug)]
pub struct LogSink {
    min_level: AtomicU8,
    writer: Arc<dyn LogWriter>,
    formatter: Arc<dyn LogFormatter>,
    redactor: Arc<dyn Redactor>,
    clock: Arc<dyn Clock>,
    history: LogRingBuffer,
}

impl LogSink {
    /// Creates a sink with default settings; see [`LogSinkBuilder::new`].
    pub fn new<W: LogWriter + 'static>(writer: W) -> Self {
        Self::builder(writer).build()
    }

    /// Starts a builder around `writer`.
    pub fn builder<W: LogWriter + 'static>(writer: W) -> LogSinkBuilder {
        LogSinkBuilder::new(writer)
    }

    /// Current minimum emitted level.
    pub fn min_level(&self) -> LogLevel {
        decode_level(self.min_level.load(Ordering::SeqCst))
    }

    /// Changes the minimum emitted level at runtime.
    pub fn set_min_level(&self, level: LogLevel) {
        self.min_level.store(level.as_u8(), Ordering::SeqCst);
    }

    /// Whether `level` would currently be emitted.
    pub fn enabled(&self, level: LogLevel) -> bool {
        level <= self.min_level()
    }

    /// Emits a record with no fields.
    pub fn log(&self, level: LogLevel, target: &str, message: &str) {
        self.emit(level, target, message, &[]);
    }

    /// Emits a record with key/value fields.
    pub fn emit(&self, level: LogLevel, target: &str, message: &str, fields: &[(&str, &str)]) {
        if !self.enabled(level) {
            return;
        }
        let record = LogRecord {
            timestamp_ms: self.clock.now_ms(),
            level,
            target: target.to_owned(),
            thread: current_thread_name(),
            message: self.redactor.redact(message),
            fields: fields
                .iter()
                .map(|(key, value)| LogField {
                    key: (*key).to_owned(),
                    value: self.redactor.redact_field(key, value),
                })
                .collect(),
        };
        let line = self.formatter.format(&record);
        self.history.push(record);
        self.writer.write_line(&line);
    }

    /// Builds a message only when `level` is enabled.
    ///
    /// This is the preferred form for `format!` calls on hot paths: the closure
    /// is never invoked for a filtered level.
    pub fn log_if<F>(&self, level: LogLevel, target: &str, message: F)
    where
        F: FnOnce() -> String,
    {
        if self.enabled(level) {
            let message = message();
            self.emit(level, target, &message, &[]);
        }
    }

    /// Like [`LogSink::log_if`], with structured fields.
    pub fn log_fields_if<F>(
        &self,
        level: LogLevel,
        target: &str,
        fields: &[(&str, &str)],
        message: F,
    ) where
        F: FnOnce() -> String,
    {
        if self.enabled(level) {
            let message = message();
            self.emit(level, target, &message, fields);
        }
    }

    /// Emits an error record.
    pub fn error(&self, target: &str, message: &str) {
        self.log(LogLevel::Error, target, message);
    }

    /// Emits a warning record.
    pub fn warn(&self, target: &str, message: &str) {
        self.log(LogLevel::Warn, target, message);
    }

    /// Emits an informational record.
    pub fn info(&self, target: &str, message: &str) {
        self.log(LogLevel::Info, target, message);
    }

    /// Emits a debug record (filtered by default).
    pub fn debug(&self, target: &str, message: &str) {
        self.log(LogLevel::Debug, target, message);
    }

    /// Emits a trace record (filtered by default).
    pub fn trace(&self, target: &str, message: &str) {
        self.log(LogLevel::Trace, target, message);
    }

    /// Recent redacted records, oldest first.
    pub fn history(&self) -> &LogRingBuffer {
        &self.history
    }

    /// Copies the recent redacted records, oldest first.
    pub fn recent(&self) -> Vec<LogRecord> {
        self.history.snapshot()
    }
}

fn decode_level(value: u8) -> LogLevel {
    match value {
        0 => LogLevel::Error,
        1 => LogLevel::Warn,
        2 => LogLevel::Info,
        3 => LogLevel::Debug,
        _ => LogLevel::Trace,
    }
}

fn current_thread_name() -> String {
    std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_owned()
}

fn format_timestamp_ms(timestamp_ms: i64) -> String {
    const SECONDS_PER_DAY: i64 = 86_400;
    let seconds = timestamp_ms.div_euclid(1_000);
    let millis = timestamp_ms.rem_euclid(1_000);
    let days = seconds.div_euclid(SECONDS_PER_DAY);
    let second_of_day = seconds.rem_euclid(SECONDS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3_600;
    let minute = (second_of_day % 3_600) / 60;
    let second = second_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Days since 1970-01-01 to a proleptic Gregorian `(year, month, day)`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

fn push_text_escaped(out: &mut String, input: &str) {
    if input.is_empty() {
        out.push_str("\"\"");
        return;
    }
    for ch in input.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

fn push_json_escaped(out: &mut String, input: &str) {
    out.push('"');
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Monotonically increasing unsigned counter backed by one atomic.
///
/// Increments saturate instead of wrapping, so the value never decreases even
/// on overflow. Cloning snapshots the current value.
#[derive(Debug)]
pub struct Counter {
    value: AtomicU64,
}

impl Counter {
    /// Creates a counter at zero.
    pub const fn new() -> Self {
        Self {
            value: AtomicU64::new(0),
        }
    }

    /// Creates a counter at `value`.
    pub const fn with_value(value: u64) -> Self {
        Self {
            value: AtomicU64::new(value),
        }
    }

    /// Current value.
    pub fn get(&self) -> u64 {
        self.value.load(Ordering::SeqCst)
    }

    /// Saturating `fetch_add`; returns the previous value.
    pub fn add(&self, amount: u64) -> u64 {
        self.value
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                Some(current.saturating_add(amount))
            })
            .unwrap_or_else(|current| current)
    }

    /// Increments by one; returns the previous value.
    pub fn increment(&self) -> u64 {
        self.add(1)
    }
}

impl Default for Counter {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for Counter {
    fn clone(&self) -> Self {
        Self::with_value(self.get())
    }
}

/// Signed gauge backed by one atomic.
///
/// Unlike [`Counter`], a gauge can move up or down. Cloning snapshots the
/// current value.
#[derive(Debug)]
pub struct Gauge {
    value: AtomicI64,
}

impl Gauge {
    /// Creates a gauge at zero.
    pub const fn new() -> Self {
        Self {
            value: AtomicI64::new(0),
        }
    }

    /// Creates a gauge at `value`.
    pub const fn with_value(value: i64) -> Self {
        Self {
            value: AtomicI64::new(value),
        }
    }

    /// Current value.
    pub fn get(&self) -> i64 {
        self.value.load(Ordering::SeqCst)
    }

    /// Sets the value; returns the previous value.
    pub fn set(&self, value: i64) -> i64 {
        self.value.swap(value, Ordering::SeqCst)
    }

    /// Saturating `fetch_add`; returns the previous value.
    pub fn add(&self, delta: i64) -> i64 {
        self.value
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                Some(current.saturating_add(delta))
            })
            .unwrap_or_else(|current| current)
    }
}

impl Default for Gauge {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for Gauge {
    fn clone(&self) -> Self {
        Self::with_value(self.get())
    }
}

/// Bundle of atomic counters and gauges used by a running server.
///
/// Fields are public so existing instrumentation points can update them with a
/// single method call while [`HealthMonitor::snapshot`] reads a coherent view.
#[derive(Debug, Default)]
pub struct Metrics {
    /// Completed server ticks.
    pub ticks: Counter,
    /// Packets read from clients.
    pub packets_in: Counter,
    /// Packets written to clients.
    pub packets_out: Counter,
    /// Bytes read from clients.
    pub bytes_in: Counter,
    /// Bytes written to clients.
    pub bytes_out: Counter,
    /// Accepted TCP connections.
    pub accepted_connections: Counter,
    /// Rejected TCP connections.
    pub rejected_connections: Counter,
    /// Successful world saves.
    pub saves: Counter,
    /// Failed Mojang session verifications.
    pub auth_failures: Counter,
    /// Failed plugin loads or callbacks.
    pub plugin_failures: Counter,
    /// Currently connected players; may be temporarily negative during races.
    pub connected_players: Gauge,
}

/// Coarse health state reported by the server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum HealthStatus {
    /// Configuration, data and plugins are loading.
    #[default]
    Starting = 0,
    /// Accepting connections and ticking normally.
    Running = 1,
    /// Running but degraded, for example after a tick stall.
    Degraded = 2,
    /// Graceful shutdown is in progress.
    Stopping = 3,
}

impl HealthStatus {
    /// Stable numeric value for storage in an atomic.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decodes a numeric status, rejecting unknown values.
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Starting),
            1 => Some(Self::Running),
            2 => Some(Self::Degraded),
            3 => Some(Self::Stopping),
            _ => None,
        }
    }

    /// Stable lowercase label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Degraded => "degraded",
            Self::Stopping => "stopping",
        }
    }
}

impl Display for HealthStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for HealthStatus {
    type Err = ();

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input.trim().to_ascii_lowercase().as_str() {
            "starting" => Ok(Self::Starting),
            "running" => Ok(Self::Running),
            "degraded" => Ok(Self::Degraded),
            "stopping" => Ok(Self::Stopping),
            _ => Err(()),
        }
    }
}

/// Point-in-time view of server health and operational counters.
///
/// Fields are read from independent atomics, so a snapshot is a best-effort
/// view during concurrent updates. Counters in successive snapshots are
/// monotonic and gauges stay within the bounds maintained by their writers.
#[derive(Clone, Debug, PartialEq)]
pub struct HealthSnapshot {
    /// Coarse health state.
    pub status: HealthStatus,
    /// Current tick number.
    pub tick: u64,
    /// Average ticks per second, or an externally supplied current rate.
    pub tick_rate: f64,
    /// Connected players (negative gauge values are clamped to zero).
    pub connected_players: usize,
    /// Accepted TCP connections.
    pub accepted_connections: u64,
    /// Rejected TCP connections.
    pub rejected_connections: u64,
    /// Bytes read from clients.
    pub bytes_in: u64,
    /// Bytes written to clients.
    pub bytes_out: u64,
    /// Packets read from clients.
    pub packets_in: u64,
    /// Packets written to clients.
    pub packets_out: u64,
    /// Successful world saves.
    pub saves: u64,
    /// Failed Mojang session verifications.
    pub auth_failures: u64,
    /// Failed plugin loads or callbacks.
    pub plugin_failures: u64,
    /// Monotonic uptime in milliseconds.
    pub uptime_ms: u128,
    /// Optional explanation, normally set when status becomes degraded.
    pub reason: Option<String>,
}

impl HealthSnapshot {
    /// Whether the snapshot should be reported as healthy.
    ///
    /// [`HealthStatus::Starting`] and [`HealthStatus::Running`] are healthy;
    /// degraded and stopping are not.
    pub fn is_healthy(&self) -> bool {
        matches!(self.status, HealthStatus::Starting | HealthStatus::Running)
    }

    /// Renders the one-line health file/y status text.
    ///
    /// Healthy snapshots produce `ok`; unhealthy ones produce
    /// `degraded: <reason>`, with a fallback reason when none was supplied.
    pub fn health_line(&self) -> String {
        if self.is_healthy() {
            "ok".to_owned()
        } else {
            let reason = self.reason.as_deref().unwrap_or(self.status.as_str());
            format!("degraded: {reason}")
        }
    }

    /// Renders Prometheus-style text with deterministic field order.
    ///
    /// `prefix` is sanitized to metric-name characters so a configured prefix
    /// cannot inject extra lines.
    pub fn prometheus(&self, prefix: &str) -> String {
        let prefix = sanitize_metric_prefix(prefix);
        let mut out = String::with_capacity(512);
        let _ = writeln!(out, "{prefix}_uptime_ms {}", self.uptime_ms);
        let _ = writeln!(out, "{prefix}_tick {}", self.tick);
        let _ = writeln!(out, "{prefix}_tick_rate {:.3}", self.tick_rate);
        let _ = writeln!(out, "{prefix}_players {}", self.connected_players);
        let _ = writeln!(
            out,
            "{prefix}_connections_accepted_total {}",
            self.accepted_connections
        );
        let _ = writeln!(
            out,
            "{prefix}_connections_rejected_total {}",
            self.rejected_connections
        );
        let _ = writeln!(out, "{prefix}_bytes_in_total {}", self.bytes_in);
        let _ = writeln!(out, "{prefix}_bytes_out_total {}", self.bytes_out);
        let _ = writeln!(out, "{prefix}_packets_in_total {}", self.packets_in);
        let _ = writeln!(out, "{prefix}_packets_out_total {}", self.packets_out);
        let _ = writeln!(out, "{prefix}_saves_total {}", self.saves);
        let _ = writeln!(out, "{prefix}_auth_failures_total {}", self.auth_failures);
        let _ = writeln!(
            out,
            "{prefix}_plugin_failures_total {}",
            self.plugin_failures
        );
        out
    }
}

fn sanitize_metric_prefix(prefix: &str) -> String {
    let mut out: String = prefix
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == ':' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        out.push_str("axion");
    }
    out
}

/// Shared in-memory health state and metrics for one server.
#[derive(Debug)]
pub struct HealthMonitor {
    status: AtomicU8,
    started: Instant,
    tick_rate_millihz: AtomicU64,
    last_tick_ms: AtomicU64,
    reason: Mutex<Option<String>>,
    metrics: Metrics,
}

impl Default for HealthMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl HealthMonitor {
    /// Creates a monitor in [`HealthStatus::Starting`] with empty metrics.
    pub fn new() -> Self {
        Self {
            status: AtomicU8::new(HealthStatus::Starting.as_u8()),
            started: Instant::now(),
            tick_rate_millihz: AtomicU64::new(0),
            last_tick_ms: AtomicU64::new(0),
            reason: Mutex::new(None),
            metrics: Metrics::default(),
        }
    }

    /// Current health status.
    pub fn status(&self) -> HealthStatus {
        HealthStatus::from_u8(self.status.load(Ordering::SeqCst)).unwrap_or(HealthStatus::Degraded)
    }

    /// Sets the health status.
    pub fn set_status(&self, status: HealthStatus) {
        self.status.store(status.as_u8(), Ordering::SeqCst);
    }

    /// Marks the server as running and clears any stale reason.
    pub fn begin_running(&self) {
        self.set_status(HealthStatus::Running);
        self.clear_reason();
    }

    /// Marks the server as degraded with an explanatory reason.
    pub fn degrade(&self, reason: &str) {
        self.set_status(HealthStatus::Degraded);
        self.set_reason(reason);
    }

    /// Replaces the current reason.
    pub fn set_reason(&self, reason: impl Into<String>) {
        *self
            .reason
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(reason.into());
    }

    /// Removes the current reason.
    pub fn clear_reason(&self) {
        *self
            .reason
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    /// Copies the current reason.
    pub fn reason(&self) -> Option<String> {
        self.reason
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Current tick rate in ticks per second.
    pub fn tick_rate(&self) -> f64 {
        self.tick_rate_millihz.load(Ordering::SeqCst) as f64 / 1_000.0
    }

    /// Overrides the tick rate.
    ///
    /// Negative, NaN and infinite values are stored as zero. The value is kept
    /// in millihertz to avoid floating point in the atomic.
    pub fn set_tick_rate(&self, rate: f64) {
        let clamped = if !rate.is_finite() || rate < 0.0 {
            0.0
        } else {
            rate.min(u64::MAX as f64 / 1_000.0)
        };
        self.tick_rate_millihz
            .store((clamped * 1_000.0).round() as u64, Ordering::SeqCst);
    }

    /// Records one tick and refreshes the average tick rate.
    pub fn record_tick(&self) {
        let tick = self.metrics.ticks.increment();
        let now = self.uptime_ms().min(u64::MAX as u128) as u64;
        let previous = self.last_tick_ms.swap(now, Ordering::SeqCst);
        if now > previous {
            self.set_tick_rate(tick as f64 * 1_000.0 / now as f64);
        }
    }

    /// Monotonic uptime in milliseconds.
    pub fn uptime_ms(&self) -> u128 {
        self.started.elapsed().as_millis()
    }

    /// Underlying atomic metrics, for wiring instrumentation points.
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    /// Builds a snapshot from the current atomics.
    pub fn snapshot(&self) -> HealthSnapshot {
        let status = self.status();
        let reason = self.reason().or_else(|| match status {
            HealthStatus::Degraded => Some("degraded".to_owned()),
            HealthStatus::Stopping => Some("stopping".to_owned()),
            _ => None,
        });
        HealthSnapshot {
            status,
            tick: self.metrics.ticks.get(),
            tick_rate: self.tick_rate(),
            connected_players: self.metrics.connected_players.get().max(0) as usize,
            accepted_connections: self.metrics.accepted_connections.get(),
            rejected_connections: self.metrics.rejected_connections.get(),
            bytes_in: self.metrics.bytes_in.get(),
            bytes_out: self.metrics.bytes_out.get(),
            packets_in: self.metrics.packets_in.get(),
            packets_out: self.metrics.packets_out.get(),
            saves: self.metrics.saves.get(),
            auth_failures: self.metrics.auth_failures.get(),
            plugin_failures: self.metrics.plugin_failures.get(),
            uptime_ms: self.uptime_ms(),
            reason,
        }
    }
}

/// Convenience: waits until at least `elapsed` has passed since `started`.
///
/// Health policies can use this in tests instead of sleeping unconditionally.
pub fn health_wait(started: Instant, elapsed: Duration) {
    let remaining = elapsed.saturating_sub(started.elapsed());
    if !remaining.is_zero() {
        std::thread::sleep(remaining);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    fn record(
        timestamp_ms: i64,
        target: &str,
        message: &str,
        fields: &[(&str, &str)],
    ) -> LogRecord {
        LogRecord {
            timestamp_ms,
            level: LogLevel::Info,
            target: target.to_owned(),
            thread: "axion-main".to_owned(),
            message: message.to_owned(),
            fields: fields
                .iter()
                .map(|(key, value)| LogField::new(key, value))
                .collect(),
        }
    }

    #[test]
    fn levels_parse_order_and_map_legacy_values() {
        assert_eq!(LogLevel::parse(" WARN "), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse("bogus"), None);
        assert!(LogLevel::Debug > LogLevel::Info);
        assert_eq!(LogLevel::from_legacy(0), LogLevel::Error);
        assert_eq!(LogLevel::from_legacy(2), LogLevel::Info);
        assert_eq!(LogLevel::from_legacy(99), LogLevel::Trace);
        assert_eq!(LogFormat::parse("JSON"), Some(LogFormat::Json));
    }

    #[test]
    fn level_filtering_blocks_disabled_levels_and_lazy_messages() {
        let writer = Arc::new(MemoryWriter::new());
        let sink = LogSink::builder(writer.clone())
            .min_level(LogLevel::Info)
            .clock(FixedClock::new(1_000))
            .build();

        let formatted = Cell::new(false);
        sink.log_if(LogLevel::Debug, "test", || {
            formatted.set(true);
            "expensive".to_owned()
        });
        assert!(!formatted.get());

        sink.info("test", "visible");
        sink.debug("test", "hidden");
        assert_eq!(writer.lines().len(), 1);
        assert!(writer.lines()[0].contains("[INFO] [test] [thread="));
        assert!(writer.lines()[0].ends_with("visible"));
        assert!(!writer.lines()[0].contains("hidden"));

        sink.set_min_level(LogLevel::Trace);
        sink.log_if(LogLevel::Debug, "test", || {
            formatted.set(true);
            "now visible".to_owned()
        });
        assert!(formatted.get());
        assert_eq!(writer.lines().len(), 2);
        assert_eq!(sink.recent().len(), 2);
    }

    #[test]
    fn text_formatter_is_deterministic_and_single_line() {
        let record = record(
            0,
            "net",
            "hello \"world\"\nnext",
            &[("player", "Alex"), ("count", "2")],
        );
        let formatted = TextFormatter.format(&record);
        assert_eq!(formatted, TextFormatter.format(&record));
        assert_eq!(
            formatted,
            r#"[1970-01-01T00:00:00.000Z] [INFO] [net] [thread=axion-main] hello "world"\nnext player=Alex count=2"#
        );
        assert!(!formatted.contains('\n'));
        assert_eq!(
            format_timestamp_ms(1_700_000_000_000),
            "2023-11-14T22:13:20.000Z"
        );
        assert_eq!(format_timestamp_ms(-1), "1969-12-31T23:59:59.999Z");
    }

    #[test]
    fn json_formatter_escapes_controls_and_emits_one_object() {
        let record = record(0, "plugin", "say \"hi\"\n\t", &[("path", "a\\b\u{1}")]);
        let formatted = JsonFormatter.format(&record);
        assert_eq!(formatted, JsonFormatter.format(&record));
        assert_eq!(formatted.lines().count(), 1);
        assert!(formatted.starts_with('{'));
        assert!(formatted.ends_with('}'));
        assert!(formatted.contains("\"ts\":\"1970-01-01T00:00:00.000Z\""));
        assert!(formatted.contains("\"msg\":\"say \\\"hi\\\"\\n\\t\""));
        assert!(formatted.contains("\"path\":\"a\\\\b\\u0001\""));
        assert_eq!(log_safe_utf8(&[b'a', 0xff, b'b']), "a\u{fffd}b");
    }

    #[test]
    fn ring_buffer_evicts_oldest_and_is_safe_under_concurrent_writers() {
        let buffer = RingBuffer::new(3);
        assert_eq!(buffer.push(1), None);
        assert_eq!(buffer.push(2), None);
        assert_eq!(buffer.push(3), None);
        assert_eq!(buffer.push(4), Some(1));
        assert_eq!(buffer.push(5), Some(2));
        assert_eq!(buffer.snapshot(), vec![3, 4, 5]);
        buffer.clear();
        assert!(buffer.is_empty());

        let shared = Arc::new(RingBuffer::new(64));
        let mut writers = Vec::new();
        for worker in 0..8 {
            let shared = Arc::clone(&shared);
            writers.push(thread::spawn(move || {
                for item in 0..100 {
                    shared.push(worker * 100 + item);
                }
            }));
        }
        for writer in writers {
            writer.join().expect("writer thread must not panic");
        }
        assert_eq!(shared.len(), 64);
        let snapshot = shared.snapshot();
        assert_eq!(snapshot.len(), 64);
        assert!(snapshot.iter().all(|item| *item < 800));
        assert_eq!(RingBuffer::<u8>::new(0).push(7), Some(7));
    }

    #[test]
    fn counters_and_gauges_use_atomic_storage() {
        let counter = Counter::new();
        assert_eq!(counter.increment(), 0);
        assert_eq!(counter.get(), 1);
        assert_eq!(counter.add(4), 1);
        assert_eq!(counter.get(), 5);
        assert_eq!(Counter::with_value(u64::MAX).add(10), u64::MAX);

        let shared = Arc::new(Counter::new());
        let mut writers = Vec::new();
        for _ in 0..8 {
            let shared = Arc::clone(&shared);
            writers.push(thread::spawn(move || {
                for _ in 0..1_000 {
                    shared.increment();
                }
            }));
        }
        for writer in writers {
            writer.join().expect("writer thread must not panic");
        }
        assert_eq!(shared.get(), 8_000);

        let gauge = Gauge::new();
        assert_eq!(gauge.set(5), 0);
        assert_eq!(gauge.add(-3), 5);
        assert_eq!(gauge.get(), 2);
        assert_eq!(Gauge::with_value(i64::MAX).add(1), i64::MAX);

        let mut writers = Vec::new();
        for value in 0..8 {
            let gauge = Arc::new(Gauge::new());
            let handle = Arc::clone(&gauge);
            writers.push((
                value,
                gauge,
                thread::spawn(move || {
                    handle.set(value);
                    handle.add(2);
                }),
            ));
        }
        for (value, gauge, thread) in writers {
            thread.join().expect("writer thread must not panic");
            assert_eq!(gauge.get(), value + 2);
        }
    }

    #[test]
    fn redaction_sanitizes_messages_and_secret_fields() {
        let writer = Arc::new(MemoryWriter::new());
        let sink = LogSink::new(writer.clone());
        let long_hex = "0123456789abcdef0123456789abcdef";
        sink.emit(
            LogLevel::Info,
            "auth",
            &format!("login token={long_hex} from https://sessionserver.mojang.com/session/minecraft/hasJoined?username=Alex"),
            &[("password", "hunter2"), ("player", "Alex")],
        );
        let lines = writer.lines();
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains(long_hex));
        assert!(!lines[0].contains("hunter2"));
        assert!(!lines[0].contains("username=Alex"));
        assert!(lines[0].contains("token="));
        assert!(lines[0].contains("hasJoined?"));
        assert!(lines[0].contains("password="));
        assert!(lines[0].contains("player=Alex"));
        assert!(sink.recent()[0].message.contains(REDACTED));
        assert_eq!(sink.recent()[0].fields[0].value, REDACTED);

        #[derive(Debug)]
        struct MarkerRedactor;
        impl Redactor for MarkerRedactor {
            fn redact(&self, text: &str) -> String {
                text.replace("hunter2", "[CUSTOM]")
            }
        }
        let custom_writer = Arc::new(MemoryWriter::new());
        let custom = LogSink::builder(custom_writer.clone())
            .redactor(MarkerRedactor)
            .build();
        custom.info("auth", "pw hunter2");
        assert!(custom_writer.lines()[0].contains("[CUSTOM]"));
        assert!(!custom_writer.lines()[0].contains("hunter2"));
    }

    #[test]
    fn health_snapshot_is_consistent_under_concurrency() {
        let monitor = Arc::new(HealthMonitor::new());
        monitor.begin_running();
        monitor.set_tick_rate(20.0);
        let done = Arc::new(AtomicBool::new(false));

        let mut workers = Vec::new();
        for _ in 0..4 {
            let monitor = Arc::clone(&monitor);
            workers.push(thread::spawn(move || {
                for _ in 0..200 {
                    monitor.metrics().accepted_connections.increment();
                    monitor.metrics().bytes_in.add(10);
                    monitor.metrics().packets_in.increment();
                    monitor.metrics().connected_players.add(1);
                    monitor.record_tick();
                    monitor.metrics().connected_players.add(-1);
                }
            }));
        }

        let sampler_monitor = Arc::clone(&monitor);
        let sampler_done = Arc::clone(&done);
        let sampler = thread::spawn(move || {
            let mut snapshots = Vec::new();
            while snapshots.len() < 16 || !sampler_done.load(Ordering::SeqCst) {
                snapshots.push(sampler_monitor.snapshot());
            }
            snapshots.push(sampler_monitor.snapshot());
            snapshots
        });

        for worker in workers {
            worker.join().expect("worker thread must not panic");
        }
        done.store(true, Ordering::SeqCst);
        let snapshots = sampler.join().expect("sampler thread must not panic");
        assert!(snapshots.len() > 1);

        let mut previous: Option<&HealthSnapshot> = None;
        for snapshot in &snapshots {
            assert_eq!(snapshot.status, HealthStatus::Running);
            assert!(snapshot.connected_players <= 4);
            assert!(snapshot.tick_rate.is_finite());
            if let Some(before) = previous {
                assert!(snapshot.accepted_connections >= before.accepted_connections);
                assert!(snapshot.bytes_in >= before.bytes_in);
                assert!(snapshot.tick >= before.tick);
                assert!(snapshot.uptime_ms >= before.uptime_ms);
            }
            previous = Some(snapshot);
        }

        let final_snapshot = monitor.snapshot();
        assert_eq!(final_snapshot.accepted_connections, 800);
        assert_eq!(final_snapshot.bytes_in, 8_000);
        assert_eq!(final_snapshot.packets_in, 800);
        assert_eq!(final_snapshot.connected_players, 0);
        assert_eq!(final_snapshot.tick, 800);
    }

    #[test]
    fn health_snapshot_renders_health_and_prometheus_text() {
        let monitor = HealthMonitor::new();
        monitor.degrade("tick stalled");
        monitor.metrics().accepted_connections.increment();
        monitor.metrics().rejected_connections.increment();
        monitor.metrics().bytes_in.add(42);
        monitor.metrics().plugin_failures.increment();
        monitor.metrics().connected_players.set(3);

        let snapshot = monitor.snapshot();
        assert_eq!(snapshot.status, HealthStatus::Degraded);
        assert!(!snapshot.is_healthy());
        assert_eq!(snapshot.health_line(), "degraded: tick stalled");

        let text = snapshot.prometheus("axion\nunsafe");
        assert!(text.contains("axion_unsafe_bytes_in_total 42\n"));
        assert!(text.contains("axion_unsafe_connections_accepted_total 1\n"));
        assert_eq!(text.lines().count(), 13);

        monitor.begin_running();
        assert_eq!(monitor.snapshot().health_line(), "ok");
        assert_eq!(monitor.snapshot().reason, None);
    }

    #[test]
    fn health_wait_returns_promptly_when_already_elapsed() {
        let started = Instant::now() - Duration::from_millis(5);
        health_wait(started, Duration::from_millis(1));
        assert!(started.elapsed() >= Duration::from_millis(1));
    }
}
