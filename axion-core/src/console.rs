//! Console command dispatch, stdin watcher and process signal control.
//!
//! The stdin watcher only reads lines and forwards them to a dedicated
//! `axion-console` thread through a channel. The command loop and chat
//! slash-commands share one [`CommandDispatcher`], so built-ins and future
//! registrations behave identically regardless of input source. Signal
//! handlers here only write atomics; all logging and exit decisions happen on
//! a normal thread.

use std::collections::BTreeMap;
use std::ffi::c_int;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use crate::observability::LogLevel;
use crate::state::{LifecycleState, SharedState};

#[cfg(unix)]
const SIGINT: c_int = 2;
#[cfg(unix)]
const SIGTERM: c_int = 15;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static FORCE_EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static LAST_SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Where a command line came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandSource {
    /// A line read from standard input.
    Console,
    /// A slash-command sent by an online player.
    Player {
        /// Connection handle of the sender.
        player: u64,
        /// Name of the sender, used in command output.
        name: String,
    },
}

impl CommandSource {
    /// Label used in command output.
    pub fn label(&self) -> &str {
        match self {
            Self::Console => "CONSOLE",
            Self::Player { name, .. } => name,
        }
    }
}

/// Result of dispatching one command line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommandOutcome {
    /// Whether a registered command handled the line.
    pub handled: bool,
    /// Whether the command requested server shutdown.
    pub stop: bool,
}

impl CommandOutcome {
    /// A command was found and completed normally.
    pub const fn handled() -> Self {
        Self {
            handled: true,
            stop: false,
        }
    }

    /// No command matched the line.
    pub const fn unhandled() -> Self {
        Self {
            handled: false,
            stop: false,
        }
    }

    /// The command requested shutdown.
    pub const fn stop() -> Self {
        Self {
            handled: true,
            stop: true,
        }
    }
}

/// Destination for command replies and broadcasts.
///
/// The console implementation logs replies and sends broadcasts to players;
/// the player implementation sends replies privately. Tests can implement this
/// trait to capture output without starting a server.
pub trait CommandSink: Send + Sync {
    /// Sends a reply to the command source.
    fn reply(&self, message: &str);
    /// Sends a message to every online player.
    fn broadcast(&self, message: &str);
}

struct ConsoleSink<'a> {
    shared: &'a SharedState,
}

impl CommandSink for ConsoleSink<'_> {
    fn reply(&self, message: &str) {
        self.shared.log(2, message);
    }

    fn broadcast(&self, message: &str) {
        self.shared.log(2, message);
        self.shared.broadcast_message(message);
    }
}

struct PlayerSink<'a> {
    shared: &'a SharedState,
    player: u64,
}

impl CommandSink for PlayerSink<'_> {
    fn reply(&self, message: &str) {
        self.shared.send_message(self.player, message);
    }

    fn broadcast(&self, message: &str) {
        self.shared.log(2, message);
        self.shared.broadcast_message(message);
    }
}

/// Per-command view passed to handlers.
pub struct CommandContext<'a> {
    dispatcher: &'a CommandDispatcher,
    shared: &'a SharedState,
    source: &'a CommandSource,
    args: &'a str,
    sink: &'a dyn CommandSink,
}

impl<'a> CommandContext<'a> {
    /// Builds a command context.
    pub fn new(
        dispatcher: &'a CommandDispatcher,
        shared: &'a SharedState,
        source: &'a CommandSource,
        args: &'a str,
        sink: &'a dyn CommandSink,
    ) -> Self {
        Self {
            dispatcher,
            shared,
            source,
            args,
            sink,
        }
    }

    /// Dispatcher handling this command.
    pub fn dispatcher(&self) -> &'a CommandDispatcher {
        self.dispatcher
    }

    /// Shared server state.
    pub fn shared(&self) -> &'a SharedState {
        self.shared
    }

    /// Origin of the command.
    pub fn source(&self) -> &'a CommandSource {
        self.source
    }

    /// Arguments following the command name.
    pub fn args(&self) -> &'a str {
        self.args
    }

    /// Sends a reply to the source.
    pub fn reply(&self, message: &str) {
        self.sink.reply(message);
    }

    /// Broadcasts a message to online players.
    pub fn broadcast(&self, message: &str) {
        self.sink.broadcast(message);
    }
}

type CommandHandler = Arc<dyn Fn(&CommandContext<'_>) -> CommandOutcome + Send + Sync>;

struct CommandEntry {
    help: String,
    handler: CommandHandler,
}

/// Registry of built-in and embedder-provided commands.
///
/// Names are case-insensitive, may be prefixed with `/` and are stored in
/// sorted order so help output is stable.
pub struct CommandDispatcher {
    commands: BTreeMap<String, CommandEntry>,
}

impl Default for CommandDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandDispatcher {
    /// Creates a dispatcher with the built-in administration commands.
    pub fn new() -> Self {
        let mut dispatcher = Self {
            commands: BTreeMap::new(),
        };
        dispatcher
            .register(
                "help",
                "help [command] - list commands or describe one",
                |ctx| {
                    let args = ctx.args();
                    if args.is_empty() {
                        ctx.reply(&format!(
                            "Commands: {}",
                            ctx.dispatcher().names().join(", ")
                        ));
                        ctx.reply("Use help <command> for details.");
                    } else {
                        match ctx.dispatcher().help(args) {
                            Some(help) => ctx.reply(help),
                            None => ctx.reply(&format!("No help for `{args}`")),
                        }
                    }
                    CommandOutcome::handled()
                },
            )
            .expect("help is a built-in command");
        dispatcher
            .register("health", "health - report health and core metrics", |ctx| {
                let snapshot = ctx.shared().health().snapshot();
                ctx.reply(&format!(
                    "health {} | tick {} | {:.1} TPS | {} players | uptime {} ms",
                    snapshot.health_line(),
                    snapshot.tick,
                    snapshot.tick_rate,
                    snapshot.connected_players,
                    snapshot.uptime_ms
                ));
                CommandOutcome::handled()
            })
            .expect("health is a built-in command");
        dispatcher
            .register("log", "log [level] - show or change the log level", |ctx| {
                let args = ctx.args();
                if args.is_empty() {
                    ctx.reply(&format!(
                        "log level is {}",
                        ctx.shared().log_sink().min_level()
                    ));
                } else if let Some(level) = LogLevel::parse(args) {
                    ctx.shared().log_sink().set_min_level(level);
                    ctx.reply(&format!("log level set to {level}"));
                } else {
                    ctx.reply("Usage: log <error|warn|info|debug|trace>");
                }
                CommandOutcome::handled()
            })
            .expect("log is a built-in command");
        dispatcher
            .register("list", "list - show online players", |ctx| {
                let players = ctx.shared().players();
                let mut names: Vec<String> = players
                    .iter()
                    .filter_map(|connection| connection.profile().map(|profile| profile.username))
                    .collect();
                names.sort();
                let suffix = if names.is_empty() {
                    String::new()
                } else {
                    format!(": {}", names.join(", "))
                };
                ctx.reply(&format!(
                    "There are {}/{} players online{}",
                    names.len(),
                    ctx.shared().config().max_players,
                    suffix
                ));
                CommandOutcome::handled()
            })
            .expect("list is a built-in command");
        dispatcher
            .register("say", "say <message> - broadcast a message", |ctx| {
                if ctx.args().is_empty() {
                    ctx.reply("Usage: say <message>");
                } else {
                    ctx.broadcast(&format!("[{}] {}", ctx.source().label(), ctx.args()));
                }
                CommandOutcome::handled()
            })
            .expect("say is a built-in command");
        dispatcher
            .register(
                "stop",
                "stop - save and stop the server gracefully",
                |ctx| {
                    ctx.reply("Stopping server");
                    ctx.shared().stop();
                    CommandOutcome::stop()
                },
            )
            .expect("stop is a built-in command");
        dispatcher
            .register("tps", "tps - report tick and uptime", |ctx| {
                let tick = ctx.shared().tick();
                let uptime = ctx.shared().uptime_ms();
                let rate = if uptime == 0 {
                    0.0
                } else {
                    tick as f64 * 1000.0 / uptime as f64
                };
                ctx.reply(&format!(
                    "tick {tick} | {rate:.1} TPS (target 20) | uptime {uptime} ms"
                ));
                CommandOutcome::handled()
            })
            .expect("tps is a built-in command");
        dispatcher
    }

    /// Registers a new command; empty or duplicate names are rejected.
    ///
    /// Handlers may be registered by embedders after construction. The name is
    /// normalised to lowercase and a leading `/` is ignored.
    pub fn register<F>(
        &mut self,
        name: impl Into<String>,
        help: impl Into<String>,
        handler: F,
    ) -> Result<(), String>
    where
        F: Fn(&CommandContext<'_>) -> CommandOutcome + Send + Sync + 'static,
    {
        let name = normalize_name(&name.into());
        if name.is_empty() {
            return Err("command name must not be empty".to_owned());
        }
        if self.commands.contains_key(&name) {
            return Err(format!("command `{name}` is already registered"));
        }
        self.commands.insert(
            name,
            CommandEntry {
                help: help.into(),
                handler: Arc::new(handler),
            },
        );
        Ok(())
    }

    /// Sorted command names.
    pub fn names(&self) -> Vec<&str> {
        self.commands.keys().map(String::as_str).collect()
    }

    /// Help text for one command, if registered.
    pub fn help(&self, name: &str) -> Option<&str> {
        self.commands
            .get(&normalize_name(name))
            .map(|entry| entry.help.as_str())
    }

    /// Executes a line using the default output destination for `source`.
    pub fn execute(
        &self,
        shared: &SharedState,
        input: &str,
        source: CommandSource,
    ) -> CommandOutcome {
        let sink: Box<dyn CommandSink + '_> = match &source {
            CommandSource::Console => Box::new(ConsoleSink { shared }),
            CommandSource::Player { player, .. } => Box::new(PlayerSink {
                shared,
                player: *player,
            }),
        };
        self.execute_with_sink(shared, input, &source, sink.as_ref())
    }

    /// Executes a line with an explicit output sink.
    pub fn execute_with_sink<'a>(
        &'a self,
        shared: &'a SharedState,
        input: &'a str,
        source: &'a CommandSource,
        sink: &'a dyn CommandSink,
    ) -> CommandOutcome {
        let line = input.trim();
        let line = line.strip_prefix('/').unwrap_or(line).trim_start();
        let (name, args) = match line.find(char::is_whitespace) {
            Some(index) => (&line[..index], line[index..].trim()),
            None => (line, ""),
        };
        if name.is_empty() {
            return CommandOutcome::unhandled();
        }
        let name = normalize_name(name);
        let Some(entry) = self.commands.get(&name) else {
            let context = CommandContext::new(self, shared, source, args, sink);
            context.reply(&format!(
                "Unknown command `{name}`. Type `help` for available commands."
            ));
            return CommandOutcome::unhandled();
        };
        let context = CommandContext::new(self, shared, source, args, sink);
        (entry.handler)(&context)
    }
}

fn normalize_name(name: &str) -> String {
    name.trim().trim_start_matches('/').to_ascii_lowercase()
}

fn forward_lines<R: BufRead>(reader: R, tx: &mpsc::Sender<String>, shared: &SharedState) {
    for line in reader.lines() {
        match line {
            Ok(line) => {
                if tx.send(line).is_err() {
                    break;
                }
            }
            Err(error) => {
                shared.log(1, &format!("console read failed: {error}"));
                break;
            }
        }
    }
    // EOF (for example a redirected or piped stdin) is not a shutdown request.
}

/// Spawns the stdin watcher and the console command loop on separate threads.
pub(crate) fn spawn_console(shared: Arc<SharedState>) {
    let (tx, rx) = mpsc::channel::<String>();
    let watcher_shared = Arc::clone(&shared);
    let _ = thread::Builder::new()
        .name("axion-stdin".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            forward_lines(stdin.lock(), &tx, &watcher_shared);
        });
    let _ = thread::Builder::new()
        .name("axion-console".to_owned())
        .spawn(move || {
            while let Ok(line) = rx.recv() {
                let outcome = shared.dispatch_command(&line, CommandSource::Console);
                if outcome.stop {
                    break;
                }
            }
        });
}

/// Installs `SIGINT` and `SIGTERM` handlers.
///
/// Handlers only set atomics; a normal `axion-signals` thread performs the
/// graceful stop and any forced exit. On non-Unix targets this is a no-op.
pub fn install_signal_handlers() -> io::Result<()> {
    #[cfg(unix)]
    {
        install_one(SIGINT)?;
        install_one(SIGTERM)?;
    }
    Ok(())
}

#[cfg(unix)]
fn install_one(signal_number: c_int) -> io::Result<()> {
    // SAFETY: `signal` installs a plain C ABI function pointer with no captured
    // state; the handler below only performs atomic stores.
    let previous = unsafe { signal(signal_number, signal_handler) };
    if previous == usize::MAX {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
extern "C" {
    fn signal(signal_number: c_int, handler: extern "C" fn(c_int)) -> usize;
}

#[cfg(unix)]
extern "C" fn signal_handler(signal_number: c_int) {
    record_signal(signal_number as i32);
}

fn record_signal(signal_number: i32) {
    let first = !SHUTDOWN_REQUESTED.swap(true, Ordering::SeqCst);
    LAST_SIGNAL.store(signal_number, Ordering::SeqCst);
    if !first {
        FORCE_EXIT_REQUESTED.store(true, Ordering::SeqCst);
    }
}

/// Whether a termination signal requested graceful shutdown.
pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
}

/// Whether a second signal requested an immediate exit.
pub fn force_exit_requested() -> bool {
    FORCE_EXIT_REQUESTED.load(Ordering::SeqCst)
}

/// Number of the most recent termination signal, if any.
pub fn last_signal() -> Option<i32> {
    match LAST_SIGNAL.load(Ordering::SeqCst) {
        0 => None,
        number => Some(number),
    }
}

/// Forces process exit if a second signal was recorded.
///
/// Called from the runtime thread so a forced exit is not delayed by the
/// watcher's polling interval. The signal handler itself stays atomic-only.
pub(crate) fn force_exit_if_requested() {
    if force_exit_requested() {
        let number = last_signal().unwrap_or(0);
        eprintln!("[signal] second signal {number}; forcing exit");
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        std::process::exit(128 + number);
    }
}

/// Spawns the thread that turns signal flags into server actions.
pub(crate) fn spawn_signal_watcher(shared: Arc<SharedState>) {
    let _ = thread::Builder::new()
        .name("axion-signals".to_owned())
        .spawn(move || loop {
            force_exit_if_requested();
            if shutdown_requested() {
                shared.stop();
            }
            if shared.lifecycle_state() == LifecycleState::Stopped {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        });
}

#[cfg(test)]
fn reset_signal_flags() {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    FORCE_EXIT_REQUESTED.store(false, Ordering::SeqCst);
    LAST_SIGNAL.store(0, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ClientState, Connection, PlayerProfile};
    use axion_api::{EventControl, EventPayload};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingSink {
        replies: Arc<Mutex<Vec<String>>>,
        broadcasts: Arc<Mutex<Vec<String>>>,
    }

    impl RecordingSink {
        fn new() -> Self {
            Self::default()
        }

        fn replies(&self) -> Vec<String> {
            self.replies.lock().unwrap().clone()
        }

        fn broadcasts(&self) -> Vec<String> {
            self.broadcasts.lock().unwrap().clone()
        }

        fn clear_replies(&self) {
            self.replies.lock().unwrap().clear();
        }
    }

    impl CommandSink for RecordingSink {
        fn reply(&self, message: &str) {
            self.replies.lock().unwrap().push(message.to_owned());
        }

        fn broadcast(&self, message: &str) {
            self.broadcasts.lock().unwrap().push(message.to_owned());
        }
    }

    fn shared() -> Arc<SharedState> {
        SharedState::new(crate::ServerConfig::default())
    }

    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = TcpStream::connect(address).unwrap();
        let (server, _) = listener.accept().unwrap();
        (server, peer)
    }

    #[test]
    fn builtins_are_registered_and_help_lists_them() {
        let dispatcher = CommandDispatcher::new();
        assert_eq!(
            dispatcher.names(),
            vec!["health", "help", "list", "log", "say", "stop", "tps"]
        );
        let shared = shared();
        let sink = RecordingSink::new();
        let source = CommandSource::Console;
        let outcome = dispatcher.execute_with_sink(&shared, "help", &source, &sink);
        assert_eq!(outcome, CommandOutcome::handled());
        assert!(sink.replies()[0].contains("health, help, list, log, say, stop, tps"));
        assert!(sink.replies()[1].contains("help <command>"));
    }

    #[test]
    fn help_describes_a_single_command() {
        let dispatcher = CommandDispatcher::new();
        let shared = shared();
        let sink = RecordingSink::new();
        let source = CommandSource::Console;
        dispatcher.execute_with_sink(&shared, "help SAY", &source, &sink);
        assert_eq!(
            sink.replies(),
            vec!["say <message> - broadcast a message".to_owned()]
        );
    }

    #[test]
    fn log_command_changes_the_sink_level() {
        let dispatcher = CommandDispatcher::new();
        let shared = shared();
        let sink = RecordingSink::new();
        let source = CommandSource::Console;
        dispatcher.execute_with_sink(&shared, "log", &source, &sink);
        assert_eq!(sink.replies(), vec!["log level is INFO".to_owned()]);
        assert_eq!(
            shared.log_sink().min_level(),
            crate::observability::LogLevel::Info
        );

        sink.clear_replies();
        dispatcher.execute_with_sink(&shared, "/log DEBUG", &source, &sink);
        assert_eq!(sink.replies(), vec!["log level set to DEBUG".to_owned()]);
        assert_eq!(
            shared.log_sink().min_level(),
            crate::observability::LogLevel::Debug
        );
    }

    #[test]
    fn health_command_reports_a_snapshot() {
        let dispatcher = CommandDispatcher::new();
        let shared = shared();
        let sink = RecordingSink::new();
        let source = CommandSource::Console;
        dispatcher.execute_with_sink(&shared, "health", &source, &sink);
        assert_eq!(sink.replies().len(), 1);
        assert!(sink.replies()[0].starts_with("health ok | tick 0"));
    }

    #[test]
    fn say_broadcasts_with_the_source_label() {
        let dispatcher = CommandDispatcher::new();
        let shared = shared();
        let sink = RecordingSink::new();
        let source = CommandSource::Player {
            player: 7,
            name: "Alex".to_owned(),
        };
        let outcome = dispatcher.execute_with_sink(&shared, "/say hello world", &source, &sink);
        assert_eq!(outcome, CommandOutcome::handled());
        assert_eq!(sink.broadcasts(), vec!["[Alex] hello world".to_owned()]);
        assert!(sink.replies().is_empty());
    }

    #[test]
    fn list_reports_online_players() {
        let dispatcher = CommandDispatcher::new();
        let shared = shared();
        let (socket, peer) = tcp_pair();
        let connection =
            Arc::new(Connection::new(socket, "127.0.0.1:1".parse().unwrap(), 1).unwrap());
        connection.set_state(ClientState::Play);
        connection.set_profile(PlayerProfile {
            username: "Alex".to_owned(),
            uuid: [1; 16],
            entity_id: 1,
        });
        shared.add_player(Arc::clone(&connection));

        let sink = RecordingSink::new();
        let source = CommandSource::Console;
        dispatcher.execute_with_sink(&shared, "list", &source, &sink);
        assert_eq!(
            sink.replies(),
            vec!["There are 1/20 players online: Alex".to_owned()]
        );

        shared.remove_player(1);
        connection.close();
        drop(peer);
    }

    #[test]
    fn stop_requests_shutdown_and_is_reported_to_the_source() {
        let dispatcher = CommandDispatcher::new();
        let shared = shared();
        shared
            .transition_lifecycle(LifecycleState::Starting)
            .unwrap();
        shared
            .transition_lifecycle(LifecycleState::Running)
            .unwrap();
        let sink = RecordingSink::new();
        let source = CommandSource::Console;
        let outcome = dispatcher.execute_with_sink(&shared, "stop", &source, &sink);
        assert_eq!(outcome, CommandOutcome::stop());
        assert_eq!(sink.replies(), vec!["Stopping server".to_owned()]);
        assert!(!shared.running());
        assert_eq!(shared.lifecycle_state(), LifecycleState::Stopping);
    }

    #[test]
    fn tps_accepts_a_slash_and_mixed_case() {
        let dispatcher = CommandDispatcher::new();
        let shared = shared();
        shared
            .transition_lifecycle(LifecycleState::Starting)
            .unwrap();
        shared
            .transition_lifecycle(LifecycleState::Running)
            .unwrap();
        let sink = RecordingSink::new();
        let source = CommandSource::Console;
        let outcome = dispatcher.execute_with_sink(&shared, "  /TPS  ", &source, &sink);
        assert_eq!(outcome, CommandOutcome::handled());
        assert!(sink.replies()[0].contains("TPS (target 20)"));
    }

    #[test]
    fn unknown_commands_are_reported_without_being_handled() {
        let dispatcher = CommandDispatcher::new();
        let shared = shared();
        let sink = RecordingSink::new();
        let source = CommandSource::Console;
        let outcome = dispatcher.execute_with_sink(&shared, "/nope arg", &source, &sink);
        assert_eq!(outcome, CommandOutcome::unhandled());
        assert!(sink.replies()[0].contains("Unknown command `nope`"));
    }

    #[test]
    fn registrations_reject_duplicates_and_use_the_same_dispatcher() {
        let mut dispatcher = CommandDispatcher::new();
        assert_eq!(
            dispatcher.register("HELP", "duplicate", |_| CommandOutcome::handled()),
            Err("command `help` is already registered".to_owned())
        );
        assert_eq!(
            dispatcher.register("   ", "empty", |_| CommandOutcome::handled()),
            Err("command name must not be empty".to_owned())
        );
        dispatcher
            .register("pingpong", "pingpong - custom", |ctx| {
                ctx.reply("pong");
                CommandOutcome::handled()
            })
            .unwrap();
        let shared = shared();
        let sink = RecordingSink::new();
        let source = CommandSource::Console;
        let outcome = dispatcher.execute_with_sink(&shared, "/PingPong", &source, &sink);
        assert_eq!(outcome, CommandOutcome::handled());
        assert_eq!(sink.replies(), vec!["pong".to_owned()]);
    }

    #[test]
    fn piped_lines_are_forwarded_to_the_command_loop() {
        let shared = shared();
        let (tx, rx) = mpsc::channel();
        let input = CursorLike("help\nstop\n");
        forward_lines(input, &tx, &shared);
        drop(tx);
        let lines: Vec<String> = rx.into_iter().collect();
        assert_eq!(lines, vec!["help".to_owned(), "stop".to_owned()]);
    }

    // Cursor-like reader without a dependency on `std::io::Cursor` naming.
    struct CursorLike(&'static str);

    impl BufRead for CursorLike {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            Ok(self.0.as_bytes())
        }

        fn consume(&mut self, amount: usize) {
            self.0 = &self.0[amount..];
        }
    }

    impl io::Read for CursorLike {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = buffer.len().min(self.0.len());
            buffer[..count].copy_from_slice(&self.0.as_bytes()[..count]);
            self.0 = &self.0[count..];
            Ok(count)
        }
    }

    #[test]
    fn signal_handler_only_records_atomics() {
        reset_signal_flags();
        record_signal(2);
        assert!(shutdown_requested());
        assert!(!force_exit_requested());
        assert_eq!(last_signal(), Some(2));
        record_signal(15);
        assert!(force_exit_requested());
        assert_eq!(last_signal(), Some(15));
        reset_signal_flags();
        assert!(!shutdown_requested());
        assert!(!force_exit_requested());
        assert_eq!(last_signal(), None);
    }

    #[test]
    fn lifecycle_errors_can_be_observed_by_event_handlers() {
        let shared = shared();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let _subscription = shared.events().subscribe(
            axion_api::EVENT_SERVER_STOPPING,
            0,
            move |_: &EventPayload, _: &mut EventControl| {
                sink.lock().unwrap().push("stopping");
            },
        );
        shared
            .transition_lifecycle(LifecycleState::Starting)
            .unwrap();
        shared
            .transition_lifecycle(LifecycleState::Running)
            .unwrap();
        shared.stop();
        assert_eq!(*seen.lock().unwrap(), vec!["stopping"]);
        assert!(shared
            .lifecycle()
            .transition(LifecycleState::Running)
            .is_err());
    }
}
