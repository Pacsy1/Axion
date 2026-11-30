//! Dependency-free command types shared by native plugins and the host.
//!
//! Registered commands are resolved by the host's command dispatcher: the host
//! checks the registered permission node before invoking a handler. Handlers
//! only see a borrowed invocation and return an owned [`CommandResult`]; they
//! never receive raw host state or console access.

use std::sync::Arc;

/// Where a command was issued.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandSource {
    /// The server console (or piped standard input).
    Console,
    /// An online player. `player` is the host's connection handle.
    Player {
        /// Connection handle of the sender.
        player: u64,
        /// Display name of the sender.
        name: String,
    },
}

/// One plugin command invocation.
///
/// `args` contains the parsed arguments, `raw_input` the unmodified command
/// line as supplied by the source (including a leading `/` when present).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandInvocation {
    /// Source of the command.
    pub source: CommandSource,
    /// Arguments parsed by [`parse_command_args`].
    pub args: Vec<String>,
    /// Original command line.
    pub raw_input: String,
}

/// Typed status returned by a plugin command handler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CommandStatus {
    /// The handler ran successfully.
    #[default]
    Handled,
    /// The handler declined the invocation; normal unknown-command handling applies.
    Unhandled,
    /// The handler failed; the host logs the failure and reports an error to the source.
    Error,
}

impl CommandStatus {
    /// Stable numeric code used by the C ABI.
    pub const fn as_code(self) -> u32 {
        match self {
            Self::Handled => crate::abi::AXION_COMMAND_HANDLED,
            Self::Unhandled => crate::abi::AXION_COMMAND_UNHANDLED,
            Self::Error => crate::abi::AXION_COMMAND_ERROR,
        }
    }

    /// Converts a C ABI status code back to a typed status.
    pub const fn from_code(code: u32) -> Option<Self> {
        if code == crate::abi::AXION_COMMAND_HANDLED {
            Some(Self::Handled)
        } else if code == crate::abi::AXION_COMMAND_UNHANDLED {
            Some(Self::Unhandled)
        } else if code == crate::abi::AXION_COMMAND_ERROR {
            Some(Self::Error)
        } else {
            None
        }
    }
}

/// Result returned by a plugin command handler.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandResult {
    /// Execution status.
    pub status: CommandStatus,
    /// Optional single-line reply sent to the command source.
    pub reply: Option<String>,
}

impl CommandResult {
    /// A successful invocation with no reply.
    pub const fn handled() -> Self {
        Self {
            status: CommandStatus::Handled,
            reply: None,
        }
    }

    /// A successful invocation with a reply for the source.
    pub fn handled_with(reply: impl Into<String>) -> Self {
        Self {
            status: CommandStatus::Handled,
            reply: Some(reply.into()),
        }
    }

    /// A declined invocation; the host treats it as unhandled.
    pub const fn unhandled() -> Self {
        Self {
            status: CommandStatus::Unhandled,
            reply: None,
        }
    }

    /// A failed invocation. `reply` is shown to the source when present.
    pub fn error(reply: impl Into<String>) -> Self {
        Self {
            status: CommandStatus::Error,
            reply: Some(reply.into()),
        }
    }
}

/// Opaque registration handle returned by [`CommandRegistrar`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CommandHandle(u64);

impl CommandHandle {
    /// Reserved value meaning "no registration".
    pub const NONE: Self = Self(0);

    /// Wraps a host-provided raw handle.
    pub const fn from_raw(value: u64) -> Self {
        Self(value)
    }

    /// Raw handle value.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Whether this is [`CommandHandle::NONE`].
    pub const fn is_none(self) -> bool {
        self.0 == 0
    }
}

/// Handler invoked for a registered plugin command.
pub type CommandHandler = Arc<dyn Fn(&CommandInvocation) -> CommandResult + Send + Sync>;

/// Host service that registers and removes plugin commands.
///
/// Implementations must copy all borrowed registration strings, enforce the
/// namespace and built-in name policy, and remove every registration belonging
/// to the plugin when the plugin is disabled.
pub trait CommandRegistrar: Send + Sync {
    /// Registers `(namespace, name, permission_node, handler)`.
    ///
    /// The host checks `permission_node` before each invocation. Empty
    /// namespaces/names/permission nodes, duplicate names and attempts to
    /// shadow built-in names are rejected.
    fn register(
        &self,
        namespace: &str,
        name: &str,
        permission_node: &str,
        handler: CommandHandler,
    ) -> Result<CommandHandle, String>;

    /// Removes a registration previously returned by [`Self::register`].
    ///
    /// Returns `false` when the handle is unknown or belongs to another plugin.
    fn unregister(&self, handle: CommandHandle) -> bool;
}

/// Splits command arguments on whitespace with basic double-quote and escape
/// support, so plugins and the host agree on what "parsed args" means.
///
/// Backslash escapes the next character inside or outside quotes. An
/// unterminated quote yields the remaining text as one argument rather than
/// panicking or disconnecting the sender.
pub fn parse_command_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            started = true;
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                started = true;
            }
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if escaped {
        current.push('\\');
    }
    if started {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_args_handle_quotes_and_escapes() {
        assert_eq!(parse_command_args("  one   two  "), ["one", "two"]);
        assert_eq!(
            parse_command_args("\"hello world\" next"),
            ["hello world", "next"]
        );
        assert_eq!(parse_command_args("say a\\ b"), ["say", "a b"]);
        assert_eq!(parse_command_args("\"unterminated"), ["unterminated"]);
    }

    #[test]
    fn command_status_codes_round_trip() {
        for status in [
            CommandStatus::Handled,
            CommandStatus::Unhandled,
            CommandStatus::Error,
        ] {
            assert_eq!(CommandStatus::from_code(status.as_code()), Some(status));
        }
        assert_eq!(CommandStatus::from_code(u32::MAX), None);
        assert_eq!(
            CommandResult::handled_with("ok").reply.as_deref(),
            Some("ok")
        );
    }
}
